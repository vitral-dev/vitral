//! Hardening of SQL readers: permissions, role settings, and the watchdog.
//!
//! `script()` is the only part that requires superuser (the `vitral_engine` group and `EXECUTE` on the
//! locks and on `lo_*`). The database owner can revoke `TEMPORARY` and `CREATE`, restore the
//! reader settings, and watch. Without that `EXECUTE`, the engine does not create readers.
//!
//! `deploy/postgres/harden.sql` is `script()` byte for byte. See `docs/operations/sql-read.md`.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use sqlx::{PgPool, Postgres, Transaction};

use crate::sqlread;

/// Advisory-lock signatures that `PUBLIC` must not execute. `pg_advisory_unlock_all()` is not listed:
/// it only releases the session's own locks.
pub const ADVISORY_FUNCS: &[&str] = &[
    "pg_advisory_lock(bigint)",
    "pg_advisory_lock(integer, integer)",
    "pg_advisory_lock_shared(bigint)",
    "pg_advisory_lock_shared(integer, integer)",
    "pg_advisory_unlock(bigint)",
    "pg_advisory_unlock(integer, integer)",
    "pg_advisory_unlock_shared(bigint)",
    "pg_advisory_unlock_shared(integer, integer)",
    "pg_advisory_xact_lock(bigint)",
    "pg_advisory_xact_lock(integer, integer)",
    "pg_advisory_xact_lock_shared(bigint)",
    "pg_advisory_xact_lock_shared(integer, integer)",
    "pg_try_advisory_lock(bigint)",
    "pg_try_advisory_lock(integer, integer)",
    "pg_try_advisory_lock_shared(bigint)",
    "pg_try_advisory_lock_shared(integer, integer)",
    "pg_try_advisory_xact_lock(bigint)",
    "pg_try_advisory_xact_lock(integer, integer)",
    "pg_try_advisory_xact_lock_shared(bigint)",
    "pg_try_advisory_xact_lock_shared(integer, integer)",
];

/// `lo_*` functions that create or read a large object. They are revoked from `PUBLIC` and not granted
/// to the group: the engine does not use them.
pub const LO_FUNCS: &[&str] = &[
    "lo_create(oid)",
    "lo_creat(integer)",
    "lo_from_bytea(oid, bytea)",
    "lo_import(text)",
    "lo_import(text, oid)",
];

/// Group without login that keeps `EXECUTE` on the locks.
pub const ENGINE_GROUP: &str = "vitral_engine";

/// How often the serving process checks. Tests call [`watch`] directly.
pub const WATCH_EVERY: Duration = Duration::from_secs(5);

/// The role's `statement_timeout` (30 s) plus a margin: the watchdog only catches whoever turned it off.
const ACTIVE_CANCEL: Duration = Duration::from_secs(35);
/// If the query is still running, the session is terminated.
const ACTIVE_TERMINATE: Duration = Duration::from_secs(45);
/// The role's `idle_in_transaction_session_timeout` (60 s) plus a margin.
const IDLE_TX_TERMINATE: Duration = Duration::from_secs(65);

/// Thresholds for one watchdog pass. Production uses 35 s, 45 s and 65 s. Tests pass
/// short values, including zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatchLimits {
    pub active_cancel: Duration,
    pub active_terminate: Duration,
    pub idle_tx_terminate: Duration,
}

impl WatchLimits {
    pub const fn production() -> Self {
        Self {
            active_cancel: ACTIVE_CANCEL,
            active_terminate: ACTIVE_TERMINATE,
            idle_tx_terminate: IDLE_TX_TERMINATE,
        }
    }
}

/// What is missing for the database to count as hardened, and whether the current role can keep operating.
///
/// An empty `missing` means `ok`. `can_lock` is separate: the database can be hardened while the role is not
/// in the group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hardening {
    pub missing: Vec<String>,
    pub superuser: bool,
    pub can_lock: bool,
}

impl Hardening {
    pub fn ok(&self) -> bool {
        self.missing.is_empty()
    }

