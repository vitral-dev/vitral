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
    /// recorded and no other role can create objects in the schema (`extwatchdog.rs`). A
    /// broken capture is reinstalled by the check that finds it. 0 turns the checks off.
    pub watchdog_secs: u64,
    /// A COMMIT that is about to take the exclusive scope lock (a table-wide external change)
    /// first waits, without any scope lock, until this many milliseconds have passed since the
    /// previous one took it. Part of the install text. 0 turns the limit off.
    pub wide_lock_min_ms: u64,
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
-- flushes that had to wait. A rollback does not undo either: the lock was taken.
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
    -- or in the sleep) holds no scope lock, so engine commits go on. The sleep is at most the
    -- setting. A transaction that already holds the scope lock from an earlier flush (`SET
    -- CONSTRAINTS ALL IMMEDIATE`) skips the wait: asking for the gate while holding it would
    -- invert the order and can deadlock with the writer that holds the gate.
    if @WIDE_MIN_MS@ > 0 and current_setting('vitral.ext_scope', true) is distinct from x::text then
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
  if @WIDE_MIN_MS@ > 0 then
    perform set_config('vitral.ext_scope', x::text, true);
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
                    fail.msg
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
    install_checked(pool, cfg, &schema, rust_key, false)
        .await
        .map(|_| ())
}

/// The install of [`ensure`] after the privilege check: the idempotent install under the advisory
/// lock, then the tenant-key check. The watchdog repairs with it too (`extwatchdog.rs`). `true`
/// when this call ran the DDL, `false` when the capture was already installed and healthy (another
/// process got there first). `fail_probe` makes the check after the install fail as a dropped
/// connection would (see [`FAIL_NEXT_PROBE`]).
async fn install_checked(
    pool: &PgPool,
    cfg: &Config,
    schema: &str,
    rust_key: fn(&str) -> i32,
    fail_probe: bool,
) -> Result<bool, String> {
    let (pre, rest) = install_parts(schema, cfg);
    let print = fingerprint(&format!("{pre}{rest}"));
    let job = Job::Install {
        schema: schema.to_string(),
        pre,
        rest,
        print,
    };
    let ran = run_locked(pool, &job, rust_key).await.map_err(|f| f.msg)?;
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
        Err(JobError::Db(err)) => Err(format!("{err} in: external writes")),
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
    install_checked(pool, cfg, &schema, crate::mutate::tenant_key, fail_probe).await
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

/// How many table-wide flushes had to wait for the limit (`VITRAL_EXT_WIDE_LOCK_MIN_MS`) since the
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

/// A backend other than the engine's that holds the exclusive scope lock.
#[derive(Debug, Clone, PartialEq)]
pub struct WideHolder {
    pub pid: i32,
    pub application_name: String,
    pub role: String,
    /// Seconds since its transaction started.
    pub xact_secs: f64,
}

/// The sessions that do not carry the engine's `application_name` and hold the exclusive scope
/// lock (58234, 0) in a transaction that began more than `over_secs` ago. A catalog read: `pg_locks`
/// lists every backend, but `pg_stat_activity` hides the other roles' sessions from a role that is
/// neither a superuser nor a member of `pg_read_all_stats`, and such a session has no start time
/// here, so it is not reported.
pub async fn wide_lock_holders(pool: &PgPool, over_secs: u64) -> Result<Vec<WideHolder>, String> {
    let rows: Vec<(i32, String, String, f64)> = sqlx::query_as(
        "SELECT a.pid, a.application_name::text, a.usename::text, \
                EXTRACT(EPOCH FROM clock_timestamp() - a.xact_start)::float8 \
         FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid \
         WHERE l.locktype = 'advisory' AND l.granted AND l.mode = 'ExclusiveLock' \
           AND l.classid = 58234 AND l.objid = 0 AND l.objsubid = 2 \
           AND l.database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
           AND a.xact_start IS NOT NULL AND a.application_name NOT LIKE $1 \
           AND clock_timestamp() - a.xact_start > make_interval(secs => $2) \
         ORDER BY a.xact_start",
    )
    .bind(format!("{ENGINE_APP}%"))
    .bind(over_secs as f64)
    .fetch_all(pool)
    .await
    .map_err(|err| format!("{err} in: external writes"))?;
    Ok(rows
        .into_iter()
        .map(|(pid, application_name, role, xact_secs)| WideHolder {
            pid,
            application_name,
            role,
            xact_secs,
        })
        .collect())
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
            } => install_once(&mut conn, schema, pre, rest, print, rust_key).await,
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
    if current.as_deref() == Some(print) && healthy {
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
        assert!(install_sql("s1", &cfg).contains("if 250 > 0 and"));
        assert!(on.contains("create sequence if not exists ext_wide_last;"));
        // The gate sits before the scope lock in the flush, and the engine's lock classes differ.
        let gate = on.find("pg_advisory_xact_lock(58238, hashtext('s1'))").unwrap();
        let scope = on.find("perform pg_advisory_xact_lock(58234, 0);").unwrap();
        assert!(gate < scope);
        assert!(!on.contains('@'), "an unreplaced placeholder");
    }

    #[test]
    fn glob_regex_keeps_punctuation_literal() {
        assert_eq!(glob_regex("imports_*").as_deref(), Some("^imports[_].*$"));
        assert_eq!(glob_regex("a.b-*").as_deref(), Some("^a[.]b[-].*$"));
        assert!(regex_like("^a[.]b[-].*$", "a.b-xyz"));
        assert!(!regex_like("^a[.]b[-].*$", "aXb-xyz"));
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
