use std::str::FromStr;
use std::sync::Arc;

use serde_json::{Map, Value};
use sqlx::postgres::PgConnectOptions;
use sqlx::{PgPool, Postgres, Transaction};

use crate::anno::{self, Change, Read};
use crate::cmd::Cmd;
use crate::isolate::Fail;
use crate::limits::LIST_CAP;
use crate::registry::{self, Kind, Registry};
use crate::search;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Register,
    Query,
    Mutation,
}

pub struct Session {
    pub mode: Mode,
    pub now_ms: i64,
    pub reads: Vec<Read>,
    pub changes: Vec<Change>,
    pub force_retry: bool,
    /// SQLSTATE of the last database error `map_sql` mapped.
    pub last_sqlstate: Option<String>,
    /// A `Fail::Internal` or `Fail::Retry` has already come out of this execution.
    pub engine_fault: bool,
    pub registry: Arc<std::sync::Mutex<Registry>>,
    /// The tenant of the reads that knew it, by position in `reads` (see `anno::scope`).
    pub read_tenants: std::collections::HashMap<usize, String>,
    /// The handler read `ctx.auth` (see `Cmd::IdentityUsed`).
    pub identity_used: bool,
    /// Tenant of each job scheduled in this transaction: the limits count it on commit.
    pub scheduled: Vec<String>,
    /// A tenant limit this execution exceeded (the error comes out as a 429).
    pub limited: Option<crate::quota::Limited>,
}

impl Session {
    pub fn new(mode: Mode, now_ms: i64, registry: Arc<std::sync::Mutex<Registry>>) -> Self {
        Self {
            mode,
            now_ms,
            reads: Vec::new(),
            changes: Vec::new(),
            force_retry: false,
            last_sqlstate: None,
            engine_fault: false,
            registry,
            read_tenants: Default::default(),
            identity_used: false,
            scheduled: Vec::new(),
            limited: None,
        }
    }

    /// Records a read and, when known, the only tenant whose changes can affect it.
    pub fn read(&mut self, mut read: Read, tenant: Option<&str>) {
        if let Some(t) = tenant {
            self.read_tenants.insert(self.reads.len(), t.to_string());
            read.set_tenant(t);
        }
        self.reads.push(read);
    }

    pub fn scope(&self) -> anno::Scope {
        anno::scope(&self.reads, &self.read_tenants, &self.changes)
    }
}

#[derive(sqlx::FromRow)]
struct DocRow {
    #[allow(dead_code)]
    id: String,
    tenant_id: String,
    data: Value,
    version: i64,
}

pub fn schema_name() -> String {
    format!("s{}", ulid::Ulid::new().to_string().to_ascii_lowercase())
}

pub async fn admin_pool(url: &str) -> Result<PgPool, String> {
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(url)
        .await
        .map_err(|err| err.to_string())
}

pub fn options_for(url: &str, schema: &str) -> Result<PgConnectOptions, String> {
    let mut opts = PgConnectOptions::from_str(url).map_err(|err| err.to_string())?;
    // No statement or idle transaction hangs forever: the V8 watchdog stops
    // the JS, but not a slow query on the Rust side.
    let statement = crate::limits::env_usize("VITRAL_STATEMENT_TIMEOUT_MS", 30_000).to_string();
    let idle = crate::limits::env_usize("VITRAL_IDLE_TX_TIMEOUT_MS", 120_000).to_string();
    opts = opts.options([
        ("search_path", schema),
        ("statement_timeout", statement.as_str()),
        ("idle_in_transaction_session_timeout", idle.as_str()),
        // `insert_pending_sql` doubles quotes and assumes `\` does not escape (the default since 9.1).
        ("standard_conforming_strings", "on"),
    ]);
    Ok(opts)
}

pub async fn pool_for(url: &str, schema: &str) -> Result<(PgPool, PgConnectOptions), String> {
    connect_pool(url, schema, None).await
}

/// Same as `pool_for`, but each session carries `application_name`. Tests use it
/// to recognize their backends in `pg_stat_activity` (advisory locks
/// are database-wide). Production does not call it.
pub async fn pool_for_app(
    url: &str,
    schema: &str,
    application_name: &str,
) -> Result<(PgPool, PgConnectOptions), String> {
    connect_pool(url, schema, Some(application_name)).await
}

/// Connection options of every engine pool. With the external-writes capture on, the sessions
/// carry the marker `application_name` the triggers skip (the engine's own writes already have
/// their commit row); an explicit name (tests) wins.
fn pool_options(
    url: &str,
    schema: &str,
    application_name: Option<&str>,
    ext_on: bool,
) -> Result<PgConnectOptions, String> {
    let mut opts = options_for(url, schema)?;
    if let Some(name) = application_name {
        opts = opts.application_name(name);
    } else if ext_on {
        opts = opts.application_name(crate::extwrites::ENGINE_APP);
    }
    Ok(opts)
}

async fn connect_pool(
    url: &str,
    schema: &str,
    application_name: Option<&str>,
) -> Result<(PgPool, PgConnectOptions), String> {
    let ext_on = crate::extwrites::Config::from_env().is_ok_and(|cfg| cfg.enabled());
    let opts = pool_options(url, schema, application_name, ext_on)?;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(crate::limits::acquire_timeout())
        .max_connections(crate::limits::env_usize("DATABASE_POOL_SIZE", 8).clamp(1, 256) as u32)
        .connect_with(opts.clone())
        .await
        .map_err(|err| err.to_string())?;
    Ok((pool, opts))
}

pub async fn create_schema(admin: &PgPool, schema: &str) -> Result<(), String> {
    if !schema
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        return Err("invalid schema".into());
    }
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(admin)
        .await
        .map_err(|err| err.to_string())?;
    Ok(())
}

pub async fn drop_schema(admin: &PgPool, schema: &str) -> Result<(), String> {
    if !schema
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        return Err("invalid schema".into());
    }
    sqlx::query(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .execute(admin)
        .await
        .map_err(|err| err.to_string())?;
    Ok(())
}