    pub fn status(&self) -> &'static str {
        if self.ok() { "ok" } else { "pending" }
    }

    /// Locks or `lo_*` are still reachable by `PUBLIC`, or this role cannot take the engine's locks.
    /// `TEMPORARY` and `CREATE` alone do not block a new reader: the owner already tried to remove them.
    pub fn blocks_new_reader(&self) -> bool {
        !self.can_lock || self.missing.iter().any(|item| is_lock_or_lo(item))
    }
}

fn is_lock_or_lo(item: &str) -> bool {
    ADVISORY_FUNCS.contains(&item) || LO_FUNCS.contains(&item)
}

/// Script for the superuser, in this database. Plain SQL, one transaction, idempotent.
pub fn script() -> String {
    let mut out = String::from(
        "-- Harden this database for SQL readers.\n\
         -- The vitral_engine group keeps EXECUTE on the advisory-lock functions\n\
         -- and PUBLIC loses it, along with the lo_* functions. Idempotent.\n\
         BEGIN;\n\n",
    );
    for stmt in script_statements() {
        out.push_str(&stmt);
        out.push_str(";\n\n");
    }
    out.push_str("COMMIT;\n");
    out
}

/// Body of [`script`], without `BEGIN` or `COMMIT`. `ensure` runs it inside its own transaction:
/// a `COMMIT` here would commit too early.
pub fn script_statements() -> Vec<String> {
    let mut all = Vec::with_capacity(ADVISORY_FUNCS.len() + LO_FUNCS.len());
    all.extend_from_slice(ADVISORY_FUNCS);
    all.extend_from_slice(LO_FUNCS);
    vec![
        format!(
            r#"-- Group without login. If it already exists, its attributes are left unchanged.
DO $$
BEGIN
    CREATE ROLE {ENGINE_GROUP} NOLOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS;
EXCEPTION
    WHEN duplicate_object THEN
        NULL;
END
$$"#
        ),
        format!(
            "GRANT EXECUTE ON FUNCTION\n{}\n    TO {ENGINE_GROUP}",
            func_list(ADVISORY_FUNCS)
        ),
        format!(
            r#"-- The database owner inherits the group if it is not already a member.
-- pg_has_role is true for a superuser, so this grant is skipped in that case.
DO $$
DECLARE
    owner_name name;
BEGIN
    SELECT pg_get_userbyid(datdba) INTO owner_name
      FROM pg_database
     WHERE datname = current_database();
    IF NOT pg_has_role(owner_name, '{ENGINE_GROUP}', 'MEMBER') THEN
        EXECUTE format('GRANT {ENGINE_GROUP} TO %I WITH INHERIT TRUE, SET FALSE', owner_name);
    END IF;
END
$$"#
        ),
        format!(
            r#"-- GRANT first: this transaction must not leave the engine without its locks.
-- lo_* is revoked and is not granted to the group.
REVOKE EXECUTE ON FUNCTION
{}
    FROM PUBLIC"#,
            func_list(&all)
        ),
    ]
}

fn func_list(sigs: &[&str]) -> String {
    sigs.iter()
        .map(|sig| format!("    {sig}"))
        .collect::<Vec<_>>()
        .join(",\n")
}

/// What the database owner can do without being superuser.
pub fn owner_statements(database: &str) -> Vec<String> {
    let db = sqlread::quote_ident(database);
    vec![
        format!("REVOKE TEMPORARY ON DATABASE {db} FROM PUBLIC"),
        "REVOKE CREATE ON SCHEMA public FROM PUBLIC".to_string(),
    ]
}

/// The four `ALTER ROLE … IN DATABASE … SET` statements for a reader. `search_path` is the views' schema.
pub fn reader_defaults(role: &str, database: &str, read_schema: &str) -> Vec<String> {
    let ident = sqlread::quote_ident(role);
    let db = sqlread::quote_ident(database);
    let path = sqlread::quote_ident(read_schema);
    let timeout = sqlread::READER_STATEMENT_TIMEOUT;
    vec![
        format!("ALTER ROLE {ident} IN DATABASE {db} SET default_transaction_read_only = on"),
        format!("ALTER ROLE {ident} IN DATABASE {db} SET statement_timeout = '{timeout}'"),
        format!(
            "ALTER ROLE {ident} IN DATABASE {db} SET idle_in_transaction_session_timeout = '60s'"
        ),
        format!("ALTER ROLE {ident} IN DATABASE {db} SET search_path = {path}"),
    ]
}

