//! Opt-in capture of writes made straight to `documents` in Postgres (psql, workers, imports),
//! so live queries re-run for them too. Beta; off unless `VITRAL_EXTERNAL_WRITES` names
//! tables. See `docs/operations/external-writes.md`.
//!
//! How it works. Statement-level triggers on `documents` (with transition tables; `TRUNCATE`
//! without) only *stage* what a statement changed in `ext_pending`. A deferred constraint trigger
//! on `ext_mark` then runs once at COMMIT (`vitral_ext_flush`): it takes the advisory locks an
//! engine commit takes (`mutate::lock_scope`: shared scope lock, then one exclusive lock per
//! tenant in signed-key order; the exclusive scope lock for a table-wide change) and writes ONE
//! `commits` row (`origin = 'ext'`). Numbering, fan-out, `catch_up` and optimistic validation then
//! treat it like any other commit, and it rolls back together with the data.
//!
//! A writer can also announce a change the triggers cannot see (a load made with the triggers
//! disabled) from inside its own transaction: `vitral_ext_hint` stages it through the same
//! function and the same flush, with an `ext-hint` or `ext-notify` origin. It is the SQL twin of
//! `POST /admin/external-write` (`exthint.rs` has the semantics).
//!
//! Derived data (`index_entries`, `search_index`, `vectors`) is not touched by a raw write; the
//! engine's reconciler (`extreconcile.rs`) rebuilds it from the current rows afterwards.
//!
//! The objects live in the engine's own schema and are created by [`ensure`] at boot, only when
//! the feature is on. When it is off, [`ensure`] removes them if a previous run left them. While
//! the engine runs, `extwatchdog.rs` checks that they are still there and reinstalls them.
//!
//! The capture functions run as their owner, so who owns them, who may call them and who may write
//! the staging tables matter as much as their text: [`ensure`] refuses to start, and the watchdog
//! reports, when another role owns or can use them (`ownership_problems`). A role that reaches
//! every table through `pg_write_all_data` or `pg_maintain` is only warned about.

use std::collections::BTreeSet;

use sha2::{Digest, Sha256};
use sqlx::{Connection as _, PgPool};

/// `application_name` of the engine's pools when the feature is on. The capture functions return
/// at once for sessions whose name starts with this, so engine writes are not captured twice.
pub const ENGINE_APP: &str = "vitral-engine";

/// Class of the advisory lock that serializes installs (`ensure`). A different space from the
/// scope and tenant classes of `mutate.rs` (58234, 58235) and from `ADVISORY_LOCK_KEY`.
const DDL_LOCK_CLASS: i32 = 58_236;

/// Class of the advisory lock that serializes the external flushes that take the exclusive scope
/// lock (its second key is a hash of the schema name). Taken before the scope lock, and never by
/// an engine commit. A different space from the classes above and from the reconciler's lock
/// (`extreconcile.rs`, 58237).
const WIDE_GATE_CLASS: i32 = 58_238;

/// `schema_state` row holding the fingerprint of the installed objects.
const STATE_NAME: &str = "ext_capture";

/// Names of the triggers `ensure` manages (one function each, plus the flush).
const TRIGGERS: [&str; 5] = [
    "vitral_ext_ins",
    "vitral_ext_upd",
    "vitral_ext_del",
    "vitral_ext_trunc",
    "vitral_ext_flush",
];

const STMT_ROW_CAP: usize = 200;
const TXN_ROW_CAP: usize = 500;
const TENANT_CAP: usize = 64;
/// Passes in a row that fail on the same document, with an error that does not classify it as
/// invalid, before the reconciler sets it aside (`extreconcile.rs`).
const QUARANTINE_AFTER: usize = 5;
/// Seconds a table's table-wide changes are held back after one was delivered (`extwide.rs`).
const GLOBAL_MIN_SECS: u64 = 10;
/// The largest `VITRAL_EXT_GLOBAL_MIN_SECS`: a larger value is clamped to it at start-up.
const GLOBAL_MIN_SECS_MAX: u64 = 300;
/// Seconds between checks that the capture is still in place (`extwatchdog.rs`).
const WATCHDOG_SECS: u64 = 60;
/// Milliseconds between two table-wide external flushes taking the exclusive scope lock.
const WIDE_LOCK_MIN_MS: u64 = 1_000;
/// The largest `VITRAL_EXT_WIDE_LOCK_MIN_MS`: a larger value is clamped to it at start-up.
const WIDE_LOCK_MIN_MS_MAX: u64 = 60_000;
/// Seconds a session other than the engine's may hold the scope lock, in one transaction, before
/// the watchdog reports it.
const WIDE_LOCK_LONG_SECS: u64 = 30;

/// What to capture and how coarsely.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    patterns: Vec<String>,
    /// A statement that changes more rows than this stages one coarse change per (table, tenant).
    pub stmt_row_cap: usize,
    /// A transaction whose staged row-level changes exceed this collapses to coarse changes.
    pub txn_row_cap: usize,
    /// A transaction that touches more tenants than this degrades to table-wide changes.
    pub tenant_cap: usize,
    /// A document the reconciler fails to sync this many passes in a row, with an error that does
    /// not say the document itself is at fault, is set aside (`ext_reconcile_skipped`).
    pub quarantine_after: usize,
    /// After a table-wide external change re-ran a table's subscribers, the next ones for that
    /// table (and global ones, for the global scope) are merged into one re-run this many seconds
    /// later. 0 delivers every one at once. Delivery only: validation sees them at once.
    pub global_min_secs: u64,
    /// Seconds between checks that the triggers are still installed and enabled, a fingerprint is
    /// recorded, no other role can create objects in the schema and the capture objects are owned
    /// and protected as the install leaves them (`extwatchdog.rs`). A broken capture is
    /// reinstalled by the check that finds it. 0 turns the checks off.
    pub watchdog_secs: u64,
    /// A COMMIT that is about to take the exclusive scope lock (a table-wide external change)
    /// first waits, without any scope lock, until this many milliseconds have passed since the
    /// previous one took it. Part of the install text. 0 turns the limit off.
    pub wide_lock_min_ms: u64,
    /// The watchdog reports a session other than the engine's that holds the scope lock in a
    /// transaction older than this many seconds (`ext_wide_lock_long_holds`). Not part of the
    /// install, and not read from the environment: 30.
    pub wide_lock_long_secs: u64,
}

impl Config {
    pub fn off() -> Self {
        Self {
            patterns: Vec::new(),
            stmt_row_cap: STMT_ROW_CAP,
            txn_row_cap: TXN_ROW_CAP,
            tenant_cap: TENANT_CAP,
            quarantine_after: QUARANTINE_AFTER,
            global_min_secs: GLOBAL_MIN_SECS,
            watchdog_secs: WATCHDOG_SECS,
            wide_lock_min_ms: WIDE_LOCK_MIN_MS,
            wide_lock_long_secs: WIDE_LOCK_LONG_SECS,
        }
    }

    /// `VITRAL_EXTERNAL_WRITES`: comma-separated table names; `*` at the end of a segment (or
    /// alone) is a wildcard (`orders,imports_*`, or `*` for every non-reserved table). Unset,
    /// empty or `off`: the feature is off. Caps: `VITRAL_EXT_STMT_ROW_CAP` (200),
    /// `VITRAL_EXT_TXN_ROW_CAP` (500), `VITRAL_EXT_TENANT_CAP` (64),
    /// `VITRAL_EXT_QUARANTINE_AFTER` (5), `VITRAL_EXT_GLOBAL_MIN_SECS` (10; 0 turns the delay off,
    /// more than 300 is clamped to 300), `VITRAL_EXT_WATCHDOG_SECS` (60; 0 turns the checks off),
    /// `VITRAL_EXT_WIDE_LOCK_MIN_MS` (1000; 0 turns the limit off, more than 60000 is clamped).
    pub fn from_env() -> Result<Self, String> {
        let spec = std::env::var("VITRAL_EXTERNAL_WRITES").unwrap_or_default();
        let mut cfg = Self::parse(&spec)?;
        cfg.stmt_row_cap = crate::limits::env_usize("VITRAL_EXT_STMT_ROW_CAP", STMT_ROW_CAP);
        cfg.txn_row_cap = crate::limits::env_usize("VITRAL_EXT_TXN_ROW_CAP", TXN_ROW_CAP);
        cfg.tenant_cap = crate::limits::env_usize("VITRAL_EXT_TENANT_CAP", TENANT_CAP);
        cfg.quarantine_after =
            crate::limits::env_usize("VITRAL_EXT_QUARANTINE_AFTER", QUARANTINE_AFTER);
        cfg.global_min_secs =
            global_min_secs(std::env::var("VITRAL_EXT_GLOBAL_MIN_SECS").ok().as_deref());
        cfg.watchdog_secs = parse_secs(
            std::env::var("VITRAL_EXT_WATCHDOG_SECS").ok().as_deref(),
            WATCHDOG_SECS,
        );
        cfg.wide_lock_min_ms =
            wide_lock_min_ms(std::env::var("VITRAL_EXT_WIDE_LOCK_MIN_MS").ok().as_deref());
        Ok(cfg)
    }

    pub fn parse(spec: &str) -> Result<Self, String> {
        let spec = spec.trim();
        let mut cfg = Self::off();
        if spec.is_empty() || spec.eq_ignore_ascii_case("off") {
            return Ok(cfg);
        }
        let mut seen = BTreeSet::new();
        for part in spec.split(',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let ok = part.len() <= 128
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '*'));
            if !ok {
                return Err(format!(
                    "VITRAL_EXTERNAL_WRITES: `{part}` is not a table name or pattern \
                     (letters, digits, `_`, `-`, `.` and `*` only)"
                ));
            }
            seen.insert(part.to_string());
        }
        if seen.len() > 256 {
            return Err("VITRAL_EXTERNAL_WRITES: more than 256 entries".into());
        }
        cfg.patterns = seen.into_iter().collect();
        Ok(cfg)
    }

    pub fn enabled(&self) -> bool {
        !self.patterns.is_empty()
    }

    /// Would a document table with this name be captured? (Same rule as the SQL function.)
    pub fn allows(&self, table: &str) -> bool {
        if crate::auth_area::is_reserved_document_table(table) {
            return false;
        }
        self.patterns.iter().any(|p| match p.split_once('*') {
            None => p == table,
            Some(_) => glob_regex(p).is_some_and(|re| regex_like(&re, table)),
        })
    }

    /// SQL boolean expression over `t` (the table name).
    fn allowed_expr(&self) -> String {
        if self.patterns.iter().any(|p| p == "*") {
            return "true".into();
        }
        let exact: Vec<String> = self
            .patterns
            .iter()
            .filter(|p| !p.contains('*'))
            .map(|p| lit(p))
            .collect();
        let globs: Vec<String> = self
            .patterns
            .iter()
            .filter(|p| p.contains('*'))
            .filter_map(|p| glob_regex(p))
            .map(|re| lit(&re))
            .collect();
        let mut parts = Vec::new();
        if !exact.is_empty() {
            parts.push(format!("t = any (array[{}]::text[])", exact.join(", ")));
        }
        if !globs.is_empty() {
            parts.push(format!("t ~ any (array[{}]::text[])", globs.join(", ")));
        }
        if parts.is_empty() {
            "false".into()
        } else {
            parts.join(" or ")
        }
    }
}

/// A number of seconds, where 0 is a valid value (`env_usize` treats it as unset). Missing, empty
/// or not a whole number: `default`.
fn parse_secs(raw: Option<&str>, default: u64) -> u64 {
    raw.and_then(|v| v.trim().parse().ok()).unwrap_or(default)
}

/// `VITRAL_EXT_GLOBAL_MIN_SECS`: the default when missing or not a whole number, and at most
/// `GLOBAL_MIN_SECS_MAX` (a larger value is clamped, with a warning).
fn global_min_secs(raw: Option<&str>) -> u64 {
    let secs = parse_secs(raw, GLOBAL_MIN_SECS);
    if secs > GLOBAL_MIN_SECS_MAX {
        eprintln!(
            "vitral: VITRAL_EXT_GLOBAL_MIN_SECS={secs} is above the maximum; \
             using {GLOBAL_MIN_SECS_MAX}"
        );
        return GLOBAL_MIN_SECS_MAX;
    }
    secs
}

/// `VITRAL_EXT_WIDE_LOCK_MIN_MS`: the default when missing or not a whole number, and at most
/// `WIDE_LOCK_MIN_MS_MAX` (a larger value is clamped, with a warning).
fn wide_lock_min_ms(raw: Option<&str>) -> u64 {
    let ms = parse_secs(raw, WIDE_LOCK_MIN_MS);
    if ms > WIDE_LOCK_MIN_MS_MAX {
        eprintln!(
            "vitral: VITRAL_EXT_WIDE_LOCK_MIN_MS={ms} is above the maximum; \
             using {WIDE_LOCK_MIN_MS_MAX}"
        );
        return WIDE_LOCK_MIN_MS_MAX;
    }
    ms
}

/// `orders*` -> `^orders.*$`; literal punctuation goes in a bracket so no escape is needed.
fn glob_regex(glob: &str) -> Option<String> {
    let mut re = String::from("^");
    for c in glob.chars() {
        match c {
            '*' => re.push_str(".*"),
            c if c.is_ascii_alphanumeric() => re.push(c),
            '_' | '-' | '.' => {
                re.push('[');
                re.push(c);
                re.push(']');
            }
            _ => return None,
        }
    }
    re.push('$');
    Some(re)
}

/// Matches the restricted patterns `glob_regex` builds (no regex crate needed).
fn regex_like(re: &str, text: &str) -> bool {
    // Rebuild the glob from the regex: `.*` is a wildcard, `[x]` a literal x.
    let mut glob = Vec::new();
    let chars: Vec<char> = re
        .trim_start_matches('^')
        .trim_end_matches('$')
        .chars()
        .collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '.' if chars.get(i + 1) == Some(&'*') => {
                glob.push(None);
                i += 2;
            }
            '[' => {
                glob.push(Some(chars[i + 1]));
                i += 3;
            }
            c => {
                glob.push(Some(c));
                i += 1;
            }
        }
    }
    fn go(glob: &[Option<char>], text: &[char]) -> bool {
        match glob.split_first() {
            None => text.is_empty(),
            Some((None, rest)) => (0..=text.len()).any(|n| go(rest, &text[n..])),
            Some((Some(c), rest)) => text.first() == Some(c) && go(rest, &text[1..]),
        }
    }
    go(&glob, &text.chars().collect::<Vec<_>>())
}