/// Fingerprint of the schema this binary ships (schema.sql and the concurrent indexes).
pub fn schema_hash() -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(include_str!("../schema.sql").as_bytes());
    for (name, ddl) in CONCURRENT_INDEXES {
        h.update(name.as_bytes());
        h.update(ddl.as_bytes());
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Maximum wait for the lock of each schema statement. An `ALTER TABLE … IF NOT EXISTS`
/// takes ACCESS EXCLUSIVE even when there is nothing to change, and a `CREATE INDEX IF NOT EXISTS` takes
/// SHARE: if a long transaction (an `export`, a heavy query) holds the table, the statement
/// waits and every write queues up behind it. With this cap it gives up, lets the queue drain,
/// and retries: writes wait at most this long per attempt.
pub const SCHEMA_LOCK_TIMEOUT_MS: u64 = 2000;
const SCHEMA_LOCK_TRIES: u32 = 60;

pub async fn apply_schema(pool: &PgPool) -> Result<(), String> {
    let hash = schema_hash();
    // Same schema as the last one applied: no statement runs (none takes a lock).
    // That way a startup or a `vitral migrate/export/keys` with the engine running does not stall its writes.
    let applied: Option<String> = if schema_state_exists(pool).await? {
        sqlx::query_scalar("SELECT hash FROM schema_state WHERE name = 'schema'")
            .fetch_optional(pool)
            .await
            .map_err(|err| format!("{err} in: schema_state"))?
    } else {
        None
    };
    if applied.as_deref() != Some(hash.as_str()) {
        let sql = include_str!("../schema.sql");
        // A dedicated connection, not one from the pool: the `lock_timeout` does not stay set on a connection
        // that a mutation would use later.
        use sqlx::Connection as _;
        let mut conn = sqlx::postgres::PgConnection::connect_with(&*pool.connect_options())
            .await
            .map_err(|err| err.to_string())?;
        sqlx::query(&format!("SET lock_timeout = '{SCHEMA_LOCK_TIMEOUT_MS}ms'"))
            .execute(&mut conn)
            .await
            .map_err(|err| err.to_string())?;
        let mut out = Ok(());
        for stmt in split_sql(sql) {
            let stmt = stmt.trim();
            if stmt.is_empty() {
                continue;
            }
            out = schema_stmt(&mut conn, stmt).await;
            if out.is_err() {
                break;
            }
        }
        let _ = conn.close().await;
        out?;
    }
    for (name, ddl) in CONCURRENT_INDEXES {
        ensure_index_concurrently(pool, name, ddl).await?;
    }
    crate::files::ensure_secret(pool).await?;
    if applied.as_deref() != Some(hash.as_str()) {
        sqlx::query(
            "INSERT INTO schema_state (name, hash, applied_at) VALUES ('schema', $1, now()) \
             ON CONFLICT (name) DO UPDATE SET hash = EXCLUDED.hash, applied_at = now()",
        )
        .bind(&hash)
        .execute(pool)
        .await
        .map_err(|err| format!("{err} in: schema_state"))?;
    }
    Ok(())
}

async fn schema_state_exists(pool: &PgPool) -> Result<bool, String> {
    sqlx::query_scalar("SELECT to_regclass('schema_state') IS NOT NULL")
        .fetch_one(pool)
        .await
        .map_err(|err| format!("{err} in: schema_state"))
}

/// A schema statement with `lock_timeout`: if it cannot get the lock, it waits a bit and
/// retries (55P03 is `lock_not_available`).
/// A DDL statement outside `schema.sql` (e.g. on `vectors`, which `search.rs` creates), with the
/// same `lock_timeout` and the same retries: if a long transaction holds the table, it does not leave
/// writes queued up behind it. Dedicated connection, like `apply_schema`.
pub async fn schema_ddl(pool: &PgPool, stmt: &str) -> Result<(), String> {
    use sqlx::Connection as _;
    let mut conn = sqlx::postgres::PgConnection::connect_with(&*pool.connect_options())
        .await
        .map_err(|err| err.to_string())?;
    sqlx::query(&format!("SET lock_timeout = '{SCHEMA_LOCK_TIMEOUT_MS}ms'"))
        .execute(&mut conn)
        .await
        .map_err(|err| err.to_string())?;
    let out = schema_stmt(&mut conn, stmt).await;
    let _ = conn.close().await;
    out
}

async fn schema_stmt(conn: &mut sqlx::PgConnection, stmt: &str) -> Result<(), String> {
    let mut tries = 0;
    loop {
        match sqlx::query(stmt).execute(&mut *conn).await {
            Ok(_) => return Ok(()),
            Err(sqlx::Error::Database(db))
                if db.code().as_deref() == Some("55P03") && tries + 1 < SCHEMA_LOCK_TRIES =>
            {
                tries += 1;
                tokio::time::sleep(std::time::Duration::from_millis(250 + 50 * tries as u64)).await;
            }
            Err(err) => return Err(format!("{err} in: {stmt}")),
        }
    }
}

/// Splits the schema into statements on `;`, except inside a `$$ … $$` block (a `do`) or a `--` line comment.
fn split_sql(sql: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut start, mut quoted, mut i) = (0, false, 0);
    let bytes = sql.as_bytes();
    while i < bytes.len() {
        if bytes[i] == b'$' && bytes.get(i + 1) == Some(&b'$') {
            quoted = !quoted;
            i += 2;
            continue;
        }
        if !quoted && bytes[i] == b'-' && bytes.get(i + 1) == Some(&b'-') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b';' && !quoted {
            out.push(&sql[start..i]);
            start = i + 1;
        }
        i += 1;
    }
    out.push(&sql[start..]);
    out
}

/// Indexes added after the table already had rows. `CONCURRENTLY` does not block
/// a live deployment's writes while they are built.
pub const CONCURRENT_INDEXES: &[(&str, &str)] = &[
    // Per-tenant lists: `WHERE table_name AND tenant_id ORDER BY id LIMIT` is served by the index.
    (
        "documents_tenant_id",
        "create index concurrently if not exists documents_tenant_id \
         on documents (table_name, tenant_id, id)",
    ),
    // `actions::forget_retriable` looks up a job's last step.
    (
        "effects_job",
        "create index concurrently if not exists effects_job \
         on effects (job_key, step) where job_key is not null",
    ),
    // `actions::expire_effects` (`VITRAL_EFFECTS_RETENTION_DAYS`): steps by age…
    (
        "effects_at",
        "create index concurrently if not exists effects_at on effects (at)",
    ),
    // …and whether their job is still alive.
    (
        "jobs_active_key",
        "create index concurrently if not exists jobs_active_key on jobs (idempotency_key) \
         where status in ('pending', 'running')",
    ),
];

/// A `CREATE INDEX CONCURRENTLY` that was interrupted leaves the index invalid, and `if not exists`
/// would take it as done. An invalid one is dropped and built again.
async fn ensure_index_concurrently(pool: &PgPool, name: &str, ddl: &str) -> Result<(), String> {
    let valid: Option<bool> = sqlx::query_scalar(
        "SELECT i.indisvalid FROM pg_index i WHERE i.indexrelid = to_regclass($1)",
    )
    .bind(name)
    .fetch_optional(pool)
    .await
    .map_err(|err| format!("{err} in: index {name}"))?;
    if valid == Some(true) {
        return Ok(());
    }
    if valid == Some(false) {
        // Invalid is also the state of a build another process has in progress.
        // That one is not dropped: if it finishes it becomes valid; if it dies, the next startup fixes it.
        let building: Option<i32> = sqlx::query_scalar(
            "SELECT 1 FROM pg_stat_progress_create_index WHERE index_relid = to_regclass($1)",
        )
        .bind(name)
        .fetch_optional(pool)
        .await
        .map_err(|err| format!("{err} in: progress of {name}"))?;
        if building.is_some() {
            return Ok(());
        }
        sqlx::query(&format!("drop index concurrently if exists {name}"))
            .execute(pool)
            .await
            .map_err(|err| format!("{err} in: drop index {name}"))?;
    }
    sqlx::query(ddl)
        .execute(pool)
        .await
        .map_err(|err| format!("{err} in: {ddl}"))?;
    Ok(())
}

pub async fn read_c0(tx: &mut Transaction<'_, Postgres>) -> Result<i64, String> {
    sqlx::query_scalar("SELECT coalesce(max(num), 0)::bigint FROM commits")
        .fetch_one(&mut **tx)
        .await
        .map_err(|err| err.to_string())
}

pub async fn read_now_ms(tx: &mut Transaction<'_, Postgres>) -> Result<i64, String> {
    sqlx::query_scalar("SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint")
        .fetch_one(&mut **tx)
        .await
        .map_err(|err| err.to_string())
}