/// `GRANT <reader> TO CURRENT_USER` with the membership the watchdog needs to see and terminate sessions.
pub fn membership_grant_sql(role: &str) -> String {
    format!(
        "GRANT {} TO CURRENT_USER WITH INHERIT TRUE, SET FALSE",
        sqlread::quote_ident(role)
    )
}

/// Exact command for the superuser, with the database name as is.
pub fn superuser_hint(database: &str) -> String {
    format!(
        "a Postgres superuser must run, in this database: \
         vitral sql harden --print | psql -v ON_ERROR_STOP=1 -d {database}"
    )
}

pub fn unhardened_message(database: &str, state: &Hardening) -> String {
    format!(
        "the database is not hardened for SQL readers ({}). {}",
        state.missing.join(", "),
        superuser_hint(database)
    )
}

pub fn cannot_lock_message() -> String {
    format!(
        "the current role cannot take advisory locks. Grant it the {ENGINE_GROUP} group: \
         GRANT {ENGINE_GROUP} TO CURRENT_USER WITH INHERIT TRUE, SET FALSE"
    )
}

/// Checks. Changes nothing. Does not use `has_*_privilege('public', …)`: `public` is not a role.
pub async fn check(pool: &PgPool) -> Result<Hardening, String> {
    read_state(pool).await
}

/// `check`, apply what this role can, and `check` again. The state comes from the second
/// read: a `REVOKE` without permission only warns.
///
/// If this role cannot take locks, it does not try the readers lock and returns the first
/// `check` (the caller decides whether that prevents starting up or creating a reader).
pub async fn ensure(pool: &PgPool) -> Result<Hardening, String> {
    let first = read_state(pool).await?;
    if !first.can_lock {
        return Ok(first);
    }
    let repair = repair_needed(pool).await?;
    if first.missing.is_empty() && !repair {
        return Ok(first);
    }
    let database = current_database(pool).await?;
    let mut tx = pool.begin().await.map_err(|err| err.to_string())?;
    sqlread::lock_readers(&mut tx).await?;
    let locked = read_state_tx(&mut tx).await?;
    if locked
        .missing
        .iter()
        .any(|item| item == "TEMPORARY" || item == "CREATE")
    {
        for stmt in owner_statements(&database) {
            exec_query(&mut tx, &stmt).await?;
        }
    }
    if locked.superuser && locked.missing.iter().any(|item| is_lock_or_lo(item)) {
        for stmt in script_statements() {
            exec_query(&mut tx, &stmt).await?;
        }
    }
    repair_readers(&mut tx, &database).await?;
    tx.commit().await.map_err(|err| err.to_string())?;
    let second = read_state(pool).await?;
    if !second.superuser && second.blocks_new_reader() {
        eprintln!("vitral: {}", superuser_hint(&database));
    }
    Ok(second)
}

/// Runs alongside `sync_on_boot`. Startup fails only if this role cannot take the engine's locks.
/// With no readers (other than the browser's) it does not touch permissions. Any other failure is logged and startup continues.
pub async fn on_boot(pool: &PgPool) -> Result<(), String> {
    let state = check(pool).await?;
    if !state.can_lock {
        return Err(cannot_lock_message());
    }
    match reader_count(pool).await {
        Ok(0) => return Ok(()),
        Ok(_) => {}
        Err(err) => {
            eprintln!("vitral: could not count SQL readers: {err}");
            return Ok(());
        }
    }
    if let Err(err) = ensure(pool).await {
        eprintln!("vitral: could not harden SQL readers: {err}");
    }
    Ok(())
}