fn lit(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

const TABLES_SQL: &str = r#"
create unlogged table if not exists ext_pending (
  seq bigserial primary key,
  xid xid8 not null default pg_current_xact_id(),
  changes jsonb not null,
  tenants text[] not null default '{}',
  wide boolean not null default false
);
-- The `commits.origin` the flush writes for what a row stages: `ext` for the triggers, `ext-hint`
-- or `ext-notify` for `vitral_ext_hint`. Added to an install made before the function existed,
-- and only then: the ALTER takes a lock that blocks every writer, which a reinstall of an install
-- that has the column (the watchdog's repair, say) must not do.
do $do$
begin
  if not exists (select 1 from pg_attribute
                  where attrelid = 'ext_pending'::regclass and attname = 'origin' and not attisdropped) then
    alter table ext_pending add column origin text not null default 'ext';
  end if;
end $do$;
create index if not exists ext_pending_xid on ext_pending (xid);
create unlogged table if not exists ext_mark (xid xid8 not null default pg_current_xact_id());
create index if not exists ext_mark_xid on ext_mark (xid);
-- Where the reconciler (`extreconcile.rs`) got to: the last `commits.num` it handled. A logged
-- table, so a crash does not send it back to the start.
create table if not exists ext_reconcile_state (
  id boolean primary key default true check (id),
  cursor bigint not null default 0,
  scanned_at timestamptz not null default now()
);
-- Documents the reconciler failed to sync, with the passes in a row that failed. At or over the
-- configured limit the document is skipped (quarantined) so the cursor can move on; a later
-- successful sync removes the row.
create table if not exists ext_reconcile_skipped (
  table_name text not null,
  id text not null,
  attempts integer not null default 0,
  last_error text not null default '',
  last_at timestamptz not null default now(),
  primary key (table_name, id)
);
-- State of the limit on table-wide flushes (`VITRAL_EXT_WIDE_LOCK_MIN_MS`). Sequences, not a table:
-- a sequence is read and written outside the transaction's snapshot and never conflicts, so a
-- writer on REPEATABLE READ or SERIALIZABLE cannot fail on a concurrent update of a state row.
-- `ext_wide_last` holds the time, in milliseconds since the epoch, at which the last table-wide
-- flush took the exclusive scope lock (never called: none did yet); `ext_wide_throttled` counts the
-- flushes that slept for the rest of the interval. A rollback does not undo either: the lock was
-- taken.
create sequence if not exists ext_wide_last;
create sequence if not exists ext_wide_throttled;
"#;

/// FNV-1a over the UTF-8 bytes, as a signed 32-bit integer: the same value as
/// `mutate::tenant_key`, so the flush takes the same advisory locks an engine commit takes.
const TENANT_KEY_SQL: &str = r#"
create or replace function vitral_tenant_key(t text) returns integer
language plpgsql immutable strict as $fn$
declare b bytea := convert_to(t, 'UTF8'); h bigint := 2166136261; i integer;
begin
  for i in 0 .. length(b) - 1 loop
    h := ((h # get_byte(b, i)) * 16777619) & 4294967295;
  end loop;
  if h >= 2147483648 then h := h - 4294967296; end if;
  return h::integer;
end $fn$;
"#;

/// Helpers. `vitral_ext_slim` mirrors `anno::slim` (values over 128 bytes become
/// `{"$omitted": true}`; objects and arrays are measured by their jsonb text, which is a little
/// longer than serde's compact form, so a few more values are omitted: over-invalidation only).
const HELPERS_SQL: &str = r#"
create or replace function vitral_ext_slim(d jsonb) returns jsonb language sql immutable as $fn$
  select case when jsonb_typeof(d) = 'object' then
    coalesce((select jsonb_object_agg(e.key, case
        when e.key in ('id', 'tenantId') then e.value
        when jsonb_typeof(e.value) = 'string' and octet_length(e.value #>> '{}') > 128
          then '{"$omitted": true}'::jsonb
        when jsonb_typeof(e.value) in ('array', 'object') and octet_length(e.value::text) > 128
          then '{"$omitted": true}'::jsonb
        else e.value end) from jsonb_each(d) e), '{}'::jsonb)
  else d end
$fn$;

create or replace function vitral_ext_untrusted(t text, d jsonb) returns boolean
language sql immutable as $fn$
  select d is not null and (t is null or t = '' or (d ->> 'tenantId') is distinct from t)
$fn$;

create or replace function vitral_ext_coarse(tbl text, ten text) returns jsonb
language sql immutable as $fn$
  select jsonb_build_object('table', tbl, 'id', '*', 'tenantId', ten,
                            'before', '{"$unknown": true}'::jsonb, 'after', '{"$unknown": true}'::jsonb)
$fn$;
"#;

/// Every SECURITY DEFINER function below pins `search_path = pg_catalog, <schema>, pg_temp` (the
/// temporary schema last) and names its relations with the schema: a session that creates a TEMP
/// table called `ext_pending`, `ext_mark` or `commits` (or a function in `pg_temp`) must not be
/// able to make the owner write into it or run its triggers. Functions and operators are never
/// looked up in `pg_temp` implicitly, and the transition tables (`new_rows`, `old_rows`) are
/// named relations that take precedence over any table.
///
/// Stage, then arm (once per cycle), then insert the mark, in that order: with
/// `SET CONSTRAINTS ALL IMMEDIATE` the flush fires inside the `insert into ext_mark` and resets the
/// setting; setting it after the insert would leave it stuck and lose statements 2..n. The staging
/// insert and the arming are outside any EXCEPTION block (no subtransaction per statement).
const STAGE_SQL: &str = r#"
-- An earlier build of this function installed a four-argument `vitral_ext_stage` with a default.
-- Left next to the three-argument one it would make every capture call ambiguous.
drop function if exists vitral_ext_stage(jsonb, text[], boolean, text);
create or replace function vitral_ext_stage(p_changes jsonb, p_tenants text[], p_wide boolean)
returns void language plpgsql security definer set search_path = pg_catalog, @SCHEMA@, pg_temp as $fn$
declare x text := pg_current_xact_id()::text;
begin
  insert into @SCHEMA@.ext_pending (changes, tenants, wide) values (p_changes, p_tenants, p_wide);
  if coalesce(current_setting('vitral.ext_mark', true), '') <> x then
    perform set_config('vitral.ext_mark', x, true);
    insert into @SCHEMA@.ext_mark default values;
  end if;
end $fn$;

-- The same for a row that carries its own `commits.origin` (`vitral_ext_hint` stages with it). A
-- function of its own, not an overload of the one above that has a default: a process that
-- installs the three-argument text above (an older engine, or a rollback) must not find a second
-- function that a three-argument call also matches, which would make every capture call ambiguous.
--
-- It arms on the mark row, not on the setting alone: any session can set `vitral.ext_mark` to its
-- own transaction id, and a hint that trusted the setting would stage rows that no flush ever
-- delivers or deletes. The setting is still written, so the triggers' staging does not insert a
-- second mark.
create or replace function vitral_ext_stage_as(p_changes jsonb, p_tenants text[], p_wide boolean,
                                               p_origin text)
returns void language plpgsql security definer set search_path = pg_catalog, @SCHEMA@, pg_temp as $fn$
declare x text := pg_current_xact_id()::text;
begin
  insert into @SCHEMA@.ext_pending (changes, tenants, wide, origin)
  values (p_changes, p_tenants, p_wide, p_origin);
  if not exists (select 1 from @SCHEMA@.ext_mark where xid = pg_current_xact_id()) then
    perform set_config('vitral.ext_mark', x, true);
    insert into @SCHEMA@.ext_mark default values;
  end if;
end $fn$;
"#;

/// Runs at COMMIT (or at the end of each statement under `SET CONSTRAINTS ALL IMMEDIATE`).
const FLUSH_SQL: &str = r#"
create or replace function vitral_ext_flush() returns trigger
language plpgsql security definer set search_path = pg_catalog, @SCHEMA@, pg_temp as $fn$
declare
  x xid8 := pg_current_xact_id();
  v_changes jsonb;
  v_tenants text[];
  v_wide boolean;
  v_origin text;
  k integer;
  v_last bigint;
  v_called boolean;
  v_wait bigint;
  v_held boolean;
begin
  -- Disarm first: a later write in this transaction arms again and gets its own flush.
  perform set_config('vitral.ext_mark', '', true);
  delete from @SCHEMA@.ext_mark where xid = x;
  -- An engine write (a pool without the application_name marker): its commit row is already
  -- there. Only rows with origin 'engine' count: this flush's own earlier 'ext' row has the same
  -- xid and must not make a second flush discard its changes.
  if exists (select 1 from @SCHEMA@.commits where xid = x and origin = 'engine') then
    delete from @SCHEMA@.ext_pending where xid = x;
    return null;
  end if;
  -- One commit per transaction, so one origin. Anything the triggers staged makes it `ext`, and
  -- the reconciler then rebuilds everything the commit lists (a hint that asked for no rebuild
  -- included: a little more work, the same result). Otherwise it is `ext-hint` if any hint asked
  -- for the rebuild, and `ext-notify` if none did.
  select bool_or(wide),
         case when bool_or(origin = 'ext') then 'ext'
              when bool_or(origin = 'ext-hint') then 'ext-hint'
              else 'ext-notify' end
    into v_wide, v_origin from @SCHEMA@.ext_pending where xid = x;
  if v_wide is null then
    return null;
  end if;
  select jsonb_agg(e.c order by p.seq, e.o) into v_changes
    from @SCHEMA@.ext_pending p cross join lateral jsonb_array_elements(p.changes) with ordinality as e(c, o)
   where p.xid = x;
  select coalesce(array_agg(distinct t), '{}') into v_tenants
    from @SCHEMA@.ext_pending p cross join lateral unnest(p.tenants) t where p.xid = x;
  delete from @SCHEMA@.ext_pending where xid = x;

  if not v_wide and cardinality(v_tenants) > @TENANT_CAP@ then
    v_wide := true;
  end if;
  if v_wide then
    select jsonb_agg(vitral_ext_coarse(t, '*')) into v_changes
      from (select distinct c ->> 'table' as t from jsonb_array_elements(v_changes) c) q;
    v_tenants := '{}';
  elsif jsonb_array_length(v_changes) > @TXN_ROW_CAP@ then
    select jsonb_agg(vitral_ext_coarse(t, ten)) into v_changes
      from (select distinct c ->> 'table' as t, ten
              from jsonb_array_elements(v_changes) c
              cross join lateral unnest(array[c ->> 'tenantId', c -> 'before' ->> 'tenantId']) ten
             where ten is not null) q;
  end if;

  -- The engine's own lock protocol (mutate::lock_scope), so optimistic validation stays sound.
  if v_wide then
    -- The limit on how often the exclusive scope lock is taken. Lock order: this gate, then the
    -- scope lock; an engine commit never takes the gate. A writer that waits here (for the gate
    -- or in the sleep) holds no scope lock. The sleep is at most the setting. Two cases skip the
    -- wait, both read from `pg_locks` (on this path only, so the engine's commits and the
    -- row-level flushes do not pay for it):
    --   * This transaction already holds the scope lock, shared or exclusive, from an earlier
    --     flush (`SET CONSTRAINTS ALL IMMEDIATE`). Asking for the gate while holding it would
    --     invert the order and can deadlock with the writer that holds the gate.
    --   * It holds a lock on `documents` that conflicts with the engine's row writes (`TRUNCATE`
    --     takes ACCESS EXCLUSIVE). Sleeping with it held would stop every engine read and write of
    --     `documents` for the whole wait.
    if @WIDE_MIN_MS@ > 0 then
      -- `pg_locks` is a view over `pg_lock_status()`, which locks every lock partition and walks each
      -- backend's fast-path slots: deliberate, and cheap at the rate table-wide flushes run at.
      select exists (
               select 1 from pg_locks l
                where l.pid = pg_backend_pid() and l.granted
                  and l.database = (select d.oid from pg_database d where d.datname = current_database())
                  and ((l.locktype = 'advisory' and l.classid = 58234 and l.objid = 0 and l.objsubid = 2)
                       or (l.locktype = 'relation'
                           and l.relation = $q$@SCHEMA@.documents$q$::regclass
                           and l.mode in ('ShareLock', 'ShareRowExclusiveLock', 'ExclusiveLock',
                                          'AccessExclusiveLock'))))
        into v_held;
      if not v_held then
        perform pg_advisory_xact_lock(@GATE_CLASS@, hashtext(@SCHEMA_LIT@));
        select last_value, is_called into v_last, v_called from @SCHEMA@.ext_wide_last;
        if v_called then
          v_wait := v_last + @WIDE_MIN_MS@ - (extract(epoch from clock_timestamp()) * 1000)::bigint;
          if v_wait > 0 then
            perform nextval($q$@SCHEMA@.ext_wide_throttled$q$::regclass);
            perform pg_sleep(least(v_wait, @WIDE_MIN_MS@) / 1000.0);
          end if;
        end if;
      end if;
    end if;
    perform pg_advisory_xact_lock(58234, 0);
    if @WIDE_MIN_MS@ > 0 then
      perform setval($q$@SCHEMA@.ext_wide_last$q$::regclass,
                     (extract(epoch from clock_timestamp()) * 1000)::bigint);
    end if;
  else
    perform pg_advisory_xact_lock_shared(58234, 0);
    for k in select distinct vitral_tenant_key(t) as kk from unnest(v_tenants) t order by kk loop
      perform pg_advisory_xact_lock(58235, k);
    end loop;
  end if;
  insert into @SCHEMA@.commits (changed, tenants, wide, origin, at)
  values (v_changes, v_tenants, v_wide, v_origin, clock_timestamp());
  return null;
end $fn$;
"#;

/// One per operation: only the source of the rows differs (the transition tables).
const CAPTURE_SQL: &str = r#"
create or replace function vitral_ext_capture_@OP@() returns trigger
language plpgsql security definer set search_path = pg_catalog, @SCHEMA@, pg_temp as $fn$
declare
  v_n bigint;
  v_wide boolean;
  v_tables text[];
  v_changes jsonb;
  v_tenants text[] := '{}';
begin
  if current_setting('application_name', true) like 'vitral-engine%' then
    return null;
  end if;
  -- Only pure computation sits in the EXCEPTION block: a failure here degrades to a global
  -- change instead of failing the writer's statement.
  begin
    with r as (@ROWS@)
    select count(*),
           coalesce(bool_or(vitral_ext_untrusted(ot, od) or vitral_ext_untrusted(nt, nd)), false),
           array_agg(distinct tbl)
      into v_n, v_wide, v_tables from r;
    if v_n = 0 then
      return null;
    end if;
    if v_wide then
      -- Unknown tenant, or the tenant_id column and data->>'tenantId' disagree (OLD or NEW).
      select jsonb_agg(vitral_ext_coarse(t, '*')) into v_changes from unnest(v_tables) t;
    elsif v_n > @K@ then
      with r as (@ROWS@),
           p as (select distinct tbl, ten from r cross join lateral unnest(array[ot, nt]) ten
                  where ten is not null)
      select jsonb_agg(vitral_ext_coarse(tbl, ten)), array_agg(distinct ten)
        into v_changes, v_tenants from p;
    else
      with r as (@ROWS@)
      select jsonb_agg(jsonb_build_object('table', tbl, 'id', id, 'tenantId', coalesce(nt, ot),
                                          'before', vitral_ext_slim(od), 'after', vitral_ext_slim(nd))
                       order by tbl, id),
             (select array_agg(distinct ten) from r cross join lateral unnest(array[ot, nt]) ten
               where ten is not null)
        into v_changes, v_tenants from r;
    end if;
  exception when others then
    v_wide := true;
    v_tenants := '{}';
    v_changes := jsonb_build_array(vitral_ext_coarse('*', '*'));
  end;
  perform vitral_ext_stage(v_changes, coalesce(v_tenants, '{}'), v_wide);
  return null;
end $fn$;
"#;

const TRUNCATE_SQL: &str = r#"
create or replace function vitral_ext_capture_trunc() returns trigger
language plpgsql security definer set search_path = pg_catalog, @SCHEMA@, pg_temp as $fn$
begin
  if current_setting('application_name', true) like 'vitral-engine%' then
    return null;
  end if;
  -- `documents` holds every table: a truncate is a global change, whatever the allowlist says.
  perform vitral_ext_stage(jsonb_build_array(vitral_ext_coarse('*', '*')), '{}', true);
  return null;
end $fn$;
"#;

/// What a writer calls in its own transaction to announce a change the triggers cannot see (a bulk
/// load after `ALTER TABLE documents DISABLE TRIGGER`, say). The same request as
/// `POST /admin/external-write` (`exthint.rs`: same checks, same limits, same scopes), staged with
/// `vitral_ext_stage_as` and delivered by the flush at COMMIT, so it commits or rolls back with the
/// writer's own writes and takes the locks of any other external commit.
///
/// `SECURITY DEFINER` because the caller has no rights on the staging tables and none on
/// `vitral_ext_stage_as`, which accepts any change list. This function takes none: it checks its
/// arguments and builds the only changes a hint can make (one coarse change per tenant or table,
/// or one per id), so a caller can make subscribers re-run and derived data be rebuilt, and nothing
/// else. It reads no data and writes no document. Not executable by PUBLIC (`REVOKE_SQL`): the
/// operator grants `EXECUTE` to the writer roles that may announce.
///
/// Unlike the HTTP route, the table must be one the allowlist names: a role that can call this is
/// not the operator.
const HINT_SQL: &str = r#"
create or replace function vitral_ext_hint(table_name text, tenant_id text default null,
                                           ids text[] default null, rebuild boolean default true)
returns void language plpgsql security definer set search_path = pg_catalog, @SCHEMA@, pg_temp as $fn$
declare
  -- Control characters (Unicode category Cc), which the route refuses too. This and the byte
  -- limits (`octet_length`) assume a UTF8 database: the `\u0080` escapes are an error in
  -- SQL_ASCII, and mean other bytes (and `octet_length` counts other bytes) in other encodings.
  c_ctl constant text := E'[\u0001-\u001f\u007f-\u009f]';
  v_tenant text := coalesce(tenant_id, '*');
  v_origin text := case when coalesce(rebuild, true) then 'ext-hint' else 'ext-notify' end;
  v_ids text[];
  v_changes jsonb;
begin
  -- Without the flush trigger (the feature turned off by an older engine, which leaves this
  -- function behind, or the trigger dropped or disabled) nothing would deliver what is staged: it
  -- would pile up in the unlogged staging tables and the caller would never know.
  if not exists (select 1 from pg_catalog.pg_trigger
                  where tgrelid = $q$@SCHEMA@.ext_mark$q$::regclass
                    and tgname = 'vitral_ext_flush' and tgenabled = 'A' and not tgisinternal) then
    raise exception 'vitral_ext_hint: the external-write capture is not installed or its flush trigger is not enabled'
      using errcode = '55000';
  end if;
  -- `*` as a table is the capture's marker for "every table": never a hint.
  if table_name is null or table_name = '' or table_name = '*'
     or octet_length(table_name) > @MAX_TABLE@ or table_name ~ c_ctl then
    raise exception 'vitral_ext_hint: table_name: a document table name of 1 to @MAX_TABLE@ characters, without control characters'
      using errcode = '22023';
  end if;
  if not vitral_ext_allowed(table_name) then
    raise exception 'vitral_ext_hint: table_name: "%" is a reserved name or is not listed in VITRAL_EXTERNAL_WRITES', table_name
      using errcode = '22023';
  end if;
  if v_tenant = '' or octet_length(v_tenant) > @MAX_TENANT@ or v_tenant ~ c_ctl then
    raise exception 'vitral_ext_hint: tenant_id: 1 to @MAX_TENANT@ characters, or "*" (or null) for every tenant'
      using errcode = '22023';
  end if;
  if ids is not null then
    if cardinality(ids) = 0 then
      raise exception 'vitral_ext_hint: ids: leave it out to name the whole tenant or table'
        using errcode = '22023';
    end if;
    if cardinality(ids) > @MAX_IDS@ then
      raise exception 'vitral_ext_hint: ids: at most @MAX_IDS@ per call' using errcode = '22023';
    end if;
    if v_tenant = '*' then
      raise exception 'vitral_ext_hint: ids: name the tenant they belong to (tenant_id is not "*" or null)'
        using errcode = '22023';
    end if;
    if exists (select 1 from unnest(ids) i
                where i is null or i = '' or octet_length(i) > @MAX_ID@ or i ~ c_ctl) then
      raise exception 'vitral_ext_hint: ids: each is 1 to @MAX_ID@ characters, without control characters'
        using errcode = '22023';
    end if;
    -- Sorted by bytes, as the route sorts them.
    select array_agg(distinct i collate "C" order by i collate "C") into v_ids from unnest(ids) i;
  end if;

  -- The shapes of `exthint.rs`: a coarse change of the (table, tenant) that also names one
  -- document (`before` is the marker, `after` is null) per id, or one coarse change.
  if v_ids is not null then
    select jsonb_agg(jsonb_build_object('table', table_name, 'id', i, 'tenantId', v_tenant,
                                        'before', '{"$unknown": true}'::jsonb, 'after', null::jsonb)
                     order by i collate "C")
      into v_changes from unnest(v_ids) i;
    perform vitral_ext_stage_as(v_changes, array[v_tenant], false, v_origin);
  elsif v_tenant = '*' then
    perform vitral_ext_stage_as(jsonb_build_array(vitral_ext_coarse(table_name, '*')), '{}', true,
                                v_origin);
  else
    perform vitral_ext_stage_as(jsonb_build_array(vitral_ext_coarse(table_name, v_tenant)),
                                array[v_tenant], false, v_origin);
  end if;
end $fn$;
"#;

const INSERT_ROWS: &str = "select table_name as tbl, id, null::text as ot, tenant_id as nt, \
    null::jsonb as od, data as nd from new_rows where vitral_ext_allowed(table_name)";
const DELETE_ROWS: &str = "select table_name as tbl, id, tenant_id as ot, null::text as nt, \
    data as od, null::jsonb as nd from old_rows where vitral_ext_allowed(table_name)";
// A key update leaves old and new rows unpaired: they come out as a delete plus an insert.
const UPDATE_ROWS: &str = "select coalesce(o.table_name, n.table_name) as tbl, coalesce(o.id, n.id) as id, \
    o.tenant_id as ot, n.tenant_id as nt, o.data as od, n.data as nd \
    from old_rows o full join new_rows n on o.table_name = n.table_name and o.id = n.id \
    where (o.table_name is not null and vitral_ext_allowed(o.table_name)) \
       or (n.table_name is not null and vitral_ext_allowed(n.table_name))";

const TRIGGERS_SQL: &str = r#"
drop trigger if exists vitral_ext_ins on documents;
create trigger vitral_ext_ins after insert on documents
  referencing new table as new_rows for each statement execute function vitral_ext_capture_ins();
drop trigger if exists vitral_ext_upd on documents;
create trigger vitral_ext_upd after update on documents
  referencing old table as old_rows new table as new_rows
  for each statement execute function vitral_ext_capture_upd();
drop trigger if exists vitral_ext_del on documents;
create trigger vitral_ext_del after delete on documents
  referencing old table as old_rows for each statement execute function vitral_ext_capture_del();
drop trigger if exists vitral_ext_trunc on documents;
create trigger vitral_ext_trunc after truncate on documents
  for each statement execute function vitral_ext_capture_trunc();
drop trigger if exists vitral_ext_flush on ext_mark;
create constraint trigger vitral_ext_flush after insert on ext_mark
  deferrable initially deferred for each row execute function vitral_ext_flush();
alter table documents enable always trigger vitral_ext_ins;
alter table documents enable always trigger vitral_ext_upd;
alter table documents enable always trigger vitral_ext_del;
alter table documents enable always trigger vitral_ext_trunc;
alter table ext_mark enable always trigger vitral_ext_flush;
"#;

/// Nothing here is meant to be called by a session, except `vitral_ext_hint` by the roles the
/// operator grants it to: the trigger functions run as triggers, and the helpers run inside them
/// as the owner. Functions are executable by PUBLIC by default, and `vitral_ext_stage` is a plain
/// function (not a trigger function): left open, any role that can reach the schema could write
/// `commits` and take the engine's advisory locks as the owner. A direct call of a trigger
/// function fails anyway ("trigger functions can only be called as triggers"); the revoke is for
/// good measure. `vitral_ext_hint` is revoked from PUBLIC like the rest; a grant to a role
/// survives a reinstall (`create or replace` keeps it). Part of the install text, so part of the
/// fingerprint.
const REVOKE_SQL: &str = r#"
revoke execute on function @SCHEMA@.vitral_tenant_key(text) from public;
revoke execute on function @SCHEMA@.vitral_ext_slim(jsonb) from public;
revoke execute on function @SCHEMA@.vitral_ext_untrusted(text, jsonb) from public;
revoke execute on function @SCHEMA@.vitral_ext_coarse(text, text) from public;
revoke execute on function @SCHEMA@.vitral_ext_allowed(text) from public;
revoke execute on function @SCHEMA@.vitral_ext_stage(jsonb, text[], boolean) from public;
revoke execute on function @SCHEMA@.vitral_ext_stage_as(jsonb, text[], boolean, text) from public;
revoke execute on function @SCHEMA@.vitral_ext_hint(text, text, text[], boolean) from public;
revoke execute on function @SCHEMA@.vitral_ext_flush() from public;
revoke execute on function @SCHEMA@.vitral_ext_capture_ins() from public;
revoke execute on function @SCHEMA@.vitral_ext_capture_upd() from public;
revoke execute on function @SCHEMA@.vitral_ext_capture_del() from public;
revoke execute on function @SCHEMA@.vitral_ext_capture_trunc() from public;
"#;

/// What the install found before it created anything: the oids of the staging tables, their
/// sequences and the `vitral_*` functions that already exist, in a transaction-local setting that
/// [`STRIP_SQL`] reads. Run first, in the transaction of the install.
const SNAPSHOT_SQL: &str = r#"
select set_config('vitral.ext_existing', coalesce((
  select string_agg(oid::text, ',') from (
    select c.oid from pg_class c
     where c.relnamespace = (select oid from pg_namespace where nspname = current_schema())
       and c.relname like 'ext\_%'
    union all
    select p.oid from pg_proc p
     where p.pronamespace = (select oid from pg_namespace where nspname = current_schema())
       and p.proname like 'vitral\_%') x), ''), true);
"#;

/// Removes every privilege of anybody but the owner on what the install has just created: the
/// staging tables, their sequences and the functions. Default privileges (`ALTER DEFAULT PRIVILEGES`)
/// grant on every new object, and nobody granted anything on these on purpose: the engine owns them
/// and only it, the capture triggers and the roles the operator grants `vitral_ext_hint` to use
/// them. Without this, a role the default privileges name would be refused at the first start, after
/// the fingerprint is written.
///
/// Only what did not exist at the start of the install (`SNAPSHOT_SQL`): an object the install
/// replaces keeps its grants, `vitral_ext_hint`'s among them, and a grant the operator made on a
/// staging table (`SELECT` for a monitor, say) stays.
const STRIP_SQL: &str = r#"
do $do$
declare
  r record;
  g record;
  existing text[];
begin
  if current_setting('vitral.ext_existing', true) is null then
    return;
  end if;
  existing := string_to_array(current_setting('vitral.ext_existing'), ',');
  for r in
    select c.relkind, c.relowner,
           quote_ident(n.nspname) || '.' || quote_ident(c.relname) as ident,
           coalesce(c.relacl, acldefault((case when c.relkind = 'S' then 's' else 'r' end)::"char", c.relowner)) as acl
      from pg_class c join pg_namespace n on n.oid = c.relnamespace
     where c.relnamespace = (select oid from pg_namespace where nspname = current_schema())
       and c.relkind in ('r', 'S')
       and (c.relname = any (array[@STATE_TABLES@]::text[]) or (c.relkind = 'S' and c.relname like 'ext\_%'))
       and c.oid::text <> all (existing)
  loop
    for g in select distinct a.grantee from aclexplode(r.acl) a where a.grantee <> r.relowner loop
      execute format('revoke all on %s %s from %s',
                     case when r.relkind = 'S' then 'sequence' else 'table' end, r.ident,
                     case when g.grantee = 0 then 'public' else quote_ident(pg_get_userbyid(g.grantee)) end);
    end loop;
  end loop;
  for r in
    select p.proowner,
           quote_ident(n.nspname) || '.' || quote_ident(p.proname) || '(' || oidvectortypes(p.proargtypes) || ')' as ident,
           coalesce(p.proacl, acldefault('f', p.proowner)) as acl
      from pg_proc p join pg_namespace n on n.oid = p.pronamespace
     where p.pronamespace = (select oid from pg_namespace where nspname = current_schema())
       and p.proname like 'vitral\_%'
       and p.oid::text <> all (existing)
  loop
    for g in select distinct a.grantee from aclexplode(r.acl) a where a.grantee <> r.proowner loop
      execute format('revoke all on function %s from %s', r.ident,
                     case when g.grantee = 0 then 'public' else quote_ident(pg_get_userbyid(g.grantee)) end);
    end loop;
  end loop;
end $do$;
"#;

const DROP_SQL: &str = r#"
drop trigger if exists vitral_ext_ins on documents;
drop trigger if exists vitral_ext_upd on documents;
drop trigger if exists vitral_ext_del on documents;
drop trigger if exists vitral_ext_trunc on documents;
drop trigger if exists vitral_ext_flush on ext_mark;
drop function if exists vitral_ext_capture_ins();
drop function if exists vitral_ext_capture_upd();
drop function if exists vitral_ext_capture_del();
drop function if exists vitral_ext_capture_trunc();
drop function if exists vitral_ext_flush();
drop function if exists vitral_ext_hint(text, text, text[], boolean);
drop function if exists vitral_ext_stage_as(jsonb, text[], boolean, text);
drop function if exists vitral_ext_stage(jsonb, text[], boolean);
drop function if exists vitral_ext_stage(jsonb, text[], boolean, text);
drop function if exists vitral_ext_allowed(text);
drop function if exists vitral_ext_slim(jsonb);
drop function if exists vitral_ext_untrusted(text, jsonb);
drop function if exists vitral_ext_coarse(text, text);
drop function if exists vitral_tenant_key(text);
"#;

/// The install script for `schema`, in two parts: the staging tables and the tenant-key function
/// (what the parity probe needs), then everything else. The same text and settings give the same
/// fingerprint, so a boot with an unchanged configuration runs no DDL.
fn install_parts(schema: &str, cfg: &Config) -> (String, String) {
    let raw_schema = schema;
    let schema = quote_ident(schema);
    let sub = |text: &str| {
        text.replace("@SCHEMA@", &schema)
            .replace("@TENANT_CAP@", &cfg.tenant_cap.to_string())
            .replace("@TXN_ROW_CAP@", &cfg.txn_row_cap.to_string())
            .replace("@WIDE_MIN_MS@", &cfg.wide_lock_min_ms.to_string())
            .replace("@GATE_CLASS@", &WIDE_GATE_CLASS.to_string())
            .replace("@SCHEMA_LIT@", &lit(raw_schema))
            .replace("@MAX_TABLE@", &crate::exthint::MAX_TABLE.to_string())
            .replace("@MAX_TENANT@", &crate::exthint::MAX_TENANT.to_string())
            .replace("@MAX_ID@", &crate::exthint::MAX_ID.to_string())
            .replace("@MAX_IDS@", &crate::exthint::MAX_IDS.to_string())
    };
    let allowed = format!(
        "create or replace function vitral_ext_allowed(t text) returns boolean \
         language sql immutable as $fn$ select not (starts_with(t, '{}') or t = any (array[{}]::text[])) \
         and ({}) $fn$;",
        crate::auth_area::RESERVED_PREFIX,
        crate::auth_area::exact_reserved_names()
            .map(lit)
            .collect::<Vec<_>>()
            .join(", "),
        cfg.allowed_expr()
    );
    let mut pre = String::new();
    pre.push_str(SNAPSHOT_SQL);
    pre.push_str(TABLES_SQL);
    pre.push_str(TENANT_KEY_SQL);
    let mut sql = String::new();
    sql.push_str(HELPERS_SQL);
    sql.push_str(&allowed);
    sql.push_str(&sub(STAGE_SQL));
    sql.push_str(&sub(FLUSH_SQL));
    for (op, rows) in [
        ("ins", INSERT_ROWS),
        ("upd", UPDATE_ROWS),
        ("del", DELETE_ROWS),
    ] {
        sql.push_str(
            &sub(CAPTURE_SQL)
                .replace("@OP@", op)
                .replace("@ROWS@", rows)
                .replace("@K@", &cfg.stmt_row_cap.to_string()),
        );
    }
    sql.push_str(&sub(TRUNCATE_SQL));
    sql.push_str(&sub(HINT_SQL));
    sql.push_str(&sub(REVOKE_SQL));
    sql.push_str(TRIGGERS_SQL);
    sql.push_str(&STRIP_SQL.replace("@STATE_TABLES@", &STATE_TABLES.map(lit).join(", ")));
    (pre, sql)
}

/// The full install script (both parts).
pub fn install_sql(schema: &str, cfg: &Config) -> String {
    let (pre, rest) = install_parts(schema, cfg);
    format!("{pre}{rest}")
}

pub fn fingerprint(sql: &str) -> String {
    Sha256::digest(sql.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Boot step. Enabled: install or upgrade the objects (idempotent, serialized by an advisory
/// lock, DDL under a short `lock_timeout` with retries) and check that the SQL tenant key agrees
/// with the Rust one, before any trigger exists. Disabled: drop the objects if a previous run left
/// them (a catalog lookup first, so a normal boot takes no lock on `documents`).
pub async fn ensure(pool: &PgPool, cfg: &Config) -> Result<(), String> {
    ensure_with(pool, cfg, crate::mutate::tenant_key).await
}

/// `ensure` with the Rust side of the tenant-key check as a parameter, so a test can make it
/// disagree. Production passes `mutate::tenant_key`.
#[doc(hidden)]
pub async fn ensure_with(
    pool: &PgPool,
    cfg: &Config,
    rust_key: fn(&str) -> i32,
) -> Result<(), String> {
    let schema: String = sqlx::query_scalar("SELECT current_schema()")
        .fetch_one(pool)
        .await
        .map_err(|err| format!("{err} in: external writes"))?;
    let installed = installed_triggers(pool, &schema).await?;
    if !cfg.enabled() {
        // The hint functions count too: a release that switched the capture off before this one
        // existed drops the triggers and leaves them.
        if installed == 0 && installed_hint_functions(pool, &schema).await? == 0 {
            return Ok(());
        }
        return match run_locked(pool, &Job::Remove, rust_key).await {
            Ok(_) => Ok(()),
            // The objects belong to another role (for example after a restore without ownership)
            // and this role may not drop them. Starting matters more than the cleanup: the
            // leftover triggers keep capturing until someone with the right role drops them.
            Err(fail) if fail.code.as_deref() == Some("42501") => {
                eprintln!(
                    "vitral: external writes are off, but the capture objects are still installed \
                     and this role cannot drop them ({}); starting anyway. Drop the `vitral_ext_*` \
                     triggers and functions as their owner, or fix their ownership",
                    explain_denied(pool, &schema, fail.msg).await
                );
                Ok(())
            }
            Err(fail) => Err(fail.msg),
        };
    }
    // Before anything is installed or started: the capture functions are `SECURITY DEFINER` with
    // the schema on their `search_path`, so a role that can create objects there could plant an
    // overload that runs as this role. An existing install is left alone (not dropped); the start
    // is refused.
    let holders = create_holders(pool, &schema).await?;
    if !holders.is_empty() {
        let schema = quote_ident(&schema);
        let list = holders.join(", ");
        return Err(format!(
            "external writes: {list} can CREATE in schema {schema}, and the capture functions \
             run as the engine role with that schema on their search_path, so such a role could \
             plant an overload that runs as the engine; refusing to enable the capture. Run \
             `REVOKE CREATE ON SCHEMA {schema} FROM PUBLIC` (and from the other roles listed)"
        ));
    }
    // What the install cannot change (who owns an object, who holds a privilege the install did not
    // create) is checked before it, so a start that is refused for it has not touched the install:
    // no trigger is added to `documents` for an engine that then does not run.
    let facts = owner_facts(pool, &schema).await?;
    let problems = judge(&schema, &facts, Check::BeforeInstall);
    if !problems.is_empty() {
        return Err(format!(
            "external writes: the capture objects are not owned or protected as the capture \
             needs (its functions run as their owner, so no other role may own them, call them \
             or write its tables); refusing to start, and nothing was installed or changed by \
             this start. Run the statements below:{}",
            problem_list(&problems)
        ));
    }
    install_checked(pool, cfg, &schema, rust_key, false, false).await?;
    // After the install too: it puts back the revokes and the `SECURITY DEFINER` settings it owns,
    // so what is left is what it cannot fix. An install that finds the fingerprint it wants runs no
    // DDL, and so does not repair any of this: a restore without privileges, or a function altered
    // since, is caught here.
    let mut facts = owner_facts(pool, &schema).await?;
    let mut problems = judge(&schema, &facts, Check::Full);
    // When all that is left is what the install itself puts right, on functions this role owns,
    // run it in full, whatever the fingerprint says, and look again.
    if !problems.is_empty() && install_puts_right(&schema, &facts) {
        eprintln!(
            "vitral: external writes: {} privilege or setting problem(s) on the capture functions, \
             all of them ones the install puts right (a restore without privileges, say); \
             reinstalling",
            problems.len()
        );
        install_checked(pool, cfg, &schema, rust_key, false, true).await?;
        facts = owner_facts(pool, &schema).await?;
        problems = judge(&schema, &facts, Check::Full);
    }
    if !problems.is_empty() {
        return Err(format!(
            "external writes: the capture objects are not owned or protected as the capture \
             needs (its functions run as their owner, so no other role may own them, call them \
             or write its tables); refusing to start. The capture triggers stay installed and \
             keep staging changes (unset `VITRAL_EXTERNAL_WRITES` and start to remove them). Run \
             the statements below:{}",
            problem_list(&problems)
        ));
    }
    // Not a refusal: the capture works, but this role cannot reinstall or repair these.
    let foreign = foreign_owners(&facts);
    if !foreign.is_empty() {
        eprintln!(
            "vitral: external writes: warning: some capture objects belong to a role this one \
             cannot act as, so a later install with other settings, an upgrade or a watchdog \
             repair will fail:{}",
            problem_list(&foreign)
        );
    }
    // Not a refusal either: these roles write or lock every table, which the capture's own tables
    // are among, but they gain no way to run code as this role.
    let broad = broad_roles(&facts);
    if !broad.is_empty() {
        eprintln!(
            "vitral: external writes: warning: some roles can reach the capture's tables through \
             a predefined role, with no grant to revoke on them:{}",
            problem_list(&broad)
        );
    }
    Ok(())
}

/// The install of [`ensure`] after the privilege check: the idempotent install under the advisory
/// lock, then the tenant-key check. The watchdog repairs with it too (`extwatchdog.rs`). `true`
/// when this call ran the DDL, `false` when the capture was already installed and healthy (another
/// process got there first). `fail_probe` makes the check after the install fail as a dropped
/// connection would (see [`FAIL_NEXT_PROBE`]). `force` runs the DDL even when the recorded
/// fingerprint is the one wanted and the triggers are in place: what a restore without privileges
/// left wrong (`PUBLIC` may execute the functions) is not something the fingerprint knows.
async fn install_checked(
    pool: &PgPool,
    cfg: &Config,
    schema: &str,
    rust_key: fn(&str) -> i32,
    fail_probe: bool,
    force: bool,
) -> Result<bool, String> {
    let (pre, rest) = install_parts(schema, cfg);
    let print = fingerprint(&format!("{pre}{rest}"));
    let job = Job::Install {
        schema: schema.to_string(),
        pre,
        rest,
        print,
        force,
    };
    let ran = match run_locked(pool, &job, rust_key).await {
        Ok(ran) => ran,
        Err(fail) if fail.code.as_deref() == Some("42501") => {
            return Err(explain_denied(pool, schema, fail.msg).await);
        }
        Err(fail) => return Err(fail.msg),
    };
    // An unchanged install skips the check above, but the Rust key may have changed since: check
    // again. A mismatch takes the capture out rather than leave it running on mismatched locks; any
    // other error (a pool timeout, a dropped connection, a missing function) fails the start but
    // leaves the capture as it is: it says nothing about the key.
    let probed = if fail_probe {
        Err(JobError::Db(sqlx::Error::PoolTimedOut))
    } else {
        probe_job(pool, rust_key).await
    };
    match probed {
        Ok(()) => Ok(ran),
        Err(JobError::Key(msg)) => match run_locked(pool, &Job::Remove, rust_key).await {
            Ok(_) => Err(format!("{msg} (the capture objects were removed)")),
            // The capture is still installed, on mismatched locks: say so.
            Err(fail) => Err(format!(
                "{msg} (removing the capture objects failed: {}; the triggers are still installed: \
                 drop the `vitral_ext_*` triggers and functions as their owner)",
                fail.msg
            )),
        },
        Err(JobError::Db(err)) => {
            let msg = format!("{err} in: external writes");
            // A function this role may not call (another role owns it): say whose it is.
            if err.as_database_error().and_then(|e| e.code()).as_deref() == Some("42501") {
                Err(explain_denied(pool, schema, msg).await)
            } else {
                Err(msg)
            }
        }
    }
}

async fn current_schema(pool: &PgPool) -> Result<String, String> {
    sqlx::query_scalar("SELECT current_schema()")
        .fetch_one(pool)
        .await
        .map_err(|err| format!("{err} in: external writes"))
}

/// When set, the next repair has the check that follows its install fail, as a dropped connection
/// would make it, and clears this. Only tests set it, to reach the path where the install
/// committed and the repair still reports an error.
#[doc(hidden)]
pub static FAIL_NEXT_PROBE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Puts a broken capture back: the install of boot (the same advisory lock, `lock_timeout`,
/// retries and tenant-key check) without the privilege check, which refuses exactly when the
/// schema is exposed. `true` when this call ran the DDL; `false` when the capture was already
/// healthy under the lock because another process had just put it back.
///
/// An error does not mean nothing changed: the install may have committed and the check after it
/// failed (no connection from the pool, say). The caller looks at the capture again.
pub async fn repair(pool: &PgPool, cfg: &Config) -> Result<bool, String> {
    use std::sync::atomic::Ordering;
    let schema = current_schema(pool).await?;
    let fail_probe = FAIL_NEXT_PROBE.swap(false, Ordering::SeqCst);
    install_checked(pool, cfg, &schema, crate::mutate::tenant_key, fail_probe, false).await
}

/// The table each trigger of the capture sits on.
fn trigger_table(name: &str) -> &'static str {
    if name == "vitral_ext_flush" {
        "ext_mark"
    } else {
        "documents"
    }
}

/// The capture triggers of `schema` as the catalog has them: name, table and `tgenabled`.
async fn trigger_rows<'e>(
    db: impl sqlx::PgExecutor<'e>,
    schema: &str,
) -> Result<Vec<(String, String, String)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT t.tgname::text, c.relname::text, t.tgenabled::text FROM pg_trigger t \
         JOIN pg_class c ON c.oid = t.tgrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = $1 AND t.tgname = ANY($2) AND NOT t.tgisinternal",
    )
    .bind(schema.to_string())
    .bind(TRIGGERS.map(String::from).to_vec())
    .fetch_all(db)
    .await
}

/// What is wrong with the triggers in `found`, one line each: each of the five must exist on its
/// table and be `ENABLE ALWAYS`. The install and the watchdog both use this, so they agree on
/// what a healthy capture is.
fn trigger_problems(found: &[(String, String, String)]) -> Vec<String> {
    let mut problems = Vec::new();
    for name in TRIGGERS {
        let table = trigger_table(name);
        match found.iter().find(|(n, t, _)| n == name && t == table) {
            None => problems.push(format!("trigger {name} on {table} is missing")),
            Some((_, _, state)) if state != "A" => problems.push(format!(
                "trigger {name} on {table} is {} (it must be ENABLE ALWAYS)",
                if state == "D" {
                    "disabled"
                } else {
                    "not enabled for every session"
                }
            )),
            Some(_) => {}
        }
    }
    problems
}

/// The functions of the SQL hint, which the triggers do not need but a writer's call does, with
/// their argument types.
const HINT_FUNCTIONS: [(&str, &str); 2] = [
    ("vitral_ext_hint", "text, text, text[], boolean"),
    ("vitral_ext_stage_as", "jsonb, text[], boolean, text"),
];

/// One line for each of [`HINT_FUNCTIONS`] that `schema` does not have, with that argument list,
/// or has without `SECURITY DEFINER`.
async fn hint_function_problems<'e>(
    db: impl sqlx::PgExecutor<'e>,
    schema: &str,
) -> Result<Vec<String>, sqlx::Error> {
    let signatures: Vec<String> = HINT_FUNCTIONS
        .iter()
        .map(|(name, args)| format!("{}.{name}({args})", quote_ident(schema)))
        .collect();
    // In the order of `signatures`: the `SECURITY DEFINER` flag, or null for no such function.
    let found: Vec<Option<bool>> = sqlx::query_scalar(
        "SELECT p.prosecdef FROM unnest($1::text[]) WITH ORDINALITY s(sig, n) \
         LEFT JOIN pg_proc p ON p.oid = to_regprocedure(s.sig) ORDER BY s.n",
    )
    .bind(signatures)
    .fetch_all(db)
    .await?;
    Ok(HINT_FUNCTIONS
        .iter()
        .zip(found)
        .filter_map(|((name, args), definer)| match definer {
            None => Some(format!("function {name}({args}) is missing")),
            Some(false) => Some(format!("function {name}({args}) is not SECURITY DEFINER")),
            Some(true) => None,
        })
        .collect())
}

/// The sequences that hold the state of the limit on table-wide flushes.
const WIDE_SEQUENCES: [&str; 2] = ["ext_wide_last", "ext_wide_throttled"];

/// One line for each of [`WIDE_SEQUENCES`] that `schema` does not have. Without them a table-wide
/// flush fails at COMMIT (when the limit is on).
async fn wide_state_problems<'e>(
    db: impl sqlx::PgExecutor<'e>,
    schema: &str,
) -> Result<Vec<String>, sqlx::Error> {
    let names: Vec<String> = WIDE_SEQUENCES
        .iter()
        .map(|name| format!("{}.{name}", quote_ident(schema)))
        .collect();
    let found: Vec<bool> = sqlx::query_scalar(
        "SELECT to_regclass(s.name) IS NOT NULL FROM unnest($1::text[]) WITH ORDINALITY s(name, n) \
         ORDER BY s.n",
    )
    .bind(names)
    .fetch_all(db)
    .await?;
    Ok(WIDE_SEQUENCES
        .iter()
        .zip(found)
        .filter(|(_, present)| !present)
        .map(|(name, _)| format!("sequence {name} is missing"))
        .collect())
}

/// How many table-wide flushes slept for the limit (`VITRAL_EXT_WIDE_LOCK_MIN_MS`) since the
/// install: the sequence the flush bumps.
pub async fn wide_throttled(pool: &PgPool) -> Result<u64, String> {
    let schema = current_schema(pool).await?;
    let sql = format!(
        "SELECT CASE WHEN is_called THEN last_value ELSE 0 END FROM {}.ext_wide_throttled",
        quote_ident(&schema)
    );
    let n: i64 = sqlx::query_scalar(&sql)
        .fetch_one(pool)
        .await
        .map_err(|err| format!("{err} in: external writes"))?;
    Ok(u64::try_from(n).unwrap_or(0))
}

/// A session other than the engine's, or a prepared transaction, that holds the exclusive scope
/// lock, or the shared one while a request for the exclusive one waits (the waiting request keeps
/// every later shared request, so every engine commit, queued behind it).
#[derive(Debug, Clone, PartialEq)]
pub struct WideHolder {
    /// The backend, or `None` for a prepared transaction (it has no backend).
    pub pid: Option<i32>,
    /// The identifier of a prepared transaction (`PREPARE TRANSACTION 'gid'`).
    pub gid: Option<String>,
    /// Empty for a prepared transaction.
    pub application_name: String,
    /// The role of the session, or the owner of the prepared transaction (empty if it was dropped).
    pub role: String,
    /// Seconds since its transaction started (for a prepared one, since it was prepared).
    pub xact_secs: f64,
    /// When that was, in microseconds since the epoch (the database's clock).
    pub started_micros: i64,
    /// It holds the shared lock, not the exclusive one.
    pub shared: bool,
}

impl WideHolder {
    /// What tells two holds apart from one round to the next: the backend (or the prepared
    /// transaction) and the start of its transaction, so a later long transaction of the same
    /// backend is a new hold.
    pub fn key(&self) -> String {
        match (&self.gid, self.pid) {
            (Some(gid), _) => format!("prepared:{gid}@{}", self.started_micros),
            (None, pid) => format!("pid:{}@{}", pid.unwrap_or(0), self.started_micros),
        }
    }

    /// What the holder holds, for a log line.
    pub fn held(&self) -> &'static str {
        if self.shared {
            "the shared scope lock while a request for the exclusive one waits: every engine \
             commit queues behind that request"
        } else {
            "the exclusive scope lock: every engine commit waits for it"
        }
    }

    /// What a log line calls it.
    pub fn describe(&self) -> String {
        match &self.gid {
            Some(gid) => format!("prepared transaction {gid:?} (role {})", self.role),
            None => format!(
                "backend {} (role {}, application_name {:?})",
                self.pid.unwrap_or(0),
                self.role,
                self.application_name
            ),
        }
    }
}

/// The sessions that do not carry the engine's `application_name`, and the prepared transactions,
/// that hold the exclusive scope lock (58234, 0) in a transaction that began more than `over_secs`
/// ago, or hold the shared one while a request for the exclusive one is waiting: Postgres queues
/// every later shared request, so every engine commit, behind that waiting request. (A shared hold
/// nobody is waiting for is how row-level writers work, whatever its age.) A catalog read:
/// `pg_locks` lists every backend, but `pg_stat_activity` hides the other roles' sessions from a
/// role that is neither a superuser nor a member of `pg_read_all_stats`, and such a session has no
/// start time here, so it is not reported (see [`sees_all_sessions`]). The lock of a prepared
/// transaction has no `pid`; it is found through `pg_prepared_xacts`: the lock and the
/// transaction's own transaction id lock share a `virtualtransaction` (its form depends on the minor
/// release and on whether the transaction was recovered at start-up, so it is only compared, never
/// parsed).
pub async fn wide_lock_holders(pool: &PgPool, over_secs: u64) -> Result<Vec<WideHolder>, String> {
    // (pid, gid of a prepared transaction, application_name, role, age in seconds, start of the
    // transaction in microseconds since the epoch, holds the shared lock only)
    type HolderRow = (Option<i32>, Option<String>, String, String, f64, i64, bool);
    let rows: Vec<HolderRow> = sqlx::query_as(
        "WITH held AS ( \
           SELECT l.pid, l.virtualtransaction AS vxid, bool_and(l.mode = 'ShareLock') AS shared \
           FROM pg_locks l \
           WHERE l.locktype = 'advisory' AND l.granted \
             AND l.classid = 58234 AND l.objid = 0 AND l.objsubid = 2 \
             AND l.database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
             AND (l.mode = 'ExclusiveLock' \
                  OR (l.mode = 'ShareLock' AND EXISTS ( \
                        SELECT 1 FROM pg_locks w \
                        WHERE w.locktype = 'advisory' AND NOT w.granted AND w.mode = 'ExclusiveLock' \
                          AND w.classid = 58234 AND w.objid = 0 AND w.objsubid = 2 \
                          AND w.database = l.database))) \
           GROUP BY l.pid, l.virtualtransaction) \
         SELECT a.pid, NULL::text, a.application_name::text, COALESCE(a.usename::text, ''), \
                EXTRACT(EPOCH FROM clock_timestamp() - a.xact_start)::float8 AS age, \
                (EXTRACT(EPOCH FROM a.xact_start) * 1000000)::bigint, h.shared \
         FROM held h JOIN pg_stat_activity a ON a.pid = h.pid \
         WHERE a.xact_start IS NOT NULL AND a.application_name NOT LIKE $1 \
           AND clock_timestamp() - a.xact_start > make_interval(secs => $2) \
         UNION ALL \
         SELECT NULL::int, p.gid::text, '', COALESCE(p.owner::text, ''), \
                EXTRACT(EPOCH FROM clock_timestamp() - p.prepared)::float8, \
                (EXTRACT(EPOCH FROM p.prepared) * 1000000)::bigint, h.shared \
         FROM held h \
           JOIN pg_locks t ON t.locktype = 'transactionid' AND t.granted AND t.pid IS NULL \
                          AND t.virtualtransaction = h.vxid \
           JOIN pg_prepared_xacts p ON p.transaction = t.transactionid \
         WHERE h.pid IS NULL AND clock_timestamp() - p.prepared > make_interval(secs => $2) \
         ORDER BY age DESC",
    )
    .bind(format!("{ENGINE_APP}%"))
    .bind(over_secs as f64)
    .fetch_all(pool)
    .await
    .map_err(|err| format!("{err} in: external writes"))?;
    Ok(rows
        .into_iter()
        .map(
            |(pid, gid, application_name, role, xact_secs, started_micros, shared)| WideHolder {
                pid,
                gid,
                application_name,
                role,
                xact_secs,
                started_micros,
                shared,
            },
        )
        .collect())
}