pub async fn dispatch(
    tx: &mut Transaction<'_, Postgres>,
    session: &mut Session,
    cmd: Cmd,
) -> Result<Value, Fail> {
    if is_local(&cmd) {
        return run_local(session, cmd);
    }
    match cmd {
        Cmd::Get { table, id, tenant } => get_doc(tx, session, table, id, tenant).await,
        Cmd::List {
            table,
            equals,
            order,
            take,
        } => list_docs(tx, session, table, equals, order, take).await,
        Cmd::Insert { table, doc } => insert_doc(tx, session, table, doc).await,
        Cmd::Patch {
            table,
            id,
            fields,
            tenant,
        } => patch_doc(tx, session, table, id, fields, tenant).await,
        Cmd::Delete { table, id, tenant } => delete_doc(tx, session, table, id, tenant).await,
        Cmd::Schedule {
            at_ms,
            name,
            args,
            idempotency_key,
        } => schedule(tx, session, at_ms, name, args, idempotency_key).await,
        Cmd::Now => {
            require_mutation(session)?;
            Ok(Value::from(session.now_ms))
        }
        Cmd::IndexQuery { spec } => {
            if let Some(table) = spec.get("table").and_then(Value::as_str) {
                reject_reserved(table)?;
            }
            crate::indexes::run_query(tx, session, spec).await
        }
        Cmd::Search {
            table,
            tenant_id,
            field,
            text,
            limit,
            filter,
        } => {
            reject_reserved(&table)?;
            search::search_text(tx, session, table, tenant_id, field, text, limit, filter).await
        }
        Cmd::VectorSearch {
            table,
            tenant_id,
            field,
            vector,
            limit,
            filter,
        } => {
            reject_reserved(&table)?;
            search::search_vectors(tx, session, table, tenant_id, field, vector, limit, filter)
                .await
        }
        Cmd::StorageGet { file_id, tenant } => {
            crate::files::storage_get(tx, session, file_id, tenant).await
        }
        Cmd::StorageReserve {
            tenant_id,
            content_type,
        } => crate::files::storage_reserve(tx, session, tenant_id, content_type).await,
        Cmd::StorageUrl {
            file_id,
            tenant,
            ttl_secs,
        } => crate::files::storage_url(tx, session, file_id, tenant, ttl_secs).await,
        Cmd::StorageDelete { file_id, tenant } => {
            crate::files::storage_delete(tx, session, file_id, tenant).await
        }
        Cmd::Fetch { .. } | Cmd::RunMutation { .. } => {
            Err(Fail::User("only an action can call the network".into()))
        }
        _ => Err(Fail::Internal("local op outside dispatch_local".into())),
    }
}
/// The ops that live in memory (declarations, `newId`): they do not need the transaction, so a
/// mutation does not take a connection while the script is only declaring. The rest go to SQL.
pub fn is_local(cmd: &Cmd) -> bool {
    matches!(
        cmd,
        Cmd::NewId
            | Cmd::IdentityUsed
            | Cmd::Register { .. }
            | Cmd::DefineTable { .. }
            | Cmd::Cron { .. }
            | Cmd::Migration { .. }
            | Cmd::Index { .. }
            | Cmd::HttpRoute { .. }
            | Cmd::SearchIndex { .. }
            | Cmd::VectorIndex { .. }
            | Cmd::Unit { .. }
    )
}

/// The ops that change the registry (register, defineTable, cron, migration, index, searchIndex,
/// vectorIndex, httpRoute, and the `unit` marker of a deploy with components): they are only
/// valid while loading the scene.
pub fn is_declaration(cmd: &Cmd) -> bool {
    is_local(cmd) && !matches!(cmd, Cmd::NewId | Cmd::IdentityUsed)
}

pub fn run_local(session: &mut Session, cmd: Cmd) -> Result<Value, Fail> {
    // Declarations build the registry while the scene loads. A query or mutation does not declare: even
    // if a handler reached an unwrapped op, it cannot change the registry for every tenant.
    if session.mode != Mode::Register && is_declaration(&cmd) {
        return Err(Fail::User(
            "declarations are only valid when loading the scene".into(),
        ));
    }
    match cmd {
        Cmd::IdentityUsed => {
            session.identity_used = true;
            Ok(Value::Null)
        }
        Cmd::NewId => {
            require_mutation(session)?;
            Ok(Value::String(ulid::Ulid::new().to_string()))
        }
        Cmd::Register {
            kind,
            name,
            args,
            returns,
            access,
            http,
        } => {
            register_in(&session.registry, &kind, name, &args, returns.as_ref(), access.as_ref(), http)
                .map_err(Fail::User)?;
            Ok(Value::Null)
        }
        Cmd::DefineTable {
            table,
            fields,
            strict,
            protected,
        } => {
            define_table_in(&session.registry, table, &fields, strict, protected).map_err(Fail::User)?;
            Ok(Value::Null)
        }
        Cmd::Cron {
            name,
            schedule,
            func,
            args,
        } => {
            declare_cron_in(&session.registry, name, schedule, func, args).map_err(Fail::User)?;
            Ok(Value::Null)
        }
        Cmd::Migration { name, table, batch } => {
            session
                .registry
                .lock()
                .map_err(|_| Fail::Internal("registry lock poisoned".into()))?
                .declare_migration(name, table, batch)
                .map_err(Fail::User)?;
            Ok(Value::Null)
        }
        Cmd::Index {
            table,
            name,
            fields,
        } => {
            crate::indexes::validate_decl(&table, &name, &fields).map_err(Fail::User)?;
            session
                .registry
                .lock()
                .map_err(|_| Fail::Internal("registry lock poisoned".into()))?
                .declare_index(table, name, fields)
                .map_err(Fail::User)?;
            Ok(Value::Null)
        }
        Cmd::HttpRoute {
            method,
            path,
            prefix,
        } => {
            session
                .registry
                .lock()
                .map_err(|_| Fail::Internal("registry lock poisoned".into()))?
                .declare_route(method, path, prefix)
                .map_err(Fail::User)?;
            Ok(Value::Null)
        }
        Cmd::SearchIndex {
            table,
            field,
            language,
            filter_fields,
        } => {
            session
                .registry
                .lock()
                .map_err(|_| Fail::Internal("registry lock poisoned".into()))?
                .declare_search(table, field, language, filter_fields)
                .map_err(Fail::User)?;
            Ok(Value::Null)
        }
        Cmd::VectorIndex {
            table,
            field,
            dimension,
            filter_fields,
            kind,
        } => {
            session
                .registry
                .lock()
                .map_err(|_| Fail::Internal("registry lock poisoned".into()))?
                .declare_vector(table, field, dimension, filter_fields, kind)
                .map_err(Fail::User)?;
            Ok(Value::Null)
        }
        Cmd::Unit { name } => {
            session
                .registry
                .lock()
                .map_err(|_| Fail::Internal("registry lock poisoned".into()))?
                .set_unit(name);
            Ok(Value::Null)
        }
        _ => Err(Fail::Internal("not a local op".into())),
    }
}