/// One pass. Takes no advisory locks. The serving process runs it; tests call it directly.
pub async fn watch(pool: &PgPool, limits: WatchLimits) -> Result<(), String> {
    let database = current_database(pool).await?;
    let browser = sqlread::browser_role_name(&database).unwrap_or_default();
    let hits: Vec<SessionHit> = sqlx::query_as(
        "SELECT a.pid, \
                a.usename::text AS usename, \
                EXISTS ( \
                    SELECT 1 FROM pg_locks l \
                     WHERE l.pid = a.pid AND l.locktype = 'advisory' \
                ) AS advisory, \
                (a.state = 'active' \
                 AND a.query_start IS NOT NULL \
                 AND a.query_start <= now() - $1::interval) AS cancel_active, \
                (a.state = 'active' \
                 AND a.query_start IS NOT NULL \
                 AND a.query_start <= now() - $2::interval) AS terminate_active, \
                (a.state = 'idle in transaction' \
                 AND a.state_change IS NOT NULL \
                 AND a.state_change <= now() - $3::interval) AS terminate_idle \
           FROM pg_stat_activity a \
           JOIN sql_readers s ON s.role_name = a.usename \
          WHERE a.datname = current_database() \
            AND a.pid <> pg_backend_pid() \
            AND s.role_name <> $4",
    )
    .bind(interval_arg(limits.active_cancel))
    .bind(interval_arg(limits.active_terminate))
    .bind(interval_arg(limits.idle_tx_terminate))
    .bind(&browser)
    .fetch_all(pool)
    .await
    .map_err(|err| err.to_string())?;

    let mut closed_login = HashSet::new();
    for hit in hits {
        if hit.advisory {
            let cut = terminate(pool, hit.pid).await;
            if closed_login.insert(hit.usename.clone()) {
                let login = set_nologin(pool, &hit.usename).await;
                log_advisory(&hit.usename, hit.pid, cut, login);
            } else if let Err(err) = cut {
                eprintln!(
                    "vitral: watchdog: could not terminate pid {} of reader {}: {err}",
                    hit.pid, hit.usename
                );
            }
            continue;
        }
        if hit.terminate_active
            && let Err(err) = terminate(pool, hit.pid).await
        {
            eprintln!(
                "vitral: watchdog: could not terminate pid {} of reader {}: {err}",
                hit.pid, hit.usename
            );
        } else if hit.cancel_active
            && let Err(err) = cancel(pool, hit.pid).await
        {
            eprintln!(
                "vitral: watchdog: could not cancel pid {} of reader {}: {err}",
                hit.pid, hit.usename
            );
        }
        if hit.terminate_idle
            && let Err(err) = terminate(pool, hit.pid).await
        {
            eprintln!(
                "vitral: watchdog: could not terminate pid {} of reader {}: {err}",
                hit.pid, hit.usename
            );
        }
    }
    Ok(())
}

/// Every [`WATCH_EVERY`] in the serving process. Stops when `cancel` becomes true.
pub fn spawn_watcher(pool: PgPool, mut cancel: tokio::sync::watch::Receiver<bool>) {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                changed = cancel.changed() => {
                    if changed.is_err() || *cancel.borrow() {
                        break;
                    }
                }
                _ = tokio::time::sleep(WATCH_EVERY) => {
                    if *cancel.borrow() {
                        break;
                    }
                    if let Err(err) = watch(&pool, WatchLimits::production()).await {
                        eprintln!("vitral: SQL reader watchdog: {err}");
                    }
                }
            }
        }
    });
}

#[derive(Debug, sqlx::FromRow)]
struct SessionHit {
    pid: i32,
    usename: String,
    advisory: bool,
    cancel_active: bool,
    terminate_active: bool,
    terminate_idle: bool,
}

fn log_advisory(role: &str, pid: i32, cut: Result<(), String>, login: Result<(), String>) {
    match (cut, login) {
        (Ok(()), Ok(())) => eprintln!(
            "vitral: reader {role} (pid {pid}) holds an advisory lock: the session was terminated \
             and the role was set to NOLOGIN. Revoke it and create another one; it is not re-enabled automatically."
        ),
        (Err(err), Ok(())) => eprintln!(
            "vitral: reader {role} (pid {pid}) holds an advisory lock: could not terminate \
             the session ({err}); the role was set to NOLOGIN. Revoke it and create another one; it is not re-enabled automatically."
        ),
        (Ok(()), Err(err)) => eprintln!(
            "vitral: reader {role} (pid {pid}) holds an advisory lock: the session was terminated, \
             but the role could not be set to NOLOGIN: {err}"
        ),
        (Err(cut), Err(login)) => eprintln!(
            "vitral: reader {role} (pid {pid}) holds an advisory lock: could not terminate \
             the session ({cut}) or set the role to NOLOGIN ({login})"
        ),
    }
}