/// Whether this role sees the other roles' sessions in `pg_stat_activity`: a superuser, or a member
/// of `pg_read_all_stats`. Without it [`wide_lock_holders`] finds no session of another role, and
/// reports nothing whatever they hold.
pub async fn sees_all_sessions<'e>(db: impl sqlx::PgExecutor<'e>) -> Result<bool, String> {
    sqlx::query_scalar(
        "SELECT COALESCE((SELECT rolsuper FROM pg_roles WHERE rolname = current_user), false) \
                OR pg_has_role(current_user, 'pg_read_all_stats', 'MEMBER')",
    )
    .fetch_one(db)
    .await
    .map_err(|err| format!("{err} in: external writes"))
}

/// How many of the functions of the SQL hint `schema` has (by name, whatever the arguments).
async fn installed_hint_functions(pool: &PgPool, schema: &str) -> Result<i64, String> {
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
         WHERE n.nspname = $1 AND p.proname = ANY($2)",
    )
    .bind(schema)
    .bind(HINT_FUNCTIONS.map(|(name, _)| name.to_string()).to_vec())
    .fetch_one(pool)
    .await
    .map_err(|err| format!("{err} in: external writes"))
}

/// The fingerprint recorded in `schema_state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Recorded {
    /// It is the one this configuration produces.
    pub ours: bool,
    /// When it was written, in microseconds since the epoch (the database's clock).
    pub applied_micros: i64,
}