pub fn register_in(
    registry: &Arc<std::sync::Mutex<Registry>>,
    kind: &str,
    name: String,
    args: &Value,
    returns: Option<&Value>,
    access: Option<&Value>,
    http: bool,
) -> Result<(), String> {
    let (kind, internal) =
        registry::parse_kind(kind).ok_or_else(|| format!("unknown kind: {kind}"))?;
    // The route marker only fits an internal action: a route reads its `access` differently.
    if http && !(kind == registry::Kind::Action && internal) {
        return Err(format!("{name}: an httpAction is an internal action"));
    }
    // A route (`http`) is named `http:<METHOD> <path>`, and that prefix belongs to routes only: the
    // marker and the name always go together, wherever the registration comes from.
    if http != name.starts_with("http:") {
        return Err(if http {
            format!("{name}: an httpAction is registered as `http:<METHOD> <path>`")
        } else {
            format!("the name \"{name}\" starts with \"http:\", which is reserved for httpAction")
        });
    }
    let args = registry::parse_args_schema(args)?;
    let returns = returns.map(registry::parse_validator).transpose()?;
    // An invalid declaration is an error in both `warn` and `enforce`; a missing one depends on the mode
    // (`access::apply`, when loading finishes).
    let access = access
        .map(|raw| crate::access::parse(raw).map_err(|err| format!("{name}: {err}")))
        .transpose()?;
    if let Some(access) = &access {
        crate::access::validate(&name, access, internal, http, &args)?;
    }
    let mut reg = registry
        .lock()
        .map_err(|_| "registry lock poisoned".to_string())?;
    // A name another unit already registered: dropped here, and the load fails with the clash
    // (`components::check_registry`). Within one unit the rules below stay as they were.
    if !reg.claim_func(&name) {
        return Ok(());
    }
    // The scene is evaluated on every call: the same name comes back unchanged. With a different kind it is a clash.
    if let Some(old) = reg.get(&name)
        && (old.kind != kind || old.internal != internal || old.http != http)
    {
        return Err(format!(
            "the function {name} was declared twice with a different kind"
        ));
    }
    if let Some(old) = reg.get(&name)
        && old.access != access
    {
        return Err(format!(
            "the function {name} was declared twice with a different access"
        ));
    }
    reg.insert(
        name,
        registry::Func {
            kind,
            args,
            returns,
            internal,
            http,
            access,
            tier: registry::Tier::Strict,
        },
    );
    Ok(())
}

/// `vitral import`: writes documents along the same path as a mutation (schema,
/// indexes, search) in the import transaction.
fn fail_text(f: Fail) -> String {
    match f {
        Fail::User(m) | Fail::Internal(m) => m,
        Fail::Retry => "reintentar".into(),
    }
}

/// Batched `--replace`: deletes up to `limit` documents from the table (and the tenant), by id
/// after `after`. Returns the last deleted id, or `None` if nothing is left.
pub async fn import_delete_batch(
    tx: &mut Transaction<'_, Postgres>,
    session: &mut Session,
    table: &str,
    tenant: Option<&str>,
    after: &str,
    limit: i64,
) -> Result<Option<String>, String> {
    reject_reserved(table).map_err(fail_text)?;
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM documents WHERE table_name = $1 AND ($2::text IS NULL OR tenant_id = $2) \
         AND id > $3 ORDER BY id LIMIT $4",
    )
    .bind(table)
    .bind(tenant)
    .bind(after)
    .bind(limit)
    .fetch_all(&mut **tx)
    .await
    .map_err(|err| map_sql(session, err))
    .map_err(fail_text)?;
    let last = ids.last().cloned();
    for id in ids {
        delete_doc(tx, session, table.to_string(), id, tenant.map(str::to_string))
            .await
            .map_err(fail_text)?;
    }
    Ok(last)
}

/// One import batch: each document goes in along the `insert` path.
pub async fn import_insert_batch(
    tx: &mut Transaction<'_, Postgres>,
    session: &mut Session,
    table: &str,
    docs: Vec<Value>,
) -> Result<(), String> {
    reject_reserved(table).map_err(fail_text)?;
    for doc in docs {
        let id = doc
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_string();
        insert_doc(tx, session, table.to_string(), doc)
            .await
            .map_err(|f| format!("{table}/{id}: {}", fail_text(f)))?;
    }
    Ok(())
}

pub fn declare_cron_in(
    registry: &Arc<std::sync::Mutex<Registry>>,
    name: String,
    schedule: Value,
    func: String,
    args: Value,
) -> Result<(), String> {
    let parsed = crate::crons::Schedule::parse(&schedule)?;
    registry
        .lock()
        .map_err(|_| "registry lock poisoned".to_string())?
        .declare_cron(crate::crons::CronDecl {
            name,
            schedule: parsed,
            schedule_json: schedule,
            func,
            args,
        })
}

pub fn define_table_in(
    registry: &Arc<std::sync::Mutex<Registry>>,
    table: String,
    fields: &Value,
    strict: bool,
    protected: bool,
) -> Result<(), String> {
    let fields = registry::parse_args_schema(fields)?;
    registry
        .lock()
        .map_err(|_| "registry lock poisoned".to_string())?
        .define_table(table, registry::TableSchema { fields, strict, protected })
}

/// With `defineTable`, the final document is validated before it is written.
fn check_schema(session: &Session, table: &str, doc: &Value) -> Result<(), Fail> {
    let registry = session
        .registry
        .lock()
        .map_err(|_| Fail::Internal("registry lock poisoned".into()))?;
    match registry.table(table) {
        Some(schema) => registry::validate_doc(table, schema, doc).map_err(Fail::User),
        None => Ok(()),
    }
}

/// The `_auth` area is not a document table. The error is the name, before
/// "a query cannot write" or "field without an index".
fn reject_reserved(table: &str) -> Result<(), Fail> {
    if crate::auth_area::is_reserved_document_table(table) {
        Err(Fail::User(crate::auth_area::reserved_message(table)))
    } else {
        Ok(())
    }
}

fn reject_reserved_op(table: &str) -> Result<(), OpErr> {
    // `reject_reserved` only returns `Fail::User`. `op_of_fail` maps it.
    reject_reserved(table).map_err(op_of_fail)
}

pub(crate) fn require_mutation(session: &Session) -> Result<(), Fail> {
    if session.mode != Mode::Mutation {
        return Err(Fail::User(
            "a query cannot write or read the clock".into(),
        ));
    }
    Ok(())
}

pub(crate) fn map_sql(session: &mut Session, err: sqlx::Error) -> Fail {
    if let sqlx::Error::Database(db) = &err {
        let state = db.code().map(|code| code.to_string()).unwrap_or_default();
        session.last_sqlstate = Some(state.clone());
        if state == "40001" || state == "40P01" {
            session.force_retry = true;
            return Fail::Retry;
        }
        return Fail::Internal(db.message().to_string());
    }
    Fail::Internal(err.to_string())
}

async fn get_doc(
    tx: &mut Transaction<'_, Postgres>,
    session: &mut Session,
    table: String,
    id: String,
    tenant: Option<String>,
) -> Result<Value, Fail> {
    reject_reserved(&table)?;
    let row = sqlx::query_as::<_, DocRow>(
        "SELECT id, tenant_id, data, version FROM documents WHERE table_name = $1 AND id = $2",
    )
    .bind(&table)
    .bind(&id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|err| map_sql(session, err))?;
    // A document's tenant does not change (`patch` does not allow it): if it exists, only a commit from its
    // tenant touches it. If it does not exist and a tenant was requested, all that matters is that it shows up in that one.
    let tenant_hint = row
        .as_ref()
        .map(|r| r.tenant_id.clone())
        .or_else(|| tenant.clone());
    session.read(Read::Point { table, id, tenant: None }, tenant_hint.as_deref());
    Ok(row
        .filter(|row| in_tenant(&tenant, &row.tenant_id))
        .map(|row| row.data)
        .unwrap_or(Value::Null))
}

/// With no requested `tenantId` everything passes; with one, only that tenant's document.
pub(crate) fn in_tenant(wanted: &Option<String>, actual: &str) -> bool {
    wanted.as_deref().is_none_or(|t| t == actual)
}