fn interval_arg(limit: Duration) -> String {
    format!("{} milliseconds", limit.as_millis())
}

async fn terminate(pool: &PgPool, pid: i32) -> Result<(), String> {
    backend_signal(pool, pid, "SELECT pg_terminate_backend($1)").await
}

async fn cancel(pool: &PgPool, pid: i32) -> Result<(), String> {
    backend_signal(pool, pid, "SELECT pg_cancel_backend($1)").await
}

async fn backend_signal(pool: &PgPool, pid: i32, sql: &str) -> Result<(), String> {
    let ok: bool = sqlx::query_scalar(sql)
        .bind(pid)
        .fetch_one(pool)
        .await
        .map_err(|err| err.to_string())?;
    if ok {
        Ok(())
    } else {
        Err("postgres did not accept the signal".into())
    }
}

async fn set_nologin(pool: &PgPool, role: &str) -> Result<(), String> {
    let ident = sqlread::quote_ident(role);
    sqlx::query(&format!("ALTER ROLE {ident} NOLOGIN"))
        .execute(pool)
        .await
        .map(|_| ())
        .map_err(|err| err.to_string())
}

async fn read_state(pool: &PgPool) -> Result<Hardening, String> {
    Ok(assemble(
        read_funcs_pool(pool).await?,
        read_flag_pool(pool, TEMP_SQL).await?,
        read_flag_pool(pool, CREATE_SQL).await?,
        read_bool_pool(pool, "SELECT rolsuper FROM pg_roles WHERE rolname = current_user").await?,
        read_bool_pool(
            pool,
            "SELECT has_function_privilege(current_user, 'pg_advisory_xact_lock(bigint)', 'EXECUTE')",
        )
        .await?,
    ))
}

async fn read_state_tx(tx: &mut Transaction<'_, Postgres>) -> Result<Hardening, String> {
    // Each query releases its borrow of the transaction when it finishes.
    let funcs = read_funcs_tx(tx).await?;
    let temporary = read_flag_tx(tx, TEMP_SQL).await?;
    let create = read_flag_tx(tx, CREATE_SQL).await?;
    let superuser = read_bool_tx(
        tx,
        "SELECT rolsuper FROM pg_roles WHERE rolname = current_user",
    )
    .await?;
    let can_lock = read_bool_tx(
        tx,
        "SELECT has_function_privilege(current_user, 'pg_advisory_xact_lock(bigint)', 'EXECUTE')",
    )
    .await?;
    Ok(assemble(funcs, temporary, create, superuser, can_lock))
}

fn assemble(
    funcs: HashMap<String, bool>,
    temporary: bool,
    create: bool,
    superuser: bool,
    can_lock: bool,
) -> Hardening {
    let mut missing = Vec::new();
    for sig in ADVISORY_FUNCS.iter().chain(LO_FUNCS.iter()) {
        // Missing from the catalog or still executable by PUBLIC.
        match funcs.get(*sig) {
            Some(false) => {}
            Some(true) | None => missing.push((*sig).to_string()),
        }
    }
    if temporary {
        missing.push("TEMPORARY".into());
    }
    if create {
        missing.push("CREATE".into());
    }
    Hardening {
        missing,
        superuser,
        can_lock,
    }
}

const TEMP_SQL: &str = "SELECT COALESCE(( \
    SELECT EXISTS ( \
        SELECT 1 FROM aclexplode(COALESCE(d.datacl, acldefault('d', d.datdba))) \
             AS a \
         WHERE a.grantee = 0 AND a.privilege_type = 'TEMPORARY' \
    ) FROM pg_database d WHERE d.datname = current_database() \
), false)";

const CREATE_SQL: &str = "SELECT COALESCE(( \
    SELECT EXISTS ( \
        SELECT 1 FROM aclexplode(COALESCE(n.nspacl, acldefault('n', n.nspowner))) \
             AS a \
         WHERE a.grantee = 0 AND a.privilege_type = 'CREATE' \
    ) FROM pg_namespace n WHERE n.nspname = 'public' \
), false)";