/// The installed capture as the watchdog finds it.
#[derive(Debug)]
pub struct Capture {
    /// What needs a reinstall, one line each: a trigger that is missing or not `ENABLE ALWAYS`, or
    /// no recorded fingerprint. Empty: the capture is working.
    pub problems: Vec<String>,
    /// The functions of the SQL hint and the sequences of the wide-flush limit that are gone, one
    /// line each. They need a reinstall too, but no write was missed because of them: a writer's
    /// call or table-wide COMMIT fails loudly, and the capture itself went on.
    pub missing_functions: Vec<String>,
    /// The recorded fingerprint, if there is one. A fingerprint that is not this configuration's
    /// is not a problem by itself (see `extwatchdog.rs`): another process may have installed its
    /// own.
    pub recorded: Option<Recorded>,
}

/// Reads the catalogs and one `schema_state` row.
pub async fn capture_state(pool: &PgPool, cfg: &Config) -> Result<Capture, String> {
    let schema = current_schema(pool).await?;
    let found = trigger_rows(pool, &schema)
        .await
        .map_err(|err| format!("{err} in: external writes"))?;
    let mut problems = trigger_problems(&found);
    let mut missing_functions = hint_function_problems(pool, &schema)
        .await
        .map_err(|err| format!("{err} in: external writes"))?;
    missing_functions.extend(
        wide_state_problems(pool, &schema)
            .await
            .map_err(|err| format!("{err} in: external writes"))?,
    );
    let row: Option<(String, i64)> = sqlx::query_as(
        "SELECT hash, (extract(epoch FROM applied_at) * 1000000)::bigint \
         FROM schema_state WHERE name = $1",
    )
    .bind(STATE_NAME.to_string())
    .fetch_optional(pool)
    .await
    .map_err(|err| format!("{err} in: external writes"))?;
    let want = fingerprint(&install_sql(&schema, cfg));
    let recorded = row.map(|(hash, applied_micros)| Recorded { ours: hash == want, applied_micros });
    if recorded.is_none() {
        problems.push("no install fingerprint is recorded".to_string());
    }
    Ok(Capture { problems, missing_functions, recorded })
}

/// [`create_holders`] for the schema of `pool`.
pub async fn schema_create_holders(pool: &PgPool) -> Result<Vec<String>, String> {
    let schema = current_schema(pool).await?;
    create_holders(pool, &schema).await
}

/// Roles, other than this one and the schema's owner, that may create objects in `schema`
/// (`PUBLIC` included; grantee 0 is PUBLIC, which is not a role).
async fn create_holders(pool: &PgPool, schema: &str) -> Result<Vec<String>, String> {
    sqlx::query_scalar(
        "SELECT COALESCE(array_agg(DISTINCT CASE WHEN a.grantee = 0 THEN 'PUBLIC' \
                ELSE pg_get_userbyid(a.grantee)::text END), ARRAY[]::text[]) \
         FROM pg_namespace n \
         CROSS JOIN LATERAL aclexplode(COALESCE(n.nspacl, acldefault('n', n.nspowner))) a \
         WHERE n.nspname = $1 AND a.privilege_type = 'CREATE' AND a.grantee <> n.nspowner \
           AND (a.grantee = 0 OR pg_get_userbyid(a.grantee) <> current_user)",
    )
    .bind(schema.to_string())
    .fetch_one(pool)
    .await
    .map_err(|err| format!("{err} in: external writes"))
}

/// The `vitral_*` functions the install creates, by name (the ones `REVOKE_SQL` closes to PUBLIC).
const FUNCTIONS: [&str; 13] = [
    "vitral_tenant_key",
    "vitral_ext_slim",
    "vitral_ext_untrusted",
    "vitral_ext_coarse",
    "vitral_ext_allowed",
    "vitral_ext_stage",
    "vitral_ext_stage_as",
    "vitral_ext_hint",
    "vitral_ext_flush",
    "vitral_ext_capture_ins",
    "vitral_ext_capture_upd",
    "vitral_ext_capture_del",
    "vitral_ext_capture_trunc",
];

/// The ones of those that are `SECURITY DEFINER` with a pinned `search_path`.
const DEFINER_FUNCTIONS: [&str; 8] = [
    "vitral_ext_stage",
    "vitral_ext_stage_as",
    "vitral_ext_hint",
    "vitral_ext_flush",
    "vitral_ext_capture_ins",
    "vitral_ext_capture_upd",
    "vitral_ext_capture_del",
    "vitral_ext_capture_trunc",
];

/// The one function the operator grants `EXECUTE` on, to the roles that may announce a change.
const HINT_FUNCTION: &str = "vitral_ext_hint";

/// The tables the install creates. Nobody but their owner may write them.
const STATE_TABLES: [&str; 4] = [
    "ext_pending",
    "ext_mark",
    "ext_reconcile_state",
    "ext_reconcile_skipped",
];

/// The tables the check looks at besides those: `documents` (the capture triggers sit on it),
/// `commits` (the flush writes it as the owner) and `schema_state` (the install writes its
/// fingerprint there as the owner: whoever deletes the row makes every watchdog reinstall and
/// announce a change, and a trigger on it runs as the engine).
const OTHER_CHECKED_TABLES: [&str; 3] = ["documents", "commits", "schema_state"];

/// What a role other than the owner must not hold on those tables: it could write them, or add a
/// trigger that runs as whoever writes next (the owner, inside the capture functions). `MAINTAIN`
/// (PostgreSQL 17) allows `LOCK TABLE`. `REFERENCES` allows a foreign key to the table, and a row
/// that key points at cannot be deleted: the flush deletes what it delivered. `SELECT` is left
/// alone: reading a staging table changes nothing.
const WRITE_PRIVILEGES: [&str; 7] = [
    "INSERT", "UPDATE", "DELETE", "TRUNCATE", "TRIGGER", "MAINTAIN", "REFERENCES",
];