fn tenant_only(equals: &Map<String, Value>) -> Option<&str> {
    if equals.len() != 1 {
        return None;
    }
    equals.get("tenantId").and_then(Value::as_str)
}

fn tenant_page_limit(take: Option<i64>) -> Option<i64> {
    match take {
        // A negative take does not trim today: `n as usize` overflows and truncate does not shorten.
        Some(n) if n < 0 => None,
        Some(n) => Some(n),
        None => Some(LIST_CAP as i64 + 1),
    }
}

async fn fetch_tenant_page(
    tx: &mut Transaction<'_, Postgres>,
    table: &str,
    tenant: &str,
    desc: bool,
    limit: Option<i64>,
) -> Result<Vec<DocRow>, sqlx::Error> {
    match (desc, limit) {
        (false, Some(limit)) => {
            sqlx::query_as::<_, DocRow>(
                "SELECT id, tenant_id, data, version FROM documents \
                 WHERE table_name = $1 AND tenant_id = $2 ORDER BY id ASC LIMIT $3",
            )
            .bind(table)
            .bind(tenant)
            .bind(limit)
            .fetch_all(&mut **tx)
            .await
        }
        (true, Some(limit)) => {
            sqlx::query_as::<_, DocRow>(
                "SELECT id, tenant_id, data, version FROM documents \
                 WHERE table_name = $1 AND tenant_id = $2 ORDER BY id DESC LIMIT $3",
            )
            .bind(table)
            .bind(tenant)
            .bind(limit)
            .fetch_all(&mut **tx)
            .await
        }
        (false, None) => {
            sqlx::query_as::<_, DocRow>(
                "SELECT id, tenant_id, data, version FROM documents \
                 WHERE table_name = $1 AND tenant_id = $2 ORDER BY id ASC",
            )
            .bind(table)
            .bind(tenant)
            .fetch_all(&mut **tx)
            .await
        }
        (true, None) => {
            sqlx::query_as::<_, DocRow>(
                "SELECT id, tenant_id, data, version FROM documents \
                 WHERE table_name = $1 AND tenant_id = $2 ORDER BY id DESC",
            )
            .bind(table)
            .bind(tenant)
            .fetch_all(&mut **tx)
            .await
        }
    }
}

fn finish_list(
    session: &mut Session,
    table: String,
    equals: Map<String, Value>,
    take: Option<i64>,
    mut matched: Vec<Value>,
) -> Result<Value, Fail> {
    if take.is_none() && matched.len() > LIST_CAP {
        return Err(Fail::User(format!(
            "the query exceeds {LIST_CAP} documents; use take"
        )));
    }
    if let Some(n) = take {
        matched.truncate(n as usize);
    }
    session.reads.push(Read::Equality {
        table: table.clone(),
        equals,
    });
    for doc in &matched {
        if let Some(id) = doc.get("id").and_then(Value::as_str) {
            let tenant = doc.get("tenantId").and_then(Value::as_str);
            session.read(
                Read::Point {
                    table: table.clone(),
                    id: id.to_string(),
                    tenant: None,
                },
                tenant,
            );
        }
    }
    Ok(Value::Array(matched))
}

async fn list_docs(
    tx: &mut Transaction<'_, Postgres>,
    session: &mut Session,
    table: String,
    equals: Map<String, Value>,
    order: String,
    take: Option<i64>,
) -> Result<Value, Fail> {
    reject_reserved(&table)?;
    if equals.is_empty() {
        return Err(Fail::User("a query without where is forbidden".into()));
    }
    // insert and patch write the same string to the column and to data.tenantId.
    if let Some(tenant) = tenant_only(&equals) {
        let rows = fetch_tenant_page(tx, &table, tenant, order == "desc", tenant_page_limit(take))
            .await
            .map_err(|err| map_sql(session, err))?;
        let matched = rows.into_iter().map(|row| row.data).collect();
        return finish_list(session, table, equals, take, matched);
    }
    let tenant = equals
        .get("tenantId")
        .and_then(Value::as_str)
        .map(str::to_string);
    // It walks id pages and stops as soon as it has what it will return (or the cap of
    // 5000 + 1 for the error). It used to fetch every row of the tenant, or of the whole table if
    // the `where` had no `tenantId`, and filter in memory.
    let want = tenant_page_limit(take).map(|n| n as usize);
    let pushed = pushdown_filter(&equals);
    let desc = order == "desc";
    let mut matched: Vec<Value> = Vec::new();
    let mut after: Option<String> = None;
    loop {
        if want.is_some_and(|n| matched.len() >= n) {
            break;
        }
        let rows = scan_page(tx, &table, tenant.as_deref(), &pushed, desc, after.as_deref())
            .await
            .map_err(|err| map_sql(session, err))?;
        let full = rows.len() as i64 == LIST_SCAN_PAGE;
        after = rows.last().map(|row| row.id.clone());
        // `anno::json_eq` still decides: the SQL filter only drops rows that would not
        // pass anyway (see `pushdown_filter`).
        for row in rows {
            let keep = equals.iter().all(|(key, expected)| {
                row.data
                    .get(key)
                    .map(|got| anno::json_eq(got, expected))
                    .unwrap_or(false)
            });
            if keep {
                matched.push(row.data);
                if want.is_some_and(|n| matched.len() >= n) {
                    break;
                }
            }
        }
        if !full {
            break;
        }
    }
    finish_list(session, table, equals, take, matched)
}

/// Rows per round of the `list_docs` scan.
const LIST_SCAN_PAGE: i64 = 1000;