fn func_sigs() -> Vec<String> {
    ADVISORY_FUNCS
        .iter()
        .chain(LO_FUNCS.iter())
        .map(|sig| (*sig).to_string())
        .collect()
}

const FUNCS_SQL: &str =         "SELECT p.proname || '(' || pg_get_function_identity_arguments(p.oid) || ')' AS sig,                 EXISTS (                     SELECT 1 FROM aclexplode(COALESCE(p.proacl, acldefault('f', p.proowner)))                          AS a                      WHERE a.grantee = 0 AND a.privilege_type = 'EXECUTE'                 ) AS public_exec            FROM pg_proc p            JOIN pg_namespace n ON n.oid = p.pronamespace           WHERE n.nspname = 'pg_catalog'             AND (p.proname || '(' || pg_get_function_identity_arguments(p.oid) || ')') = ANY($1::text[])";

async fn read_funcs_pool(pool: &PgPool) -> Result<HashMap<String, bool>, String> {
    let sigs = func_sigs();
    let rows: Vec<(String, bool)> = sqlx::query_as(FUNCS_SQL)
        .bind(&sigs)
        .fetch_all(pool)
        .await
        .map_err(|err| err.to_string())?;
    Ok(rows.into_iter().collect())
}

async fn read_funcs_tx(tx: &mut Transaction<'_, Postgres>) -> Result<HashMap<String, bool>, String> {
    let sigs = func_sigs();
    let rows: Vec<(String, bool)> = sqlx::query_as(FUNCS_SQL)
        .bind(&sigs)
        .fetch_all(&mut **tx)
        .await
        .map_err(|err| err.to_string())?;
    Ok(rows.into_iter().collect())
}

async fn read_flag_pool(pool: &PgPool, sql: &str) -> Result<bool, String> {
    sqlx::query_scalar(sql)
        .fetch_one(pool)
        .await
        .map_err(|err| err.to_string())
}

async fn read_flag_tx(tx: &mut Transaction<'_, Postgres>, sql: &str) -> Result<bool, String> {
    sqlx::query_scalar(sql)
        .fetch_one(&mut **tx)
        .await
        .map_err(|err| err.to_string())
}

async fn read_bool_pool(pool: &PgPool, sql: &str) -> Result<bool, String> {
    read_flag_pool(pool, sql).await
}

async fn read_bool_tx(tx: &mut Transaction<'_, Postgres>, sql: &str) -> Result<bool, String> {
    read_flag_tx(tx, sql).await
}

async fn current_database(pool: &PgPool) -> Result<String, String> {
    sqlx::query_scalar("SELECT current_database()::text")
        .fetch_one(pool)
        .await
        .map_err(|err| err.to_string())
}

async fn reader_count(pool: &PgPool) -> Result<i64, String> {
    let database = current_database(pool).await?;
    let browser = sqlread::browser_role_name(&database).unwrap_or_default();
    sqlx::query_scalar("SELECT count(*) FROM sql_readers WHERE role_name <> $1")
        .bind(&browser)
        .fetch_one(pool)
        .await
        .map_err(|err| err.to_string())
}

#[derive(Debug, sqlx::FromRow)]
struct ReaderSetting {
    role_name: String,
    setconfig: Option<Vec<String>>,
}

async fn load_readers_pool(pool: &PgPool, browser: &str) -> Result<Vec<ReaderSetting>, String> {
    sqlx::query_as(        "SELECT s.role_name, rs.setconfig            FROM sql_readers s            JOIN pg_roles r ON r.rolname = s.role_name            LEFT JOIN pg_db_role_setting rs              ON rs.setrole = r.oid             AND rs.setdatabase = (SELECT oid FROM pg_database WHERE datname = current_database())           WHERE s.role_name <> $1           ORDER BY s.role_name")
        .bind(browser)
        .fetch_all(pool)
        .await
        .map_err(|err| err.to_string())
}