/// What the facts carry besides [`WRITE_PRIVILEGES`]: `USAGE`, which only the sequences of the
/// limit on table-wide flushes close.
const USAGE_PRIVILEGE: &str = "USAGE";

/// The privileges that matter on a table (or sequence) of the check. `documents` is written by the
/// operator's writers, so only `TRIGGER` on it is closed. On a sequence only `UPDATE` is: `setval`
/// can move it to its maximum, and every write that takes a number from it then fails. The two
/// sequences of the limit on table-wide flushes close `USAGE` too: `nextval` on one inflates the
/// count of commits that waited and moves the time of the last by a millisecond.
fn closed_privileges(table: &TableFact) -> &'static [&'static str] {
    if is_wide_state(table) {
        &["UPDATE", USAGE_PRIVILEGE]
    } else if table.sequence {
        &["UPDATE"]
    } else if table.name == "documents" {
        &["TRIGGER"]
    } else {
        &WRITE_PRIVILEGES
    }
}

/// A sequence that holds the state of the limit on table-wide flushes (see [`WIDE_SEQUENCES`]).
fn is_wide_state(table: &TableFact) -> bool {
    table.sequence && WIDE_SEQUENCES.contains(&table.name.as_str())
}

/// Whose owner the check looks at: a table, and the sequences of the limit on table-wide flushes.
/// The sequence of a column follows its table.
fn owner_matters(table: &TableFact) -> bool {
    !table.sequence || is_wide_state(table)
}

/// A grantee as the catalog has it: a role's name, `None` for `PUBLIC` (so that a role really named
/// `"PUBLIC"` is not mistaken for it).
type Grantee = Option<String>;

fn who(grantee: Option<&str>) -> String {
    grantee.map_or("PUBLIC".to_string(), quote_ident)
}

/// One `vitral_*` function as the catalog has it.
#[derive(Debug, serde::Deserialize)]
struct FunctionFact {
    name: String,
    /// `"schema".name(args)`, as an `ALTER FUNCTION` takes it.
    ident: String,
    owner: String,
    definer: bool,
    /// The `search_path=...` entry of `proconfig`, if there is one.
    path: Option<String>,
    /// Who other than the owner may `EXECUTE` it (`PUBLIC` included).
    execute: Vec<Grantee>,
}

/// One table of the capture (or `documents`, or `commits`), or a sequence one of them owns or one of
/// the limit on table-wide flushes, as the catalog has it.
#[derive(Debug, serde::Deserialize)]
struct TableFact {
    name: String,
    ident: String,
    owner: String,
    /// A sequence (the one of a `bigserial` column), not a table.
    sequence: bool,
    /// (grantee, privilege) held on the whole relation by anybody but the owner.
    grants: Vec<(Grantee, String)>,
    /// (grantee, privilege, column) of the `INSERT`, `UPDATE` and `REFERENCES` privileges held on
    /// single columns by anybody but the owner.
    columns: Vec<(Grantee, String, String)>,
}

/// A trigger on `documents`, `commits` or a staging table (or on a partition of one) that is not
/// one of the capture's own.
#[derive(Debug, serde::Deserialize)]
struct TriggerFact {
    name: String,
    /// The table it sits on, as an `ALTER TABLE` takes it.
    table: String,
    /// The function it runs, as an `ALTER FUNCTION` takes it.
    function: String,
    /// Who owns that function: the one who can replace its body.
    owner: String,
}

/// A member of a predefined role that reaches every table without a grant.
#[derive(Debug, serde::Deserialize)]
struct BroadMember {
    /// `pg_write_all_data` or `pg_maintain`.
    group: String,
    member: String,
}

/// What the catalogs say about who owns the capture objects and who may use them.
#[derive(Debug, serde::Deserialize)]
struct OwnerFacts {
    /// `current_user`.
    me: String,
    /// Whether this role is a superuser: it can replace any object.
    superuser: bool,
    /// The superusers. A superuser can do anything, so a grant to one is no grant, and for an
    /// engine that is a superuser itself one may own an object.
    superusers: Vec<String>,
    /// The roles trusted with the capture objects, besides this one: the schema's owner and its
    /// members (see [`create_holders`]). They may own an object and hold privileges on it.
    trusted: Vec<String>,
    /// The roles this role is a member of, transitively, through memberships it can use (on
    /// PostgreSQL 16+, with `INHERIT` or `SET`; an ADMIN-only one does not count). This role can act
    /// as them.
    up: Vec<String>,
    /// Those of them that cannot log in and whose members are all trusted: they may own an object,
    /// but hold no privilege on it (any other member would hold it too).
    vouched: Vec<String>,
    /// The members of `pg_write_all_data` (PostgreSQL 14+) and `pg_maintain` (17+) that are not
    /// superusers and may connect to this database: they can write or lock every table without a
    /// grant. Membership is cluster-wide, so a role that cannot connect here is left out.
    broad: Vec<BroadMember>,
    /// The `search_path` entry the `SECURITY DEFINER` functions must carry, as Postgres stores it.
    path: String,
    functions: Vec<FunctionFact>,
    tables: Vec<TableFact>,
    triggers: Vec<TriggerFact>,
}

/// Who owns the capture objects, and who may use them, as one catalog statement sees it (so a
/// reinstall by another process cannot show half of the old state and half of the new one). Only
/// the catalogs are read: nothing is locked on `documents`.
///
/// Trusted, as in [`create_holders`]: this role and the schema's owner, and the members of the
/// schema's owner (on PostgreSQL 15+ the owner of `public` is `pg_database_owner`, whose member is
/// the database owner). Memberships are read from `pg_auth_members`, not with `pg_has_role`, which
/// answers yes for a superuser about every role.
///
/// The roles this role is a member of (`up`) are not trusted with a privilege: every other member
/// of such a role would hold it too. They may own an object only when each of their members is
/// trusted and the role itself cannot log in (`vouched`): anybody who logs in as it can replace
/// what it owns.
///
/// On PostgreSQL 16+ a membership counts for `up` only if it lets this role use the other one
/// (`@USABLE@`): an ADMIN-only row, which a `CREATEROLE` role gets for every role it creates, grants
/// no use of it. The other recursions keep every row: a role that can administer another can make
/// itself a full member.
const OWNER_FACTS_SQL: &str = r#"
WITH RECURSIVE
sch AS (SELECT nspowner FROM pg_namespace WHERE nspname = $1),
me(oid) AS (SELECT oid FROM pg_roles WHERE rolname = current_user),
up(oid) AS (
  SELECT oid FROM me
  UNION
  SELECT m.roleid FROM pg_auth_members m JOIN up ON m.member = up.oid @USABLE@),
base(oid) AS (
  SELECT nspowner FROM sch
  UNION
  SELECT d.datdba FROM pg_database d, sch, pg_roles o
   WHERE d.datname = current_database() AND o.oid = sch.nspowner
     AND o.rolname = 'pg_database_owner'),
down(oid) AS (
  SELECT oid FROM base
  UNION
  SELECT m.member FROM pg_auth_members m JOIN down ON m.roleid = down.oid),
members(grp, mem) AS (
  SELECT m.roleid, m.member FROM pg_auth_members m WHERE m.roleid IN (SELECT oid FROM up)
  UNION
  SELECT g.grp, m.member FROM members g JOIN pg_auth_members m ON m.roleid = g.mem),
vouched AS (
  SELECT u.oid FROM up u
   WHERE u.oid NOT IN (SELECT oid FROM me)
     AND NOT EXISTS (SELECT 1 FROM pg_roles r WHERE r.oid = u.oid AND r.rolcanlogin)
     AND NOT EXISTS (SELECT 1 FROM members g
                      WHERE g.grp = u.oid
                        AND g.mem NOT IN (SELECT oid FROM down)
                        AND g.mem NOT IN (SELECT oid FROM me))),
broad AS (SELECT oid, rolname FROM pg_roles WHERE rolname IN ('pg_write_all_data', 'pg_maintain')),
rels(oid, root) AS (
  SELECT c.oid, c.relname::text FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
   WHERE n.nspname = $1 AND c.relkind IN ('r', 'p') AND c.relname = ANY($4)
  UNION
  SELECT i.inhrelid, r.root FROM pg_inherits i JOIN rels r ON r.oid = i.inhparent),
objs(oid, name, seq) AS (
  SELECT oid, root, false FROM rels
  UNION ALL
  SELECT c.oid, c.relname::text, true FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
   WHERE n.nspname = $1 AND c.relkind = 'S' AND (c.relname = ANY($5) OR EXISTS (
           SELECT 1 FROM pg_depend d JOIN pg_class t ON t.oid = d.refobjid
            WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid
              AND d.refclassid = 'pg_class'::regclass AND d.deptype IN ('a', 'i')
              AND t.relnamespace = c.relnamespace AND t.relname = ANY($4))))
SELECT jsonb_build_object(
  'me', current_user::text,
  'superuser', (SELECT rolsuper FROM pg_roles WHERE rolname = current_user),
  'superusers', (SELECT COALESCE(jsonb_agg(rolname::text), '[]'::jsonb) FROM pg_roles WHERE rolsuper),
  'trusted', (SELECT COALESCE(jsonb_agg(DISTINCT r.rolname::text), '[]'::jsonb)
                FROM down t JOIN pg_roles r ON r.oid = t.oid),
  'up', (SELECT COALESCE(jsonb_agg(DISTINCT r.rolname::text), '[]'::jsonb)
           FROM up t JOIN pg_roles r ON r.oid = t.oid),
  'vouched', (SELECT COALESCE(jsonb_agg(DISTINCT r.rolname::text), '[]'::jsonb)
                FROM vouched t JOIN pg_roles r ON r.oid = t.oid),
  'broad', (SELECT COALESCE(jsonb_agg(jsonb_build_object('group', b.rolname::text, 'member', r.rolname::text)
                                      ORDER BY b.rolname, r.rolname), '[]'::jsonb)
              FROM pg_auth_members m JOIN broad b ON m.roleid = b.oid
              JOIN pg_roles r ON r.oid = m.member
             WHERE NOT r.rolsuper AND has_database_privilege(r.oid, current_database(), 'CONNECT')),
  'path', 'search_path=pg_catalog, ' || quote_ident($1) || ', pg_temp',
  'functions', (
    SELECT COALESCE(jsonb_agg(jsonb_build_object(
        'name', p.proname::text,
        'ident', '"' || replace(n.nspname, '"', '""') || '".' || quote_ident(p.proname) || '('
                 || oidvectortypes(p.proargtypes) || ')',
        'owner', pg_get_userbyid(p.proowner)::text,
        'definer', p.prosecdef,
        'path', (SELECT c FROM unnest(p.proconfig) c WHERE starts_with(c, 'search_path=') LIMIT 1),
        'execute', (SELECT COALESCE(jsonb_agg(DISTINCT CASE WHEN a.grantee = 0 THEN NULL
                                    ELSE pg_get_userbyid(a.grantee)::text END), '[]'::jsonb)
                      FROM aclexplode(COALESCE(p.proacl, acldefault('f', p.proowner))) a
                     WHERE a.privilege_type = 'EXECUTE' AND a.grantee <> p.proowner)
      ) ORDER BY p.proname, p.oid), '[]'::jsonb)
      FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
     WHERE n.nspname = $1 AND p.proname = ANY($2)),
  'tables', (
    SELECT COALESCE(jsonb_agg(jsonb_build_object(
        'name', o.name,
        'ident', '"' || replace(n.nspname, '"', '""') || '".' || quote_ident(c.relname),
        'owner', pg_get_userbyid(c.relowner)::text,
        'sequence', o.seq,
        'grants', (SELECT COALESCE(jsonb_agg(jsonb_build_array(
                           CASE WHEN a.grantee = 0 THEN NULL
                                ELSE pg_get_userbyid(a.grantee)::text END, a.privilege_type)),
                           '[]'::jsonb)
                     FROM aclexplode(COALESCE(c.relacl,
                            acldefault((CASE WHEN c.relkind = 'S' THEN 's' ELSE 'r' END)::"char",
                                       c.relowner))) a
                    WHERE a.grantee <> c.relowner AND a.privilege_type = ANY($3)),
        'columns', (SELECT COALESCE(jsonb_agg(jsonb_build_array(
                           CASE WHEN a.grantee = 0 THEN NULL
                                ELSE pg_get_userbyid(a.grantee)::text END, a.privilege_type,
                           att.attname::text) ORDER BY att.attnum, a.privilege_type), '[]'::jsonb)
                      FROM pg_attribute att CROSS JOIN LATERAL aclexplode(att.attacl) a
                     WHERE att.attrelid = c.oid AND att.attnum > 0 AND NOT att.attisdropped
                       AND att.attacl IS NOT NULL AND a.grantee <> c.relowner
                       AND a.privilege_type IN ('INSERT', 'UPDATE', 'REFERENCES'))
      ) ORDER BY c.relname), '[]'::jsonb)
      FROM objs o JOIN pg_class c ON c.oid = o.oid JOIN pg_namespace n ON n.oid = c.relnamespace),
  'triggers', (
    SELECT COALESCE(jsonb_agg(jsonb_build_object(
        'name', t.tgname::text,
        'table', '"' || replace(tn.nspname, '"', '""') || '".' || quote_ident(c.relname),
        'function', '"' || replace(pn.nspname, '"', '""') || '".' || quote_ident(p.proname) || '('
                    || oidvectortypes(p.proargtypes) || ')',
        'owner', pg_get_userbyid(p.proowner)::text
      ) ORDER BY c.relname, t.tgname), '[]'::jsonb)
      FROM pg_trigger t JOIN rels r ON r.oid = t.tgrelid
      JOIN pg_class c ON c.oid = t.tgrelid JOIN pg_namespace tn ON tn.oid = c.relnamespace
      JOIN pg_proc p ON p.oid = t.tgfoid JOIN pg_namespace pn ON pn.oid = p.pronamespace
     WHERE NOT t.tgisinternal AND t.tgenabled <> 'D'
       AND NOT (pn.nspname = $1 AND p.proname = ANY($2)))
)::text
"#;

/// Spaces do not matter in a `search_path` entry (`a, b` and `a,b` are the same setting).
fn squash(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

/// What is wrong with the ownership and privileges of the capture objects in `facts`, one line
/// each, with the statement that fixes it. Empty: they are as the install leaves them.
///
/// - Every capture function, the staging tables, `documents` (the triggers on it belong to its
///   owner), `commits` (the flush writes it as the owner), `schema_state` (the install writes its
///   fingerprint as the owner) and the sequences of the limit on table-wide flushes
///   (`WIDE_SEQUENCES`) belong to a trusted role, or to a role this one is a member of that cannot
///   log in and whose members are all trusted. A missing object is not this check's business: the
///   triggers and the fingerprint tell if the install is incomplete.
/// - Nobody but the owner and the trusted roles may `EXECUTE` a capture function, except the roles
///   the operator granted `vitral_ext_hint` to; nobody but them may write a staging table,
///   `commits` or `schema_state` (on the whole table or on a column), hold `TRIGGER` on those or on
///   `documents`, `UPDATE` a sequence of those tables, or `UPDATE` or use (`USAGE`) one of the
///   limit. A role this one is a member of is not trusted with a privilege: its other members would
///   hold it too.
/// - A superuser can do anything: a grant to one is not looked at, and an engine that is a
///   superuser itself accepts any superuser as an owner.
/// - A trigger on `documents`, `commits` or a staging table (or a partition of one) that is not the
///   capture's runs a function whose owner is trusted, or a superuser: whoever owns it can replace
///   its body, and it runs as whoever writes next, the capture's owner among them.
/// - The functions that run as their owner are still `SECURITY DEFINER` with the pinned
///   `search_path` (`Check::Full`).
fn judge(schema: &str, facts: &OwnerFacts, check: Check) -> Vec<String> {
    let is_super = |role: &str| facts.superusers.iter().any(|s| s == role);
    let trusted = |role: &str| role == facts.me || facts.trusted.iter().any(|t| t == role);
    let may_own = |role: &str| {
        trusted(role)
            || facts.vouched.iter().any(|t| t == role)
            || (facts.superuser && is_super(role))
    };
    let holds = |grantee: &Grantee| {
        !grantee.as_deref().is_some_and(|g| trusted(g) || is_super(g))
    };
    let me = quote_ident(&facts.me);
    let mut out = Vec::new();
    for t in &facts.tables {
        if owner_matters(t) && !may_own(&t.owner) {
            let why = match t.name.as_str() {
                "documents" => "the capture triggers on it belong to its owner",
                "commits" => "the capture writes it as its owner",
                "schema_state" => "the install writes its fingerprint as its owner",
                _ if t.sequence => "its owner can set it, and so the limit on table-wide commits",
                _ => "only its owner can change it",
            };
            let kind = if t.sequence { "sequence" } else { "table" };
            out.push(format!(
                "{kind} {} is owned by {}, not by this role ({me}); {why}. Run as {} or a superuser: \
                 ALTER {} {} OWNER TO {me}",
                t.ident,
                quote_ident(&t.owner),
                quote_ident(&t.owner),
                kind.to_uppercase(),
                t.ident
            ));
        }
        if check == Check::Owners {
            continue;
        }
        let closed = closed_privileges(t);
        let (kind, why) = match t.name.as_str() {
            _ if is_wide_state(t) => (
                "sequence",
                "a role that can setval or nextval it can defeat, break or distort the limit on \
                 table-wide commits",
            ),
            _ if t.sequence => (
                "sequence",
                "setval on it can stop every write that takes a number from it",
            ),
            "documents" => (
                "table",
                "a trigger it adds runs as whoever writes next, the capture's owner included",
            ),
            "commits" => ("table", "which only the engine and the capture may write"),
            "schema_state" => (
                "table",
                "which holds the install fingerprint: deleting it makes every process reinstall \
                 and announce a change, and a trigger on it runs as the engine",
            ),
            _ => ("table", "which only the capture may write"),
        };
        let mut grantees: Vec<Option<&str>> = t
            .grants
            .iter()
            .filter(|(g, p)| holds(g) && closed.contains(&p.as_str()))
            .map(|(g, _)| g.as_deref())
            .collect();
        grantees.sort_unstable();
        grantees.dedup();
        for grantee in grantees {
            let list = closed
                .iter()
                .copied()
                .filter(|p| t.grants.iter().any(|(g, q)| g.as_deref() == grantee && q == p))
                .collect::<Vec<_>>()
                .join(", ");
            let who = who(grantee);
            out.push(format!(
                "{who} has {list} on {kind} {}, {why}. Run: REVOKE {list} ON {} {} FROM {who}",
                t.ident,
                kind.to_uppercase(),
                t.ident
            ));
        }
        // A privilege on single columns is a write all the same, and a `REVOKE` on the table
        // leaves it.
        let mut keys: Vec<(Option<&str>, &str)> = t
            .columns
            .iter()
            .filter(|(g, p, _)| holds(g) && closed.contains(&p.as_str()))
            .map(|(g, p, _)| (g.as_deref(), p.as_str()))
            .collect();
        keys.sort_unstable();
        keys.dedup();
        for (grantee, privilege) in keys {
            let columns = t
                .columns
                .iter()
                .filter(|(g, p, _)| g.as_deref() == grantee && p == privilege)
                .map(|(_, _, c)| quote_ident(c))
                .collect::<Vec<_>>()
                .join(", ");
            let who = who(grantee);
            out.push(format!(
                "{who} has {privilege} ({columns}) on table {}, {why}. Run: \
                 REVOKE {privilege} ({columns}) ON TABLE {} FROM {who}",
                t.ident, t.ident
            ));
        }
    }
    let want_path = squash(&facts.path);
    for f in &facts.functions {
        if !may_own(&f.owner) {
            out.push(format!(
                "function {} is owned by {}, not by this role ({me}); it runs as its owner and \
                 only its owner can replace it. Run as {} or a superuser: \
                 ALTER FUNCTION {} OWNER TO {me}",
                f.ident,
                quote_ident(&f.owner),
                quote_ident(&f.owner),
                f.ident
            ));
        }
        if check == Check::Owners {
            continue;
        }
        let mut callers: Vec<Option<&str>> = f
            .execute
            .iter()
            // The operator grants the hint function to the roles that may announce; PUBLIC never.
            // The install closes PUBLIC itself, so it is not one of the problems it cannot fix.
            .filter(|g| {
                holds(g)
                    && !(f.name == HINT_FUNCTION && g.is_some())
                    && !(check == Check::BeforeInstall && g.is_none())
            })
            .map(|g| g.as_deref())
            .collect();
        callers.sort_unstable();
        callers.dedup();
        for grantee in callers {
            let who = who(grantee);
            out.push(format!(
                "{who} can EXECUTE function {}, which runs as its owner. Run: \
                 REVOKE EXECUTE ON FUNCTION {} FROM {who}",
                f.ident, f.ident
            ));
        }
        // The install puts the settings of a function it replaces back.
        if check == Check::Full && DEFINER_FUNCTIONS.contains(&f.name.as_str()) {
            let path_ok = f.path.as_deref().is_some_and(|p| squash(p) == want_path);
            if !f.definer || !path_ok {
                let now = format!(
                    "{}, {}",
                    if f.definer { "SECURITY DEFINER" } else { "SECURITY INVOKER" },
                    f.path.as_deref().map_or("no search_path set".to_string(), |p| p.replace('=', " = "))
                );
                out.push(format!(
                    "function {} must be SECURITY DEFINER with its search_path pinned, but it is {now}. \
                     Run: ALTER FUNCTION {} SECURITY DEFINER SET search_path = pg_catalog, {}, pg_temp",
                    f.ident,
                    f.ident,
                    quote_ident(schema)
                ));
            }
        }
    }
    if check == Check::Owners {
        return out;
    }
    for tr in &facts.triggers {
        if may_own(&tr.owner) || is_super(&tr.owner) {
            continue;
        }
        out.push(format!(
            "trigger {} on table {} runs function {}, owned by {}, which can replace its body; \
             it runs as whoever writes the table next, the capture's owner included. Drop the \
             trigger (DROP TRIGGER {} ON {}), or run as {} or a superuser: \
             ALTER FUNCTION {} OWNER TO {me}",
            quote_ident(&tr.name),
            tr.table,
            tr.function,
            quote_ident(&tr.owner),
            quote_ident(&tr.name),
            tr.table,
            quote_ident(&tr.owner),
            tr.function
        ));
    }
    out
}

/// What [`judge`] looks at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Check {
    /// What the install cannot change: who owns an object, who holds a privilege on one that
    /// already exists (`PUBLIC` aside) and what runs on the writers' tables. Run before the install,
    /// so a refusal leaves it alone; it does not look at what the install puts right.
    BeforeInstall,
    /// Everything, after the install, and for the watchdog.
    Full,
    /// Only who owns the functions and tables: what a `must be owner` error from an install is
    /// about.
    Owners,
}