/// The part of the `where` that Postgres can check with `data @> …` without losing rows that
/// `anno::json_eq` would accept. `cmd.rs` only lets strings, numbers and booleans into the `where`.
/// Strings and booleans: if `json_eq` says they are equal, the jsonb contains them too. Top-level
/// numbers are left out: `json_eq` compares them as f64, and two different large integers
/// can come out equal there and different in jsonb. Nothing with `\0` goes in either: jsonb does not
/// accept it and Postgres would fail instead of finding nothing. There is no GIN index on `data`: the
/// filter is applied while scanning by id, it does not search an index.
fn pushdown_filter(equals: &Map<String, Value>) -> Option<Value> {
    let pushed: Map<String, Value> = equals
        .iter()
        .filter(|(key, value)| {
            key.as_str() != "tenantId"
                && !value.is_number()
                && !key.contains('\0')
                && !value.as_str().is_some_and(|text| text.contains('\0'))
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    (!pushed.is_empty()).then_some(Value::Object(pushed))
}

/// A page of candidates in id order, after `after`.
async fn scan_page(
    tx: &mut Transaction<'_, Postgres>,
    table: &str,
    tenant: Option<&str>,
    pushed: &Option<Value>,
    desc: bool,
    after: Option<&str>,
) -> Result<Vec<DocRow>, sqlx::Error> {
    let (cmp, dir) = if desc { ("<", "DESC") } else { (">", "ASC") };
    // Only the conditions that apply go in: with `$n IS NULL OR …` a generic plan stops using
    // the tenant index.
    let mut sql =
        String::from("SELECT id, tenant_id, data, version FROM documents WHERE table_name = $1");
    let mut n = 1;
    if tenant.is_some() {
        n += 1;
        sql.push_str(&format!(" AND tenant_id = ${n}"));
    }
    if pushed.is_some() {
        n += 1;
        sql.push_str(&format!(" AND data @> ${n}::jsonb"));
    }
    if after.is_some() {
        n += 1;
        sql.push_str(&format!(" AND id {cmp} ${n}"));
    }
    n += 1;
    sql.push_str(&format!(" ORDER BY id {dir} LIMIT ${n}"));
    let mut query = sqlx::query_as::<_, DocRow>(&sql).bind(table);
    if let Some(tenant) = tenant {
        query = query.bind(tenant);
    }
    if let Some(pushed) = pushed {
        query = query.bind(sqlx::types::Json(pushed));
    }
    if let Some(after) = after {
        query = query.bind(after);
    }
    query.bind(LIST_SCAN_PAGE).fetch_all(&mut **tx).await
}

/// Result of a direct write: the id and the resulting version (for a delete, the version it had).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Applied {
    pub id: String,
    pub version: i64,
}

/// Error from a direct op. The scene still sees `Fail`; the direct batch distinguishes version,
/// immutable fields and schema so it can map them without reading the text.
#[derive(Debug)]
pub(crate) enum OpErr {
    VersionConflict { current: i64 },
    Immutable(&'static str),
    Schema(String),
    User(String),
    /// The id already exists. The scene still sees it as `already exists`.
    AlreadyExists,
    /// There is no row. The scene still sees it as `does not exist`.
    NotFound,
    /// `statement_timeout` or `lock_timeout`. No Postgres text.
    Timeout,
    Internal(String),
    Retry,
}

fn fail_of(err: OpErr) -> Fail {
    match err {
        OpErr::User(message) | OpErr::Schema(message) => Fail::User(message),
        OpErr::Immutable(field) => Fail::User(format!("{field} cannot be changed")),
        OpErr::VersionConflict { current } => {
            Fail::User(format!("the document changed (version {current})"))
        }
        OpErr::AlreadyExists => Fail::User("already exists".into()),
        OpErr::NotFound => Fail::User("does not exist".into()),
        OpErr::Timeout => Fail::Internal("the query took too long".into()),
        OpErr::Internal(message) => Fail::Internal(message),
        OpErr::Retry => Fail::Retry,
    }
}

/// Keeps the SQLSTATE of a write. Does not keep the Postgres message.
fn op_of_sql(session: &mut Session, err: sqlx::Error) -> OpErr {
    if let sqlx::Error::Database(db) = &err {
        let state = db.code().map(|code| code.to_string()).unwrap_or_default();
        if state == "40001" || state == "40P01" {
            session.force_retry = true;
            return OpErr::Retry;
        }
        if state == "23505" {
            return OpErr::AlreadyExists;
        }
        if state == "57014" || state == "55P03" {
            return OpErr::Timeout;
        }
        eprintln!("data browser: sqlstate {state}");
        return OpErr::Internal("database error".into());
    }
    eprintln!("data browser: database error");
    OpErr::Internal("database error".into())
}

fn op_of_fail(err: Fail) -> OpErr {
    match err {
        Fail::User(message) => OpErr::User(message),
        Fail::Internal(message) => OpErr::Internal(message),
        Fail::Retry => OpErr::Retry,
    }
}

fn schema_of(err: Fail) -> OpErr {
    match err {
        Fail::User(message) => OpErr::Schema(message),
        other => op_of_fail(other),
    }
}

fn check_expected(expected: Option<i64>, current: i64) -> Result<(), OpErr> {
    if let Some(expected) = expected
        && expected != current
    {
        return Err(OpErr::VersionConflict { current });
    }
    Ok(())
}

/// `set` is merged like `ctx.db.patch`: `id` is ignored and a different `tenantId` is rejected. `unset`
/// removes the key (an optional field stops being present). If the same field comes in both, `unset`
/// wins. `id` and `tenantId` are never removed.
pub(crate) fn merge_patch(
    id: &str,
    tenant: &str,
    data: &mut Map<String, Value>,
    set: Map<String, Value>,
    unset: &[String],
) -> Result<(), OpErr> {
    if let Some(next) = set.get("tenantId")
        && next.as_str() != Some(tenant)
    {
        return Err(OpErr::User("patch does not change tenantId".into()));
    }
    for (key, value) in set {
        if key == "id" {
            continue;
        }
        data.insert(key, value);
    }
    for key in unset {
        match key.as_str() {
            "id" => return Err(OpErr::Immutable("id")),
            "tenantId" => return Err(OpErr::Immutable("tenantId")),
            _ => {
                data.remove(key);
            }
        }
    }
    data.insert("id".into(), Value::String(id.to_string()));
    data.insert("tenantId".into(), Value::String(tenant.to_string()));
    Ok(())
}

/// Document for `replace`: if it carries `id` or `tenantId`, they must be the row's. If it does not
/// carry them, the row's are kept. The rest of the object replaces the document.
pub(crate) fn prepare_replace(id: &str, tenant: &str, document: Value) -> Result<Value, OpErr> {
    let document = anno::normalize(document);
    let mut obj = document
        .as_object()
        .cloned()
        .ok_or_else(|| OpErr::User("the document is not an object".into()))?;
    if let Some(next) = obj.get("id")
        && next.as_str() != Some(id)
    {
        return Err(OpErr::Immutable("id"));
    }
    if let Some(next) = obj.get("tenantId")
        && next.as_str() != Some(tenant)
    {
        return Err(OpErr::Immutable("tenantId"));
    }
    obj.insert("id".into(), Value::String(id.to_string()));
    obj.insert("tenantId".into(), Value::String(tenant.to_string()));
    Ok(Value::Object(obj))
}

/// Size cap. On an insert, storage is always checked. On a patch or replace with
/// storage full, whatever shrinks or stays the same passes and whatever grows does not.
fn guard_size(
    session: &mut Session,
    tenant: &str,
    before: Option<&Value>,
    after: &Value,
) -> Result<(), OpErr> {
    crate::quota::document_check(tenant, after).map_err(OpErr::User)?;
    let over = match before {
        None => true,
        Some(before) => {
            crate::quota::storage_full(tenant)
                && crate::quota::json_size(after) > crate::quota::json_size(before)
        }
    };
    if over
        && let Err(limited) = crate::quota::storage_check(tenant)
    {
        let message = limited.message.clone();
        session.limited = Some(limited);
        return Err(OpErr::User(message));
    }
    Ok(())
}

async fn lock_doc(
    tx: &mut Transaction<'_, Postgres>,
    session: &mut Session,
    table: &str,
    id: &str,
) -> Result<Option<DocRow>, OpErr> {
    sqlx::query_as::<_, DocRow>(
        "SELECT id, tenant_id, data, version FROM documents \
         WHERE table_name = $1 AND id = $2 FOR UPDATE",
    )
    .bind(table)
    .bind(id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|err| op_of_sql(session, err))
}

/// Writes the already-built document: schema, quota, `version + 1`, indexes, search, vectors and the
/// same annotation as `patch`.
async fn write_existing(
    tx: &mut Transaction<'_, Postgres>,
    session: &mut Session,
    table: &str,
    id: &str,
    tenant: &str,
    before: Value,
    after: Value,
) -> Result<i64, OpErr> {
    check_schema(session, table, &after).map_err(schema_of)?;
    guard_size(session, tenant, Some(&before), &after)?;
    let version: i64 = sqlx::query_scalar(
        "UPDATE documents SET data = $3, tenant_id = $4, version = version + 1 \
         WHERE table_name = $1 AND id = $2 RETURNING version",
    )
    .bind(table)
    .bind(id)
    .bind(sqlx::types::Json(&after))
    .bind(tenant)
    .fetch_one(&mut **tx)
    .await
    .map_err(|err| op_of_sql(session, err))?;
    search::sync_document(tx, session, table, id, tenant, Some(&before), Some(&after))
        .await
        .map_err(op_of_fail)?;
    anno::record_change(
        &mut session.changes,
        table,
        id,
        tenant,
        Some(before),
        Some(after),
    );
    Ok(version)
}

async fn insert_doc(
    tx: &mut Transaction<'_, Postgres>,
    session: &mut Session,
    table: String,
    doc: Value,
) -> Result<Value, Fail> {
    insert_in(tx, session, &table, doc)
        .await
        .map(|_| Value::Null)
        .map_err(fail_of)
}

pub(crate) async fn insert_in(
    tx: &mut Transaction<'_, Postgres>,
    session: &mut Session,
    table: &str,
    doc: Value,
) -> Result<Applied, OpErr> {
    reject_reserved_op(table)?;
    require_mutation(session).map_err(op_of_fail)?;
    let doc = anno::normalize(doc);
    let obj = doc
        .as_object()
        .ok_or_else(|| OpErr::User("the document is not an object".into()))?;
    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| OpErr::User("the document has no id".into()))?
        .to_string();
    let tenant = obj
        .get("tenantId")
        .and_then(Value::as_str)
        .ok_or_else(|| OpErr::User("the document has no tenantId".into()))?
        .to_string();
    if lock_doc(tx, session, table, &id).await?.is_some() {
        return Err(OpErr::AlreadyExists);
    }
    check_schema(session, table, &doc).map_err(schema_of)?;
    guard_size(session, &tenant, None, &doc)?;
    let version: i64 = sqlx::query_scalar(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) \
         VALUES ($1, $2, $3, $4, 1) RETURNING version",
    )
    .bind(table)
    .bind(&id)
    .bind(&tenant)
    .bind(sqlx::types::Json(&doc))
    .fetch_one(&mut **tx)
    .await
    .map_err(|err| op_of_sql(session, err))?;
    search::sync_document(tx, session, table, &id, &tenant, None, Some(&doc))
        .await
        .map_err(op_of_fail)?;
    anno::record_change(&mut session.changes, table, &id, &tenant, None, Some(doc));
    Ok(Applied { id, version })
}