async fn load_readers_tx(tx: &mut Transaction<'_, Postgres>, browser: &str) -> Result<Vec<ReaderSetting>, String> {
    sqlx::query_as(        "SELECT s.role_name, rs.setconfig            FROM sql_readers s            JOIN pg_roles r ON r.rolname = s.role_name            LEFT JOIN pg_db_role_setting rs              ON rs.setrole = r.oid             AND rs.setdatabase = (SELECT oid FROM pg_database WHERE datname = current_database())           WHERE s.role_name <> $1           ORDER BY s.role_name")
        .bind(browser)
        .fetch_all(&mut **tx)
        .await
        .map_err(|err| err.to_string())
}

async fn repair_needed(pool: &PgPool) -> Result<bool, String> {
    let database = current_database(pool).await?;
    let browser = sqlread::browser_role_name(&database).unwrap_or_default();
    let rows = load_readers_pool(pool, &browser).await?;
    if rows.is_empty() {
        return Ok(false);
    }
    let schema = read_schema_name(pool).await?;
    for row in &rows {
        if !settings_match(row.setconfig.as_deref(), &schema) {
            return Ok(true);
        }
        let usage = has_usage_pool(pool, &row.role_name).await?;
        if !usage {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn repair_readers(tx: &mut Transaction<'_, Postgres>, database: &str) -> Result<(), String> {
    let browser = sqlread::browser_role_name(database).unwrap_or_default();
    let rows = load_readers_tx(tx, &browser).await?;
    let schema: String = sqlx::query_scalar("SELECT current_schema()::text")
        .fetch_one(&mut **tx)
        .await
        .map_err(|err| err.to_string())?;
    let schema = sqlread::read_schema(&schema);
    for row in &rows {
        if !settings_match(row.setconfig.as_deref(), &schema) {
            for stmt in reader_defaults(&row.role_name, database, &schema) {
                exec_query(tx, &stmt).await?;
            }
        }
        if !has_usage_tx(tx, &row.role_name).await? {
            grant_membership(tx, &row.role_name).await?;
        }
    }
    Ok(())
}

async fn read_schema_name(pool: &PgPool) -> Result<String, String> {
    let schema: String = sqlx::query_scalar("SELECT current_schema()::text")
        .fetch_one(pool)
        .await
        .map_err(|err| err.to_string())?;
    Ok(sqlread::read_schema(&schema))
}

async fn has_usage_pool(pool: &PgPool, role: &str) -> Result<bool, String> {
    sqlx::query_scalar("SELECT pg_has_role(current_user, $1, 'USAGE')")
        .bind(role)
        .fetch_one(pool)
        .await
        .map_err(|err| err.to_string())
}

async fn has_usage_tx(tx: &mut Transaction<'_, Postgres>, role: &str) -> Result<bool, String> {
    sqlx::query_scalar("SELECT pg_has_role(current_user, $1, 'USAGE')")
        .bind(role)
        .fetch_one(&mut **tx)
        .await
        .map_err(|err| err.to_string())
}

/// A failing `GRANT` (role created by someone else) does not abort the transaction: it warns and continues.
async fn grant_membership(tx: &mut Transaction<'_, Postgres>, role: &str) -> Result<(), String> {
    exec_query(tx, "SAVEPOINT vitral_grant_lector").await?;
    let granted = exec_query(tx, &membership_grant_sql(role)).await;
    if let Err(err) = granted {
        exec_query(tx, "ROLLBACK TO SAVEPOINT vitral_grant_lector").await?;
        eprintln!("vitral: could not grant reader {role} to the engine role: {err}");
    }
    exec_query(tx, "RELEASE SAVEPOINT vitral_grant_lector").await?;
    Ok(())
}


async fn exec_query(tx: &mut Transaction<'_, Postgres>, sql: &str) -> Result<(), String> {
    sqlx::query(sql)
        .execute(&mut **tx)
        .await
        .map(|_| ())
        .map_err(|err| err.to_string())
}

fn settings_match(setconfig: Option<&[String]>, schema: &str) -> bool {
    let empty: &[String] = &[];
    let config = setconfig.unwrap_or(empty);
    let expected = [
        ("default_transaction_read_only", "on"),
        ("statement_timeout", sqlread::READER_STATEMENT_TIMEOUT),
        ("idle_in_transaction_session_timeout", "60s"),
        ("search_path", schema),
    ];
    expected.iter().all(|(key, want)| {
        config.iter().any(|item| {
            let Some((name, value)) = item.split_once('=') else {
                return false;
            };
            if name != *key {
                return false;
            }
            if *key == "search_path" {
                value.trim().trim_matches('"') == *want
            } else {
                value.eq_ignore_ascii_case(want)
            }
        })
    })
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn harden_sql_matches_script() {
        let path =
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("deploy/postgres/harden.sql");
        let file = std::fs::read_to_string(&path).unwrap();
        let text = script();
        assert_eq!(file, text);
        assert!(text.starts_with("-- Harden"));
        assert!(text.contains("BEGIN;\n"));
        assert!(text.ends_with("COMMIT;\n"));
        assert!(!text.contains("\\c"));
        assert!(!text.contains("\\password"));
        assert!(!text.contains("provisioner"));
        for sig in ADVISORY_FUNCS.iter().chain(LO_FUNCS.iter()) {
            assert!(text.contains(sig), "{sig}");
        }
        assert_eq!(ADVISORY_FUNCS.len(), 20);
        assert_eq!(LO_FUNCS.len(), 5);
        let grant = text.split("REVOKE EXECUTE").next().unwrap();
        assert!(!grant.contains("lo_create"), "{grant}");
        assert!(text.contains("GRANT vitral_engine TO"));
        assert!(text.contains("INHERIT TRUE, SET FALSE"));
        let body = script_statements();
        assert_eq!(body.len(), 4);
        assert!(
            body.iter()
                .all(|stmt| !stmt.contains("BEGIN;") && !stmt.starts_with("COMMIT"))
        );
    }

    #[test]
    fn values_of_reader_and_owner() {
        let sql = reader_defaults("vitral_bi", "vitral", "vitral_read");
        assert_eq!(sql.len(), 4);
        assert!(sql[0].contains("default_transaction_read_only = on"));
        assert!(sql[1].contains("statement_timeout = '30s'"));
        assert!(sql[2].contains("idle_in_transaction_session_timeout = '60s'"));
        assert!(sql[3].contains("search_path = \"vitral_read\""));
        let owned = owner_statements("dep\"1");
        assert_eq!(
            owned[0],
            "REVOKE TEMPORARY ON DATABASE \"dep\"\"1\" FROM PUBLIC"
        );
        assert_eq!(owned[1], "REVOKE CREATE ON SCHEMA public FROM PUBLIC");
        assert!(settings_match(
            Some(&[
                "default_transaction_read_only=on".into(),
                "statement_timeout=30s".into(),
                "idle_in_transaction_session_timeout=60s".into(),
                "search_path=vitral_read".into(),
                "extra=1".into(),
            ]),
            "vitral_read",
        ));
        assert!(settings_match(
            Some(&[
                "default_transaction_read_only=on".into(),
                "statement_timeout=30s".into(),
                "idle_in_transaction_session_timeout=60s".into(),
                "search_path=\"vitral_read\"".into(),
            ]),
            "vitral_read",
        ));
        assert!(!settings_match(
            Some(&["statement_timeout=0".into()]),
            "vitral_read"
        ));
        assert!(!settings_match(None, "vitral_read"));
    }

    #[test]
    fn pending_by_locks_blocks_and_temporary_not() {
        let locks = Hardening {
            missing: vec!["pg_advisory_lock(bigint)".into(), "TEMPORARY".into()],
            superuser: false,
            can_lock: true,
        };
        assert!(!locks.ok());
        assert_eq!(locks.status(), "pending");
        assert!(locks.blocks_new_reader());
        let only_temp = Hardening {
            missing: vec!["TEMPORARY".into(), "CREATE".into()],
            superuser: false,
            can_lock: true,
        };
        assert!(!only_temp.blocks_new_reader());
        let no_lock = Hardening {
            missing: vec![],
            superuser: false,
            can_lock: false,
        };
        assert!(no_lock.ok());
        assert!(no_lock.blocks_new_reader());
        assert!(cannot_lock_message().contains(ENGINE_GROUP));
        assert!(
            superuser_hint("app1")
                .contains("vitral sql harden --print | psql -v ON_ERROR_STOP=1 -d app1")
        );
    }
}