/// Members of `pg_write_all_data` and `pg_maintain` other than this role and the trusted roles
/// (superusers and roles that cannot connect to this database are not listed, see
/// [`OwnerFacts::broad`]), one line each with the statement that removes it. Not a refusal: they
/// write or lock every table without a grant, which is an integrity problem for the capture's
/// tables, but no way to run code as this role, and the membership is cluster-wide: it may belong
/// to another application on the same cluster.
fn broad_roles(facts: &OwnerFacts) -> Vec<String> {
    let trusted = |role: &str| role == facts.me || facts.trusted.iter().any(|t| t == role);
    facts
        .broad
        .iter()
        .filter(|m| !trusted(&m.member))
        .map(|m| {
            let member = quote_ident(&m.member);
            let what = if m.group == "pg_maintain" {
                "lock and maintain every table, the capture's included"
            } else {
                "write every table, the capture's included"
            };
            format!(
                "{member} is a member of {}, which lets it {what}. Run: REVOKE {} FROM {member}",
                m.group, m.group
            )
        })
        .collect()
}

/// The objects whose owner [`judge`] accepts but is not this role or a role it is a member of: the
/// schema's owner, the database owner, a member of one. This role cannot replace them, so an
/// install with other settings, an upgrade or a watchdog repair fails with 42501 when it has to.
/// A superuser can replace anything, so it has none.
fn foreign_owners(facts: &OwnerFacts) -> Vec<String> {
    if facts.superuser {
        return Vec::new();
    }
    let mine = |role: &str| role == facts.me || facts.up.iter().any(|r| r == role);
    // The ones `judge` reports already are left out.
    let accepted = |role: &str| {
        role == facts.me
            || facts.trusted.iter().any(|r| r == role)
            || facts.vouched.iter().any(|r| r == role)
    };
    let me = quote_ident(&facts.me);
    let line = |kind: &str, ident: &str, owner: &str| {
        format!(
            "{kind} {ident} is owned by {}, a role this one ({me}) is not a member of, so this role \
             cannot replace it: an install with other settings, an upgrade or a repair fails with \
             `must be owner` until it can. Run as {} or a superuser: ALTER {} {ident} OWNER TO {me}",
            quote_ident(owner),
            quote_ident(owner),
            kind.to_uppercase()
        )
    };
    let functions = facts
        .functions
        .iter()
        .filter(|f| !mine(&f.owner) && accepted(&f.owner))
        .map(|f| line("function", &f.ident, &f.owner));
    let tables = facts
        .tables
        .iter()
        .filter(|t| owner_matters(t) && !mine(&t.owner) && accepted(&t.owner))
        .map(|t| line(if t.sequence { "sequence" } else { "table" }, &t.ident, &t.owner));
    functions.chain(tables).collect()
}

/// Whether an install run in full would put right everything [`judge`] found in `facts` (after an
/// install that ran no DDL, because the fingerprint matched): what is left is only what the install
/// puts back itself (`PUBLIC` may execute a function, a function lost `SECURITY DEFINER` or its
/// `search_path`), and this role can act as the owner of every function it would replace. That is a
/// restore without privileges (`pg_restore --no-privileges`, as `vitral backup restore` runs it).
/// An owner this role cannot act as would make the install fail with `must be owner`, so then the
/// start is refused with the list instead.
fn install_puts_right(schema: &str, facts: &OwnerFacts) -> bool {
    let mine = |role: &str| {
        facts.superuser || role == facts.me || facts.up.iter().any(|r| r == role)
    };
    judge(schema, facts, Check::BeforeInstall).is_empty()
        && facts.functions.iter().all(|f| mine(&f.owner))
}

/// What the catalogs say about the capture objects of `schema` (see [`OWNER_FACTS_SQL`]).
async fn owner_facts(pool: &PgPool, schema: &str) -> Result<OwnerFacts, String> {
    // `set_option` and `inherit_option` of `pg_auth_members` exist from PostgreSQL 16.
    let version: i32 = sqlx::query_scalar("SELECT current_setting('server_version_num')::int")
        .fetch_one(pool)
        .await
        .map_err(|err| format!("{err} in: external writes"))?;
    let usable = if version >= 160_000 {
        "AND (m.set_option OR m.inherit_option)"
    } else {
        ""
    };
    let json: String = sqlx::query_scalar(&OWNER_FACTS_SQL.replace("@USABLE@", usable))
        .bind(schema.to_string())
        .bind(FUNCTIONS.map(String::from).to_vec())
        .bind(
            WRITE_PRIVILEGES
                .iter()
                .copied()
                .chain([USAGE_PRIVILEGE])
                .map(String::from)
                .collect::<Vec<_>>(),
        )
        .bind(
            STATE_TABLES
                .iter()
                .chain(OTHER_CHECKED_TABLES.iter())
                .map(|t| t.to_string())
                .collect::<Vec<_>>(),
        )
        .bind(WIDE_SEQUENCES.map(String::from).to_vec())
        .fetch_one(pool)
        .await
        .map_err(|err| format!("{err} in: external writes"))?;
    serde_json::from_str(&json)
        .map_err(|err| format!("{err} in: external writes (ownership check)"))
}

/// What the watchdog reads about who owns the capture objects and who may use them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Ownership {
    /// What is wrong with the owners and privileges, one line each with the statement that fixes
    /// it (see `judge`): what start-up refuses for.
    pub problems: Vec<String>,
    /// The roles that reach every table through a predefined role (see `broad_roles`): what
    /// start-up only warns about. Kept apart, so that a deployment that accepts them still sees
    /// `problems` come back to empty.
    pub warnings: Vec<String>,
}

/// Who owns the capture objects in `schema` and who may use them. Catalog reads only.
async fn capture_ownership(pool: &PgPool, schema: &str) -> Result<Ownership, String> {
    let facts = owner_facts(pool, schema).await?;
    Ok(Ownership {
        problems: judge(schema, &facts, Check::Full),
        warnings: broad_roles(&facts),
    })
}

/// [`capture_ownership`] for the schema of `pool`: the check the watchdog repeats.
pub async fn ownership(pool: &PgPool) -> Result<Ownership, String> {
    let schema = current_schema(pool).await?;
    capture_ownership(pool, &schema).await
}

/// The problems of [`ownership`] alone, without the roles start-up only warns about.
pub async fn ownership_problems(pool: &PgPool) -> Result<Vec<String>, String> {
    Ok(ownership(pool).await?.problems)
}

/// The problems as a list under a heading, one per line.
pub fn problem_list(problems: &[String]) -> String {
    problems
        .iter()
        .map(|p| format!("\n  - {p}"))
        .collect::<String>()
}

/// An install, a repair or a removal that Postgres refused with 42501 (`must be owner of
/// function ...`, `permission denied for schema ...`): says who owns what, which Postgres does not.
/// It lists the objects this role does not own: those the start-up check refuses for, and those it
/// accepts but cannot act as the owner of. Nothing else (a grant, say) is why the install was denied.
async fn explain_denied(pool: &PgPool, schema: &str, msg: String) -> String {
    let schema_hint = if msg.contains("permission denied for schema") {
        format!(
            ". The engine's role needs `USAGE` and `CREATE` on the schema (`GRANT USAGE, CREATE ON \
             SCHEMA {} TO <role>`)",
            quote_ident(schema)
        )
    } else {
        String::new()
    };
    if let Ok(facts) = owner_facts(pool, schema).await {
        let mut found = judge(schema, &facts, Check::Owners);
        found.extend(foreign_owners(&facts));
        if !found.is_empty() {
            return format!(
                "{msg}{schema_hint}. This role can only change the capture objects it owns; \
                 found:{}",
                problem_list(&found)
            );
        }
    }
    format!(
        "{msg}{schema_hint}. This role can only change the capture objects it owns: check who owns \
         the `vitral_*` functions and the tables `documents`, `commits`, `schema_state`, \
         `ext_pending`, `ext_mark`, `ext_reconcile_state` and `ext_reconcile_skipped` (`\\df+`, \
         `\\dt+`), and \
         `ALTER ... OWNER TO` this role for the ones that belong to another"
    )
}

async fn installed_triggers(pool: &PgPool, schema: &str) -> Result<i64, String> {
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = $1 AND t.tgname = ANY($2) AND NOT t.tgisinternal",
    )
    .bind(schema)
    .bind(TRIGGERS.map(String::from).to_vec())
    .fetch_one(pool)
    .await
    .map_err(|err| format!("{err} in: external writes"))
}

enum Job {
    Install {
        schema: String,
        pre: String,
        rest: String,
        print: String,
        /// Run the DDL even if the recorded fingerprint is the wanted one and the capture healthy.
        force: bool,
    },
    Remove,
}

/// Why a job failed: the message, and the SQLSTATE when Postgres gave one.
struct Fail {
    code: Option<String>,
    msg: String,
}

enum JobError {
    Db(sqlx::Error),
    /// The tenant-key check failed (nothing was installed).
    Key(String),
}

impl From<sqlx::Error> for JobError {
    fn from(err: sqlx::Error) -> Self {
        Self::Db(err)
    }
}

const TRIES: u32 = 30;

/// Runs the job on a dedicated connection with a short `lock_timeout`, retrying when the lock
/// cannot be had (55P03) or on a deadlock (40P01): DDL on `documents` must not stall the engine's
/// own writes behind a long external transaction.
async fn run_locked(pool: &PgPool, job: &Job, rust_key: fn(&str) -> i32) -> Result<bool, Fail> {
    let plain = |msg: String| Fail { code: None, msg };
    let mut conn = sqlx::postgres::PgConnection::connect_with(&*pool.connect_options())
        .await
        .map_err(|err| plain(err.to_string()))?;
    sqlx::query(&format!(
        "SET lock_timeout = '{}ms'",
        crate::db::SCHEMA_LOCK_TIMEOUT_MS
    ))
    .execute(&mut conn)
    .await
    .map_err(|err| plain(err.to_string()))?;
    let mut last = String::new();
    for attempt in 0..TRIES {
        let out = match job {
            Job::Install {
                schema,
                pre,
                rest,
                print,
                force,
            } => install_once(&mut conn, schema, pre, rest, print, *force, rust_key).await,
            Job::Remove => remove_once(&mut conn)
                .await
                .map(|()| true)
                .map_err(JobError::from),
        };
        match out {
            Ok(ran) => {
                let _ = conn.close().await;
                return Ok(ran);
            }
            Err(JobError::Key(msg)) => {
                let _ = conn.close().await;
                return Err(plain(msg));
            }
            Err(JobError::Db(err)) => {
                let code = err
                    .as_database_error()
                    .and_then(|e| e.code().map(|c| c.to_string()));
                if matches!(code.as_deref(), Some("55P03") | Some("40P01")) {
                    last = err.to_string();
                    let wait = 50 * (u64::from(attempt) + 1).min(10);
                    tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
                    continue;
                }
                let _ = conn.close().await;
                return Err(Fail {
                    code,
                    msg: format!("{err} in: external writes"),
                });
            }
        }
    }
    let _ = conn.close().await;
    Err(plain(format!(
        "external writes: could not get the lock on `documents` ({last})"
    )))
}

async fn install_once(
    conn: &mut sqlx::postgres::PgConnection,
    schema: &str,
    pre: &str,
    rest: &str,
    print: &str,
    force: bool,
    rust_key: fn(&str) -> i32,
) -> Result<bool, JobError> {
    let mut tx = conn.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1, 0)")
        .bind(DDL_LOCK_CLASS)
        .execute(&mut *tx)
        .await?;
    // Whoever held the lock may have installed the same version while we waited.
    let current: Option<String> =
        sqlx::query_scalar("SELECT hash FROM schema_state WHERE name = $1")
            .bind(STATE_NAME)
            .fetch_optional(&mut *tx)
            .await?;
    let healthy = trigger_problems(&trigger_rows(&mut *tx, schema).await?).is_empty()
        && hint_function_problems(&mut *tx, schema).await?.is_empty()
        && wide_state_problems(&mut *tx, schema).await?.is_empty();
    if !force && current.as_deref() == Some(print) && healthy {
        tx.commit().await?;
        return Ok(false);
    }
    // The key function first, and the parity check on it, before a trigger exists: on a mismatch
    // the transaction rolls back and nothing is left installed. (`Executor::execute` on the text,
    // not `raw_sql`: the watchdog runs this from a spawned task, and the `raw_sql` future is not
    // provably `Send` for every lifetime. Both send the text as one simple query.)
    sqlx::Executor::execute(&mut *tx, pre).await?;
    check_key(&mut tx, rust_key).await?;
    sqlx::Executor::execute(&mut *tx, rest).await?;
    sqlx::query(
        "INSERT INTO schema_state (name, hash, applied_at) VALUES ($1, $2, clock_timestamp()) \
         ON CONFLICT (name) DO UPDATE SET hash = EXCLUDED.hash, applied_at = clock_timestamp()",
    )
    .bind(STATE_NAME)
    .bind(print)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// Drops the triggers and functions, and leaves the staging tables and the `commits` columns.
async fn remove_once(conn: &mut sqlx::postgres::PgConnection) -> Result<(), sqlx::Error> {
    let mut tx = conn.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1, 0)")
        .bind(DDL_LOCK_CLASS)
        .execute(&mut *tx)
        .await?;
    sqlx::Executor::execute(&mut *tx, DROP_SQL).await?;
    sqlx::query("DELETE FROM schema_state WHERE name = $1")
        .bind(STATE_NAME)
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

/// Strings that stress the key: empty, ASCII, multi-byte, long, and keys on both sides of 2^31.
pub const PROBE_TENANTS: [&str; 8] = [
    "",
    "a",
    "tenant-1",
    "acme",
    "ñandú",
    "日本語テナント",
    "🙂 emoji tenant",
    "a-tenant-id-that-is-longer-than-sixty-four-bytes-0123456789-0123456789-0123456789",
];

/// The flush takes its locks through `vitral_tenant_key`; if it ever disagreed with
/// `mutate::tenant_key`, optimistic validation would silently lose soundness.
async fn check_key(
    conn: &mut sqlx::postgres::PgConnection,
    rust_key: fn(&str) -> i32,
) -> Result<(), JobError> {
    for tenant in PROBE_TENANTS {
        let sql: i32 = sqlx::query_scalar("SELECT vitral_tenant_key($1)")
            .bind(tenant)
            .fetch_one(&mut *conn)
            .await?;
        let rust = rust_key(tenant);
        if sql != rust {
            return Err(JobError::Key(format!(
                "external writes: vitral_tenant_key({tenant:?}) = {sql} but the engine computes {rust}; \
                 refusing to enable the capture"
            )));
        }
    }
    Ok(())
}