async fn patch_doc(
    tx: &mut Transaction<'_, Postgres>,
    session: &mut Session,
    table: String,
    id: String,
    fields: Value,
    tenant: Option<String>,
) -> Result<Value, Fail> {
    // The scene does not remove fields or send `expectedVersion`. That belongs to the direct batch.
    patch_in(tx, session, &table, &id, fields, tenant, &[], None)
        .await
        .map(|_| Value::Null)
        .map_err(fail_of)
}

pub(crate) async fn patch_in(
    tx: &mut Transaction<'_, Postgres>,
    session: &mut Session,
    table: &str,
    id: &str,
    fields: Value,
    tenant: Option<String>,
    unset: &[String],
    expected_version: Option<i64>,
) -> Result<Applied, OpErr> {
    reject_reserved_op(table)?;
    require_mutation(session).map_err(op_of_fail)?;
    let fields = anno::normalize(fields);
    let set = fields
        .as_object()
        .cloned()
        .ok_or_else(|| OpErr::User("patch without an object".into()))?;
    let Some(row) = lock_doc(tx, session, table, id)
        .await?
        .filter(|row| in_tenant(&tenant, &row.tenant_id))
    else {
        return Err(OpErr::NotFound);
    };
    check_expected(expected_version, row.version)?;
    // A different `tenantId` is rejected before looking at the stored json, like the scene's patch.
    if let Some(next) = set.get("tenantId")
        && next.as_str() != Some(row.tenant_id.as_str())
    {
        return Err(OpErr::User("patch does not change tenantId".into()));
    }
    let mut data = row
        .data
        .as_object()
        .cloned()
        .ok_or_else(|| OpErr::User("invalid document".into()))?;
    merge_patch(id, &row.tenant_id, &mut data, set, unset)?;
    let tenant_id = row.tenant_id.clone();
    let version = write_existing(
        tx,
        session,
        table,
        id,
        &tenant_id,
        row.data,
        Value::Object(data),
    )
    .await?;
    Ok(Applied {
        id: id.to_string(),
        version,
    })
}

/// Replaces the whole document under `FOR UPDATE`. Same validation, quota, indexes, search,
/// vectors and annotation as `patch`. `id` and `tenantId` do not change. The version goes up.
pub(crate) async fn replace_doc(
    tx: &mut Transaction<'_, Postgres>,
    session: &mut Session,
    table: &str,
    id: &str,
    document: Value,
    expected_version: Option<i64>,
) -> Result<Applied, OpErr> {
    reject_reserved_op(table)?;
    require_mutation(session).map_err(op_of_fail)?;
    let Some(row) = lock_doc(tx, session, table, id).await? else {
        return Err(OpErr::NotFound);
    };
    check_expected(expected_version, row.version)?;
    let after = prepare_replace(id, &row.tenant_id, document)?;
    let tenant_id = row.tenant_id.clone();
    let version = write_existing(tx, session, table, id, &tenant_id, row.data, after).await?;
    Ok(Applied {
        id: id.to_string(),
        version,
    })
}

async fn delete_doc(
    tx: &mut Transaction<'_, Postgres>,
    session: &mut Session,
    table: String,
    id: String,
    tenant: Option<String>,
) -> Result<Value, Fail> {
    delete_in(tx, session, &table, &id, tenant, None)
        .await
        .map(|_| Value::Null)
        .map_err(fail_of)
}

pub(crate) async fn delete_in(
    tx: &mut Transaction<'_, Postgres>,
    session: &mut Session,
    table: &str,
    id: &str,
    tenant: Option<String>,
    expected_version: Option<i64>,
) -> Result<Applied, OpErr> {
    reject_reserved_op(table)?;
    require_mutation(session).map_err(op_of_fail)?;
    let Some(row) = lock_doc(tx, session, table, id)
        .await?
        .filter(|row| in_tenant(&tenant, &row.tenant_id))
    else {
        return Err(OpErr::NotFound);
    };
    check_expected(expected_version, row.version)?;
    let version = row.version;
    let tenant_id = row.tenant_id.clone();
    sqlx::query("DELETE FROM documents WHERE table_name = $1 AND id = $2")
        .bind(table)
        .bind(id)
        .execute(&mut **tx)
        .await
        .map_err(|err| op_of_sql(session, err))?;
    search::sync_document(tx, session, table, id, &tenant_id, Some(&row.data), None)
        .await
        .map_err(op_of_fail)?;
    anno::record_change(
        &mut session.changes,
        table,
        id,
        &tenant_id,
        Some(row.data),
        None,
    );
    Ok(Applied {
        id: id.to_string(),
        version,
    })
}

async fn schedule(
    tx: &mut Transaction<'_, Postgres>,
    session: &mut Session,
    at_ms: i64,
    name: String,
    args: Value,
    idempotency_key: Option<String>,
) -> Result<Value, Fail> {
    require_mutation(session)?;
    let func = session
        .registry
        .lock()
        .map_err(|_| Fail::Internal("registry lock poisoned".into()))?
        .get(&name)
        .cloned()
        .ok_or_else(|| Fail::User(format!("function not registered: {name}")))?;
    // A route (`http:…`) runs as `system`: its gate lets it through, and it makes no sense without a
    // request. Schedule the mutation or action the route calls, not the route.
    if func.http {
        return Err(Fail::User(format!(
            "{name} is an httpAction: it cannot be scheduled; schedule the function it calls"
        )));
    }
    let key = match func.kind {
        Kind::Action => Some(
            idempotency_key.ok_or_else(|| Fail::User("an action requires idempotencyKey".into()))?,
        ),
        Kind::Mutation => None,
        Kind::Query => return Err(Fail::User("a query cannot be scheduled".into())),
    };
    // `cron:` belongs to cron slots: a scene cannot bring them forward or mask them.
    if key
        .as_deref()
        .is_some_and(|k| k.starts_with(crate::crons::KEY_PREFIX))
    {
        return Err(Fail::User(
            "idempotencyKey cannot start with \"cron:\"".into(),
        ));
    }
    registry::validate_args(&func.args, &args).map_err(Fail::User)?;
    // The job's tenant: the `tenantId` in its arguments (or `(no tenant)`), the same one its
    // queue is counted under and its `fetch` calls are limited by when it runs.
    let tenant = crate::tenants::tenant_of(&args, None).to_string();
    let pending = session.scheduled.iter().filter(|t| **t == tenant).count() as u64;
    if let Err(limited) = crate::quota::job_check(&crate::tenants::usage(&tenant), &tenant, pending) {
        let message = limited.message.clone();
        session.limited = Some(limited);
        return Err(Fail::User(message));
    }
    let id = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO jobs (id, name, args, idempotency_key, run_at, status, attempts) \
         VALUES ($1, $2, $3, $4, to_timestamp($5::double precision / 1000.0), 'pending', 0)",
    )
    .bind(id)
    .bind(&name)
    .bind(sqlx::types::Json(&args))
    .bind(key)
    .bind(at_ms as f64)
    .execute(&mut **tx)
    .await
    .map_err(|err| map_sql(session, err))?;
    session.scheduled.push(tenant);
    Ok(Value::Null)
}

pub fn changes_from(value: &Value) -> Result<Vec<Change>, ()> {
    serde_json::from_value(value.clone()).map_err(|_| ())
}

#[cfg(test)]
mod tests {
    #[test]
    fn split_sql_ignores_semicolons_in_line_comments() {
        let sql = "-- a; b\ncreate table t (a int); -- c; d\ncreate table u (b int);";
        let parts: Vec<&str> = super::split_sql(sql).into_iter().map(str::trim).filter(|p| !p.is_empty()).collect();
        assert_eq!(parts.len(), 2, "{parts:?}");
        assert!(parts[0].ends_with("create table t (a int)"));
        assert!(parts[1].contains("create table u"));
    }

    use super::*;
    use serde_json::json;

    fn obj(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn patch_merges_and_unset_removes_field() {
        let mut data = obj(json!({
            "id": "a",
            "tenantId": "t",
            "title": "a",
            "body": "hello",
            "status": "open"
        }));
        merge_patch(
            "a",
            "t",
            &mut data,
            obj(json!({"status": "done"})),
            &["body".into(), "absent".into()],
        )
        .unwrap();
        assert_eq!(data.get("status").and_then(Value::as_str), Some("done"));
        assert!(!data.contains_key("body"));
        assert!(!data.contains_key("absent"));
        assert_eq!(data.get("id").and_then(Value::as_str), Some("a"));
        assert_eq!(data.get("tenantId").and_then(Value::as_str), Some("t"));
        assert_eq!(data.get("title").and_then(Value::as_str), Some("a"));
    }

    #[test]
    fn patch_ignores_id_and_rejects_other_tenant() {
        let mut data = obj(json!({"id": "a", "tenantId": "t", "title": "a"}));
        merge_patch("a", "t", &mut data, obj(json!({"id": "other", "title": "b"})), &[]).unwrap();
        assert_eq!(data.get("id").and_then(Value::as_str), Some("a"));
        assert_eq!(data.get("title").and_then(Value::as_str), Some("b"));

        let err = merge_patch("a", "t", &mut data, obj(json!({"tenantId": "other"})), &[]).unwrap_err();
        match err {
            OpErr::User(message) => assert_eq!(message, "patch does not change tenantId"),
            other => panic!("expected tenantId to be rejected, got {other:?}"),
        }
        assert_eq!(data.get("title").and_then(Value::as_str), Some("b"));
        merge_patch("a", "t", &mut data, obj(json!({"tenantId": "t"})), &[]).unwrap();
        assert_eq!(data.get("tenantId").and_then(Value::as_str), Some("t"));
    }

    #[test]
    fn unset_keeps_id_and_tenant_and_wins_over_set() {
        let mut data = obj(json!({"id": "a", "tenantId": "t", "body": "x"}));
        assert!(matches!(
            merge_patch("a", "t", &mut data, Map::new(), &["id".into()]),
            Err(OpErr::Immutable("id"))
        ));
        assert!(matches!(
            merge_patch("a", "t", &mut data, Map::new(), &["tenantId".into()]),
            Err(OpErr::Immutable("tenantId"))
        ));
        merge_patch("a", "t", &mut data, obj(json!({"body": "y"})), &["body".into()]).unwrap();
        assert!(!data.contains_key("body"));
        assert_eq!(data.get("id").and_then(Value::as_str), Some("a"));
    }

    #[test]
    fn replace_keeps_id_and_tenant_and_rejects_other() {
        let ok = prepare_replace("a", "t", json!({"title": "n", "status": "open"})).unwrap();
        assert_eq!(ok["id"], "a");
        assert_eq!(ok["tenantId"], "t");
        assert_eq!(ok["title"], "n");
        assert!(ok.get("body").is_none());

        let same = prepare_replace("a", "t", json!({"id": "a", "tenantId": "t", "title": "n"})).unwrap();
        assert_eq!(same["id"], "a");
        assert_eq!(same["tenantId"], "t");

        assert!(matches!(
            prepare_replace("a", "t", json!({"id": "b", "tenantId": "t"})),
            Err(OpErr::Immutable("id"))
        ));
        assert!(matches!(
            prepare_replace("a", "t", json!({"id": "a", "tenantId": "z"})),
            Err(OpErr::Immutable("tenantId"))
        ));
        assert!(matches!(
            prepare_replace("a", "t", json!(1)),
            Err(OpErr::User(_))
        ));
    }
}

#[cfg(test)]
mod pool_marker_tests {
    use super::*;

    const URL: &str = "postgres://u@127.0.0.1:1/d";

    fn name(ext_on: bool, explicit: Option<&str>) -> Option<String> {
        pool_options(URL, "s", explicit, ext_on)
            .unwrap()
            .get_application_name()
            .map(str::to_string)
    }

    #[test]
    fn engine_pools_carry_the_marker_only_when_the_capture_is_on() {
        assert_eq!(name(true, None).as_deref(), Some(crate::extwrites::ENGINE_APP));
        assert_eq!(name(false, None), None);
        // An explicit name (tests) wins over the marker.
        assert_eq!(name(true, Some("x")).as_deref(), Some("x"));
    }
}

#[cfg(test)]
mod read_tenant_tests {
    use super::*;

    #[test]
    fn session_read_records_the_tenant_hint_on_point_reads() {
        let mut session = Session::new(Mode::Query, 0, Arc::new(std::sync::Mutex::new(Registry::default())));
        session.read(Read::Point { table: "t".into(), id: "1".into(), tenant: None }, Some("A"));
        session.read(Read::Point { table: "t".into(), id: "2".into(), tenant: None }, None);
        assert!(matches!(&session.reads[0], Read::Point { tenant: Some(t), .. } if t == "A"));
        assert!(matches!(&session.reads[1], Read::Point { tenant: None, .. }));
        assert_eq!(session.read_tenants.get(&0).map(String::as_str), Some("A"));
    }
}