async fn probe_job(pool: &PgPool, rust_key: fn(&str) -> i32) -> Result<(), JobError> {
    let mut conn = pool.acquire().await?;
    check_key(&mut conn, rust_key).await
}

async fn probe_with(pool: &PgPool, rust_key: fn(&str) -> i32) -> Result<(), String> {
    probe_job(pool, rust_key).await.map_err(|err| match err {
        JobError::Key(msg) => msg,
        JobError::Db(err) => format!("{err} in: external writes"),
    })
}

/// Checks the SQL tenant key against the Rust one on a pooled connection.
pub async fn probe_tenant_key(pool: &PgPool) -> Result<(), String> {
    probe_with(pool, crate::mutate::tenant_key).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn off_when_unset_empty_or_off() {
        for spec in ["", "  ", "off", "OFF"] {
            assert!(!Config::parse(spec).unwrap().enabled(), "{spec:?}");
        }
    }

    #[test]
    fn parses_names_and_patterns() {
        let cfg = Config::parse("orders, imports_* ,orders").unwrap();
        assert!(cfg.enabled());
        assert!(cfg.allows("orders"));
        assert!(cfg.allows("imports_2026"));
        assert!(cfg.allows("imports_"));
        assert!(!cfg.allows("import"));
        assert!(!cfg.allows("orders2"));
        assert!(!cfg.allows("notes"));
    }

    #[test]
    fn star_means_every_table_except_reserved_ones() {
        let cfg = Config::parse("*").unwrap();
        assert!(cfg.allows("anything"));
        assert!(!cfg.allows("_auth_x"));
        assert!(!cfg.allows("auth_sessions"));
        assert!(cfg.allows("author"));
    }

    #[test]
    fn rejects_odd_characters() {
        for spec in ["a;b", "x'y", "a b", "orders%", "ñ"] {
            assert!(Config::parse(spec).is_err(), "{spec:?}");
        }
    }

    #[test]
    fn global_min_secs_parses_zero_and_falls_back_on_junk() {
        assert_eq!(Config::off().global_min_secs, 10);
        assert_eq!(parse_secs(None, 10), 10);
        assert_eq!(parse_secs(Some(""), 10), 10);
        assert_eq!(parse_secs(Some("0"), 10), 0);
        assert_eq!(parse_secs(Some(" 3 "), 10), 3);
        for junk in ["-1", "1.5", "ten", "5s"] {
            assert_eq!(parse_secs(Some(junk), 10), 10, "{junk:?}");
        }
    }

    #[test]
    fn the_watchdog_checks_every_minute_unless_told_otherwise() {
        assert_eq!(Config::off().watchdog_secs, 60);
        assert_eq!(Config::parse("orders").unwrap().watchdog_secs, 60);
        assert_eq!(parse_secs(Some("0"), WATCHDOG_SECS), 0, "0 is a value, not unset");
        assert_eq!(parse_secs(Some("5"), WATCHDOG_SECS), 5);
        assert_eq!(parse_secs(Some("soon"), WATCHDOG_SECS), 60);
    }

    #[test]
    fn global_min_secs_is_capped() {
        assert_eq!(global_min_secs(None), 10);
        assert_eq!(global_min_secs(Some("0")), 0);
        assert_eq!(global_min_secs(Some("300")), 300);
        assert_eq!(global_min_secs(Some("301")), 300);
        assert_eq!(global_min_secs(Some("86400")), 300);
        // Too big for a u64 is not a number: the default, not the cap.
        assert_eq!(global_min_secs(Some("99999999999999999999999")), 10);
    }

    #[test]
    fn wide_lock_min_ms_defaults_to_a_second_takes_zero_and_is_clamped() {
        assert_eq!(Config::off().wide_lock_min_ms, 1_000);
        assert_eq!(Config::parse("orders").unwrap().wide_lock_min_ms, 1_000);
        assert_eq!(wide_lock_min_ms(None), 1_000);
        assert_eq!(wide_lock_min_ms(Some("")), 1_000);
        assert_eq!(wide_lock_min_ms(Some("0")), 0, "0 is a value, not unset");
        assert_eq!(wide_lock_min_ms(Some(" 250 ")), 250);
        assert_eq!(wide_lock_min_ms(Some("1")), 1);
        assert_eq!(wide_lock_min_ms(Some("60000")), 60_000);
        assert_eq!(wide_lock_min_ms(Some("60001")), 60_000);
        assert_eq!(wide_lock_min_ms(Some("86400000")), 60_000);
        for junk in ["-1", "1.5", "slow", "5s"] {
            assert_eq!(wide_lock_min_ms(Some(junk)), 1_000, "{junk:?}");
        }
        // Too big for a u64 is not a number: the default, not the cap.
        assert_eq!(wide_lock_min_ms(Some("99999999999999999999999")), 1_000);
    }

    #[test]
    fn the_wide_lock_setting_is_part_of_the_install() {
        let on = install_sql("s1", &Config::parse("orders").unwrap());
        let mut cfg = Config::parse("orders").unwrap();
        cfg.wide_lock_min_ms = 0;
        let off = install_sql("s1", &cfg);
        assert_ne!(fingerprint(&on), fingerprint(&off));
        cfg.wide_lock_min_ms = 250;
        assert!(install_sql("s1", &cfg).contains("if 250 > 0 then"));
        assert!(on.contains("create sequence if not exists ext_wide_last;"));
        // The gate sits before the scope lock in the flush, and the engine's lock classes differ.
        let gate = on.find("pg_advisory_xact_lock(58238, hashtext('s1'))").unwrap();
        let scope = on.find("perform pg_advisory_xact_lock(58234, 0);").unwrap();
        assert!(gate < scope);
        // What skips the gate is read from the lock table, not from a setting a session can set.
        let skip = on.find("l.locktype = 'advisory' and l.classid = 58234").unwrap();
        assert!(skip < gate && on.contains("'AccessExclusiveLock'"));
        assert!(!on.contains("vitral.ext_scope"));
        assert!(!on.contains('@'), "an unreplaced placeholder");
    }

    #[test]
    fn glob_regex_keeps_punctuation_literal() {
        assert_eq!(glob_regex("imports_*").as_deref(), Some("^imports[_].*$"));
        assert_eq!(glob_regex("a.b-*").as_deref(), Some("^a[.]b[-].*$"));
        assert!(regex_like("^a[.]b[-].*$", "a.b-xyz"));
        assert!(!regex_like("^a[.]b[-].*$", "aXb-xyz"));
    }

    /// The lists the ownership check goes by say what the install does.
    #[test]
    fn the_checked_functions_are_the_ones_the_install_creates() {
        let sql = install_sql("s1", &Config::parse("orders").unwrap());
        for name in FUNCTIONS {
            let at = sql
                .find(&format!("function {name}("))
                .unwrap_or_else(|| panic!("{name} is not created"));
            let header = &sql[at..at + sql[at..].find("as $fn$").unwrap()];
            assert_eq!(
                header.contains("security definer"),
                DEFINER_FUNCTIONS.contains(&name),
                "{name}: {header}"
            );
            assert!(
                header.contains("security definer") == header.contains("set search_path = pg_catalog, \"s1\", pg_temp"),
                "{name} pins its search_path as the check expects: {header}"
            );
            assert!(sql.contains(&format!("revoke execute on function \"s1\".{name}(")), "{name}");
        }
        assert_eq!(sql.matches("revoke execute on function").count(), FUNCTIONS.len());
        assert!(DEFINER_FUNCTIONS.contains(&HINT_FUNCTION));
        for table in STATE_TABLES {
            assert!(sql.contains(&format!("table if not exists {table} (")), "{table}");
        }
    }

    /// What the install found before it created anything is recorded first, and the privileges of
    /// what it created are removed last, for the staging tables the install knows.
    #[test]
    fn the_install_records_what_exists_first_and_strips_what_it_created_last() {
        let (pre, rest) = install_parts("s1", &Config::parse("orders").unwrap());
        assert!(pre.trim_start().starts_with("select set_config('vitral.ext_existing'"), "{pre}");
        assert!(rest.trim_end().ends_with("end $do$;"));
        assert!(rest.contains("array['ext_pending', 'ext_mark', 'ext_reconcile_state', 'ext_reconcile_skipped']"));
        assert!(!rest.contains('@'), "every placeholder is replaced");
        let strip = rest.find("revoke all on %s %s from %s").unwrap();
        assert!(strip > rest.find("alter table ext_mark enable always trigger").unwrap());
        // The schema is looked up by name, not by casting `current_schema()` (which would parse a
        // name that needs quoting as an identifier).
        assert!(!format!("{pre}{rest}").contains("::regnamespace"));
    }

    #[test]
    fn a_long_hold_of_the_scope_lock_is_thirty_seconds_unless_a_test_says_otherwise() {
        assert_eq!(Config::off().wide_lock_long_secs, 30);
        assert_eq!(Config::parse("orders").unwrap().wide_lock_long_secs, 30);
        // Not part of the install: it changes nothing the database holds.
        let mut cfg = Config::parse("orders").unwrap();
        let before = fingerprint(&install_sql("s1", &cfg));
        cfg.wide_lock_long_secs = 0;
        assert_eq!(before, fingerprint(&install_sql("s1", &cfg)));
    }

    #[test]
    fn a_hold_of_a_later_transaction_of_the_same_backend_is_a_hold_of_its_own() {
        let hold = |started_micros| WideHolder {
            pid: Some(77),
            gid: None,
            application_name: "psql".into(),
            role: "loader".into(),
            xact_secs: 31.0,
            started_micros,
            shared: false,
        };
        assert_eq!(hold(5).key(), hold(5).key());
        assert_ne!(hold(5).key(), hold(6).key());
        let prepared = |started_micros| WideHolder {
            pid: None,
            gid: Some("g1".into()),
            started_micros,
            ..hold(0)
        };
        assert_ne!(prepared(5).key(), prepared(6).key(), "a gid used again is a new hold");
        assert_ne!(prepared(5).key(), hold(5).key());
    }

    fn function(name: &str, owner: &str) -> FunctionFact {
        let definer = DEFINER_FUNCTIONS.contains(&name);
        FunctionFact {
            name: name.into(),
            ident: format!("\"s\".{name}()"),
            owner: owner.into(),
            definer,
            path: definer.then(|| "search_path=pg_catalog, s, pg_temp".to_string()),
            execute: Vec::new(),
        }
    }

    fn table(name: &str, owner: &str) -> TableFact {
        TableFact {
            name: name.into(),
            ident: format!("\"s\".{name}"),
            owner: owner.into(),
            sequence: false,
            grants: Vec::new(),
            columns: Vec::new(),
        }
    }

    /// A role as a grantee; `PUBLIC` is `None`.
    fn role(name: &str) -> Grantee {
        Some(name.into())
    }

    /// The install as the engine role `eng` leaves it, in a schema owned by `boss`. The tables are
    /// the four staging tables (0 to 3), `documents` (4), `commits` (5), `schema_state` (6), the
    /// sequence of `ext_pending` (7) and the two sequences of the limit on table-wide flushes (8
    /// and 9).
    fn healthy() -> OwnerFacts {
        let mut tables: Vec<TableFact> = STATE_TABLES
            .iter()
            .chain(OTHER_CHECKED_TABLES.iter())
            .map(|t| table(t, "eng"))
            .collect();
        tables.push(TableFact {
            sequence: true,
            ..table("ext_pending_seq_seq", "eng")
        });
        for name in WIDE_SEQUENCES {
            tables.push(TableFact {
                sequence: true,
                ..table(name, "eng")
            });
        }
        OwnerFacts {
            me: "eng".into(),
            superuser: false,
            superusers: vec!["root".into(), "root2".into()],
            trusted: vec!["boss".into()],
            up: vec!["eng".into(), "group".into()],
            vouched: Vec::new(),
            broad: Vec::new(),
            path: "search_path=pg_catalog, s, pg_temp".into(),
            functions: FUNCTIONS.iter().map(|f| function(f, "eng")).collect(),
            tables,
            triggers: Vec::new(),
        }
    }

    #[test]
    fn a_healthy_install_has_no_problems() {
        assert_eq!(judge("s", &healthy(), Check::Full), Vec::<String>::new());
    }

    #[test]
    fn the_owner_may_be_a_trusted_role_and_no_other() {
        let mut facts = healthy();
        // The schema's owner (or a member of it), or a role this one is a member of whose members
        // are all trusted.
        facts.functions[0].owner = "boss".into();
        facts.tables[0].owner = "boss".into();
        facts.functions[2].owner = "group".into();
        // Another member of `group` is not trusted: it can act as the owner.
        let found = judge("s", &facts, Check::Full);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("is owned by \"group\""), "{found:?}");
        facts.vouched = vec!["group".into()];
        assert!(judge("s", &facts, Check::Full).is_empty());
        facts.functions[2].owner = "eng".into();
        facts.functions[1].owner = "restorer".into();
        facts.tables[4].owner = "restorer".into();
        let found = judge("s", &facts, Check::Full);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(
            found[0].contains("table \"s\".documents is owned by \"restorer\"")
                && found[0].contains("ALTER TABLE \"s\".documents OWNER TO \"eng\""),
            "{}",
            found[0]
        );
        assert!(
            found[1].contains("function \"s\".vitral_ext_slim() is owned by \"restorer\"")
                && found[1].contains("ALTER FUNCTION \"s\".vitral_ext_slim() OWNER TO \"eng\""),
            "{}",
            found[1]
        );
    }

    #[test]
    fn execute_is_open_to_nobody_but_the_roles_granted_the_hint_function() {
        let mut facts = healthy();
        let at = |name: &str, facts: &mut OwnerFacts| {
            facts.functions.iter().position(|f| f.name == name).unwrap()
        };
        // A role the operator granted the hint function to.
        let hint = at(HINT_FUNCTION, &mut facts);
        facts.functions[hint].execute = vec![role("loader"), role("other_loader")];
        assert!(judge("s", &facts, Check::Full).is_empty());
        // The same grant on any other function, and PUBLIC on the hint function, are not. Nor is
        // a grant to a role this one is a member of: its other members would hold it too.
        let stage = at("vitral_ext_stage", &mut facts);
        let flush = at("vitral_ext_flush", &mut facts);
        facts.functions[stage].execute = vec![role("loader")];
        facts.functions[flush].execute = vec![role("group")];
        facts.functions[hint].execute = vec![None];
        let found = judge("s", &facts, Check::Full);
        assert_eq!(found.len(), 3, "{found:?}");
        assert!(
            found.iter().any(|p| p.starts_with("\"group\" can EXECUTE function \"s\".vitral_ext_flush()")),
            "{found:?}"
        );
        assert!(
            found.iter().any(|p| p.contains("\"loader\" can EXECUTE function \"s\".vitral_ext_stage()")
                && p.contains("REVOKE EXECUTE ON FUNCTION \"s\".vitral_ext_stage() FROM \"loader\"")),
            "{found:?}"
        );
        assert!(
            found.iter().any(|p| p.starts_with("PUBLIC can EXECUTE function \"s\".vitral_ext_hint()")
                && p.contains("FROM PUBLIC")),
            "{found:?}"
        );
        // A trusted role may hold it (the schema's owner, say).
        facts.functions[stage].execute = vec![role("boss")];
        facts.functions[flush].execute = Vec::new();
        facts.functions[hint].execute = Vec::new();
        assert!(judge("s", &facts, Check::Full).is_empty());
        // A role really named PUBLIC is a role: it may hold the hint grant, and is named as itself.
        facts.functions[hint].execute = vec![role("PUBLIC")];
        assert!(judge("s", &facts, Check::Full).is_empty());
        facts.functions[stage].execute = vec![role("PUBLIC")];
        let found = judge("s", &facts, Check::Full);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with("\"PUBLIC\" can EXECUTE") && found[0].contains("FROM \"PUBLIC\""), "{found:?}");
    }

    #[test]
    fn a_role_that_can_write_a_staging_table_is_reported() {
        let mut facts = healthy();
        facts.tables[0].grants = vec![
            (role("writer"), "INSERT".into()),
            (role("writer"), "TRIGGER".into()),
            (None, "TRUNCATE".into()),
            (role("boss"), "DELETE".into()),
            // A member of this role's group would hold it too.
            (role("group"), "UPDATE".into()),
        ];
        // `documents` is written by the writers on purpose: only `TRIGGER` on it is closed.
        facts.tables[4].grants = vec![(role("writer"), "INSERT".into())];
        let found = judge("s", &facts, Check::Full);
        assert_eq!(found.len(), 3, "{found:?}");
        assert!(
            found[0].starts_with("PUBLIC has TRUNCATE on table \"s\".ext_pending")
                && found[0].contains("REVOKE TRUNCATE ON TABLE \"s\".ext_pending FROM PUBLIC"),
            "{}",
            found[0]
        );
        assert!(found[1].starts_with("\"group\" has UPDATE on table \"s\".ext_pending"), "{}", found[1]);
        assert!(
            found[2].contains("\"writer\" has INSERT, TRIGGER on table \"s\".ext_pending")
                && found[2].contains("REVOKE INSERT, TRIGGER ON TABLE \"s\".ext_pending FROM \"writer\""),
            "{}",
            found[2]
        );
    }

    #[test]
    fn a_trigger_on_documents_and_any_write_on_commits_are_reported() {
        let mut facts = healthy();
        // The writers' DML on `documents` is fine; a trigger on it runs as whoever writes next.
        facts.tables[4].grants = vec![
            (role("writer"), "INSERT".into()),
            (role("writer"), "UPDATE".into()),
            (role("writer"), "TRIGGER".into()),
        ];
        facts.tables[4].columns = vec![(role("writer"), "UPDATE".into(), "data".into())];
        facts.tables[5].grants = vec![(role("writer"), "INSERT".into()), (None, "MAINTAIN".into())];
        let found = judge("s", &facts, Check::Full);
        assert_eq!(found.len(), 3, "{found:?}");
        assert!(
            found[0].starts_with("\"writer\" has TRIGGER on table \"s\".documents")
                && found[0].contains("REVOKE TRIGGER ON TABLE \"s\".documents FROM \"writer\""),
            "{}",
            found[0]
        );
        assert!(found[1].starts_with("PUBLIC has MAINTAIN on table \"s\".commits"), "{}", found[1]);
        assert!(found[2].starts_with("\"writer\" has INSERT on table \"s\".commits"), "{}", found[2]);
    }

    #[test]
    fn a_privilege_on_single_columns_is_reported_with_the_revoke_that_removes_it() {
        let mut facts = healthy();
        facts.tables[0].columns = vec![
            (role("writer"), "INSERT".into(), "changes".into()),
            (role("writer"), "INSERT".into(), "tenants".into()),
            (role("writer"), "UPDATE".into(), "wide".into()),
            (role("boss"), "UPDATE".into(), "wide".into()),
        ];
        let found = judge("s", &facts, Check::Full);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(
            found[0].contains("\"writer\" has INSERT (\"changes\", \"tenants\") on table \"s\".ext_pending")
                && found[0].contains("REVOKE INSERT (\"changes\", \"tenants\") ON TABLE \"s\".ext_pending FROM \"writer\""),
            "{}",
            found[0]
        );
        assert!(found[1].contains("REVOKE UPDATE (\"wide\") ON TABLE \"s\".ext_pending FROM \"writer\""), "{}", found[1]);
    }

    #[test]
    fn update_on_the_sequence_of_a_staging_table_is_reported_and_usage_is_not() {
        let mut facts = healthy();
        facts.tables[7].grants = vec![
            (role("writer"), "UPDATE".into()),
            (role("reader"), "SELECT".into()),
            (role("reader"), "USAGE".into()),
            (role("boss"), "UPDATE".into()),
        ];
        let found = judge("s", &facts, Check::Full);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].starts_with("\"writer\" has UPDATE on sequence \"s\".ext_pending_seq_seq")
                && found[0].contains("REVOKE UPDATE ON SEQUENCE \"s\".ext_pending_seq_seq FROM \"writer\""),
            "{}",
            found[0]
        );
        // The owner of a sequence follows its table: it is not looked at.
        facts.tables[7].grants.clear();
        facts.tables[7].owner = "stranger".into();
        assert!(judge("s", &facts, Check::Full).is_empty());
    }

    /// The row that holds the install fingerprint is closed like `commits`: a role that deletes it
    /// makes every process reinstall and announce a change, and a trigger on it runs as the engine.
    #[test]
    fn schema_state_is_closed_to_writes_and_owned_by_a_trusted_role() {
        assert!(OTHER_CHECKED_TABLES.contains(&"schema_state"));
        let mut facts = healthy();
        assert_eq!(facts.tables[6].name, "schema_state");
        facts.tables[6].grants = vec![
            (role("writer"), "DELETE".into()),
            (role("writer"), "TRIGGER".into()),
            (role("reader"), "SELECT".into()),
            (role("boss"), "DELETE".into()),
        ];
        facts.tables[6].columns = vec![(role("writer"), "UPDATE".into(), "hash".into())];
        let found = judge("s", &facts, Check::Full);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(
            found[0].starts_with("\"writer\" has DELETE, TRIGGER on table \"s\".schema_state")
                && found[0].contains("install fingerprint")
                && found[0].contains("REVOKE DELETE, TRIGGER ON TABLE \"s\".schema_state FROM \"writer\""),
            "{}",
            found[0]
        );
        assert!(
            found[1].contains("REVOKE UPDATE (\"hash\") ON TABLE \"s\".schema_state FROM \"writer\""),
            "{}",
            found[1]
        );
        assert_eq!(judge("s", &facts, Check::BeforeInstall).len(), 2, "the install cannot fix it");

        facts.tables[6].grants.clear();
        facts.tables[6].columns.clear();
        facts.tables[6].owner = "stranger".into();
        let found = judge("s", &facts, Check::Full);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].starts_with("table \"s\".schema_state is owned by \"stranger\"")
                && found[0].contains("ALTER TABLE \"s\".schema_state OWNER TO \"eng\""),
            "{}",
            found[0]
        );
    }

    /// The sequences of the limit on table-wide flushes are checked like the staging tables: a role
    /// with `UPDATE` can `setval` them, one with `USAGE` can `nextval` them, and an owner who is not
    /// trusted can do what it likes.
    #[test]
    fn the_sequences_of_the_wide_flush_limit_are_checked_for_grants_and_owner() {
        assert_eq!(WIDE_SEQUENCES.len(), 2);
        for (at, name) in [(8, "ext_wide_last"), (9, "ext_wide_throttled")] {
            let mut facts = healthy();
            assert_eq!(facts.tables[at].name, name);
            facts.tables[at].grants = vec![
                (role("writer"), "UPDATE".into()),
                (role("reader"), "SELECT".into()),
                (role("boss"), "UPDATE".into()),
                (role("counter"), "USAGE".into()),
                (role("both"), "USAGE".into()),
                (role("both"), "UPDATE".into()),
            ];
            let found = judge("s", &facts, Check::Full);
            assert_eq!(found.len(), 3, "{found:?}");
            assert!(
                found[0].starts_with(&format!("\"both\" has UPDATE, USAGE on sequence \"s\".{name}"))
                    && found[0].contains(&format!("REVOKE UPDATE, USAGE ON SEQUENCE \"s\".{name} FROM \"both\"")),
                "{}",
                found[0]
            );
            assert!(
                found[1].starts_with(&format!("\"counter\" has USAGE on sequence \"s\".{name}"))
                    && found[1].contains("distort the limit")
                    && found[1].contains(&format!("REVOKE USAGE ON SEQUENCE \"s\".{name} FROM \"counter\"")),
                "{}",
                found[1]
            );
            assert!(
                found[2].starts_with(&format!("\"writer\" has UPDATE on sequence \"s\".{name}"))
                    && found[2].contains("defeat, break or distort the limit")
                    && found[2].contains(&format!("REVOKE UPDATE ON SEQUENCE \"s\".{name} FROM \"writer\"")),
                "{}",
                found[2]
            );

            // Unlike the sequence of a column, its owner is looked at: it follows no table.
            facts.tables[at].grants.clear();
            facts.tables[at].owner = "stranger".into();
            let found = judge("s", &facts, Check::Full);
            assert_eq!(found.len(), 1, "{found:?}");
            assert!(
                found[0].starts_with(&format!("sequence \"s\".{name} is owned by \"stranger\""))
                    && found[0].contains(&format!("ALTER SEQUENCE \"s\".{name} OWNER TO \"eng\"")),
                "{}",
                found[0]
            );
            facts.tables[at].owner = "boss".into();
            assert!(judge("s", &facts, Check::Full).is_empty());
        }
    }

    /// An owner this role cannot act as, and that the check accepts, is told apart from a refusal
    /// for the sequences too: the install fails with `must be owner` when it has to replace them.
    #[test]
    fn a_wide_sequence_owned_by_the_schema_owner_is_listed_as_not_replaceable() {
        let mut facts = healthy();
        facts.tables[8].owner = "boss".into();
        assert!(judge("s", &facts, Check::Full).is_empty());
        let lines = foreign_owners(&facts);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("sequence \"s\".ext_wide_last is owned by \"boss\""), "{lines:?}");
        assert!(lines[0].contains("ALTER SEQUENCE \"s\".ext_wide_last OWNER TO \"eng\""), "{lines:?}");
    }

    fn broad(group: &str, member: &str) -> BroadMember {
        BroadMember { group: group.into(), member: member.into() }
    }

    /// A role that reaches every table through a predefined role is listed, with the statement that
    /// removes it, but it is not one of the problems that refuse the start.
    #[test]
    fn a_member_of_a_predefined_role_is_listed_unless_trusted_and_never_refuses() {
        let mut facts = healthy();
        facts.broad = vec![
            broad("pg_maintain", "janitor"),
            broad("pg_write_all_data", "analyst"),
            broad("pg_write_all_data", "boss"),
            broad("pg_write_all_data", "eng"),
        ];
        assert!(judge("s", &facts, Check::Full).is_empty());
        assert!(judge("s", &facts, Check::BeforeInstall).is_empty());
        let found = broad_roles(&facts);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(
            found[0].contains("\"janitor\" is a member of pg_maintain")
                && found[0].contains("lock and maintain every table")
                && found[0].contains("REVOKE pg_maintain FROM \"janitor\""),
            "{}",
            found[0]
        );
        assert!(
            found[1].contains("\"analyst\" is a member of pg_write_all_data")
                && found[1].contains("REVOKE pg_write_all_data FROM \"analyst\""),
            "{}",
            found[1]
        );
    }

    /// A superuser can do anything, so a grant to one is no grant; an engine that is a superuser
    /// itself accepts a superuser as an owner, and one that is not does not.
    #[test]
    fn a_superuser_engine_accepts_superuser_owners_and_every_engine_ignores_their_grants() {
        let mut facts = healthy();
        facts.functions[0].owner = "root".into();
        facts.tables[5].owner = "root2".into();
        facts.tables[0].grants = vec![(role("root"), "INSERT".into())];
        facts.functions[1].execute = vec![role("root2")];
        // Not a superuser itself: the owners are strangers, the grants are not looked at.
        let found = judge("s", &facts, Check::Full);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found[0].contains("table \"s\".commits is owned by \"root2\""), "{found:?}");
        assert!(found[1].contains("function \"s\".vitral_tenant_key() is owned by \"root\""), "{found:?}");
        facts.superuser = true;
        assert!(judge("s", &facts, Check::Full).is_empty());
        // Only a superuser is accepted: another role's is not.
        facts.functions[2].owner = "stranger".into();
        assert_eq!(judge("s", &facts, Check::Full).len(), 1);
    }

    #[test]
    fn a_trigger_on_a_written_table_must_run_a_function_of_a_trusted_owner() {
        let mut facts = healthy();
        let trigger = |name: &str, table: &str, owner: &str| TriggerFact {
            name: name.into(),
            table: format!("\"s\".{table}"),
            function: format!("\"s\".audit_{name}()"),
            owner: owner.into(),
        };
        facts.triggers = vec![
            trigger("mine", "documents", "eng"),
            trigger("schema_owners", "documents", "boss"),
            trigger("root_made", "commits", "root"),
            trigger("audit", "documents", "stranger"),
            trigger("part", "documents_2026", "stranger"),
        ];
        let found = judge("s", &facts, Check::Full);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(
            found[0].starts_with("trigger \"audit\" on table \"s\".documents runs function \"s\".audit_audit()")
                && found[0].contains("owned by \"stranger\"")
                && found[0].contains("DROP TRIGGER \"audit\" ON \"s\".documents")
                && found[0].contains("ALTER FUNCTION \"s\".audit_audit() OWNER TO \"eng\""),
            "{}",
            found[0]
        );
        assert!(found[1].contains("trigger \"part\" on table \"s\".documents_2026"), "{}", found[1]);
        // The check before the install looks at it too: the install does not touch these.
        assert_eq!(judge("s", &facts, Check::BeforeInstall).len(), 2);
    }

    /// What the install fixes is not a reason to refuse before it runs: `PUBLIC` on a function (it
    /// revokes that) and a function's `SECURITY DEFINER` settings (it sets them). Who owns an object
    /// and what another role holds on it are.
    #[test]
    fn the_check_before_the_install_leaves_out_what_the_install_puts_right() {
        let mut facts = healthy();
        let stage = facts.functions.iter().position(|f| f.name == "vitral_ext_stage").unwrap();
        let flush = facts.functions.iter().position(|f| f.name == "vitral_ext_flush").unwrap();
        facts.functions[stage].execute = vec![None];
        facts.functions[flush].definer = false;
        facts.functions[flush].path = None;
        assert_eq!(judge("s", &facts, Check::Full).len(), 2);
        assert!(judge("s", &facts, Check::BeforeInstall).is_empty());

        facts.functions[stage].execute = vec![None, role("loader")];
        facts.functions[0].owner = "stranger".into();
        facts.tables[0].grants = vec![(role("loader"), "INSERT".into())];
        facts.tables[4].grants = vec![(role("loader"), "TRIGGER".into())];
        let found = judge("s", &facts, Check::BeforeInstall);
        assert_eq!(found.len(), 4, "{found:?}");
        assert!(found.iter().all(|p| !p.starts_with("PUBLIC")), "{found:?}");
    }

    #[test]
    fn references_on_a_staging_table_or_commits_is_reported_and_on_documents_is_not() {
        assert!(WRITE_PRIVILEGES.contains(&"REFERENCES"));
        let mut facts = healthy();
        facts.tables[0].grants = vec![(role("fk"), "REFERENCES".into())];
        facts.tables[5].columns = vec![(role("fk"), "REFERENCES".into(), "num".into())];
        facts.tables[4].grants = vec![(role("fk"), "REFERENCES".into())];
        let found = judge("s", &facts, Check::Full);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found[0].contains("REVOKE REFERENCES ON TABLE \"s\".ext_pending FROM \"fk\""), "{}", found[0]);
        assert!(
            found[1].contains("REVOKE REFERENCES (\"num\") ON TABLE \"s\".commits FROM \"fk\""),
            "{}",
            found[1]
        );
    }

    #[test]
    fn an_owner_this_role_cannot_act_as_is_listed_but_a_superuser_has_none() {
        let mut facts = healthy();
        assert!(foreign_owners(&facts).is_empty());
        // Accepted by `judge` (the schema's owner), but this role cannot replace it.
        facts.functions[0].owner = "boss".into();
        facts.tables[5].owner = "boss".into();
        // A role this one is a member of: it can.
        facts.vouched = vec!["group".into()];
        facts.functions[1].owner = "group".into();
        assert!(judge("s", &facts, Check::Full).is_empty());
        let found = foreign_owners(&facts);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(
            found[0].starts_with("function \"s\".vitral_tenant_key() is owned by \"boss\"")
                && found[0].contains("ALTER FUNCTION \"s\".vitral_tenant_key() OWNER TO \"eng\""),
            "{}",
            found[0]
        );
        assert!(found[1].starts_with("table \"s\".commits is owned by \"boss\""), "{}", found[1]);
        // A stranger's is `judge`'s, not listed twice.
        facts.functions[2].owner = "stranger".into();
        assert_eq!(foreign_owners(&facts).len(), 2);
        facts.superuser = true;
        assert!(foreign_owners(&facts).is_empty());
    }

    /// What a failed install is about: who owns what. A grant, a trigger or a setting is not.
    #[test]
    fn the_check_for_a_denied_install_lists_owners_only() {
        let mut facts = healthy();
        facts.functions[0].owner = "stranger".into();
        facts.tables[5].owner = "stranger".into();
        facts.functions[1].execute = vec![None, role("loader")];
        facts.functions[2].definer = false;
        facts.tables[0].grants = vec![(role("loader"), "INSERT".into())];
        facts.triggers = vec![TriggerFact {
            name: "audit".into(),
            table: "\"s\".documents".into(),
            function: "\"s\".audit()".into(),
            owner: "stranger".into(),
        }];
        assert!(judge("s", &facts, Check::Full).len() > 5);
        let found = judge("s", &facts, Check::Owners);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found[0].starts_with("table \"s\".commits is owned by \"stranger\""), "{}", found[0]);
        assert!(
            found[1].starts_with("function \"s\".vitral_tenant_key() is owned by \"stranger\""),
            "{}",
            found[1]
        );
    }

    /// A restore without privileges leaves `PUBLIC` able to execute the functions (and a function
    /// altered since may have lost its settings): the install puts that back, so the start runs it
    /// in full instead of refusing. Not when anything else is wrong, nor when it could not replace
    /// a function it does not own.
    #[test]
    fn an_install_is_run_again_only_for_what_it_puts_right_on_functions_this_role_can_replace() {
        let mut facts = healthy();
        for f in &mut facts.functions {
            f.execute = vec![None];
        }
        let flush = facts.functions.iter().position(|f| f.name == "vitral_ext_flush").unwrap();
        facts.functions[flush].definer = false;
        facts.functions[flush].path = None;
        assert_eq!(judge("s", &facts, Check::Full).len(), FUNCTIONS.len() + 1);
        assert!(install_puts_right("s", &facts));

        // A function of a role this one is a member of can be replaced; the schema's owner's cannot.
        facts.functions[0].owner = "group".into();
        facts.vouched = vec!["group".into()];
        assert!(install_puts_right("s", &facts));
        facts.functions[1].owner = "boss".into();
        assert!(!install_puts_right("s", &facts), "accepted as an owner, but not replaceable");
        facts.superuser = true;
        assert!(install_puts_right("s", &facts), "a superuser can replace anything");
        facts.superuser = false;
        facts.functions[1].owner = "eng".into();

        // A grant the install cannot take away, or an owner it cannot change.
        facts.tables[0].grants = vec![(role("loader"), "INSERT".into())];
        assert!(!install_puts_right("s", &facts));
        facts.tables[0].grants.clear();
        facts.tables[5].owner = "stranger".into();
        assert!(!install_puts_right("s", &facts));
    }

    #[test]
    fn a_function_that_stopped_being_security_definer_or_lost_its_search_path_is_reported() {
        let mut facts = healthy();
        let flush = facts.functions.iter().position(|f| f.name == "vitral_ext_flush").unwrap();
        facts.functions[flush].definer = false;
        let stage = facts.functions.iter().position(|f| f.name == "vitral_ext_stage").unwrap();
        facts.functions[stage].path = Some("search_path=public, pg_catalog".into());
        let hint = facts.functions.iter().position(|f| f.name == HINT_FUNCTION).unwrap();
        facts.functions[hint].path = None;
        // Spacing does not matter; a helper (which is not `SECURITY DEFINER`) is left alone.
        let capture = facts.functions.iter().position(|f| f.name == "vitral_ext_capture_ins").unwrap();
        facts.functions[capture].path = Some("search_path=pg_catalog,s,pg_temp".into());
        let slim = facts.functions.iter().position(|f| f.name == "vitral_ext_slim").unwrap();
        facts.functions[slim].path = Some("search_path=public".into());
        let found = judge("s", &facts, Check::Full);
        assert_eq!(found.len(), 3, "{found:?}");
        assert!(found.iter().all(|p| p.contains(
            "ALTER FUNCTION") && p.contains("SECURITY DEFINER SET search_path = pg_catalog, \"s\", pg_temp")));
        assert!(found.iter().any(|p| p.contains("vitral_ext_flush") && p.contains("SECURITY INVOKER")));
        assert!(found.iter().any(|p| p.contains("vitral_ext_stage") && p.contains("search_path = public, pg_catalog")));
        assert!(found.iter().any(|p| p.contains("vitral_ext_hint") && p.contains("no search_path set")));
    }

    #[test]
    fn install_sql_depends_on_allowlist_and_caps() {
        let a = install_sql("s1", &Config::parse("orders").unwrap());
        let same = install_sql("s1", &Config::parse("orders").unwrap());
        assert_eq!(fingerprint(&a), fingerprint(&same));
        assert_ne!(
            fingerprint(&a),
            fingerprint(&install_sql("s1", &Config::parse("orders,notes").unwrap()))
        );
        assert_ne!(
            fingerprint(&a),
            fingerprint(&install_sql("s2", &Config::parse("orders").unwrap()))
        );
        let mut capped = Config::parse("orders").unwrap();
        capped.stmt_row_cap = 7;
        assert_ne!(fingerprint(&a), fingerprint(&install_sql("s1", &capped)));
        assert!(a.contains("\"s1\""));
        assert!(a.contains("function vitral_ext_hint("));
        assert!(a.contains("revoke execute on function \"s1\".vitral_ext_hint("));
        assert!(!a.contains('@'), "an unreplaced placeholder");
    }
}
