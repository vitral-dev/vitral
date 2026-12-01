//! Read-only SQL access for outside tools (Metabase, Looker Studio, Power BI, an AI).
//!
//! - **Views.** One per table with `defineTable`, with a column per declared field, plus
//!   `_documents`, with every table and the whole document. They live in a separate schema:
//!   `vitral_read` if the engine uses `public`, or `<schema>_read` otherwise (tests). They do not exist until
//!   the first `vitral sql readers create`. From then on, each startup rebuilds them if the
//!   scenes changed, and if they did not change no schema statement is run.
//! - **Readers.** Postgres roles with LOGIN and only `SELECT` on those views. Each view filters
//!   by `sql_readers`: a role that is not there sees no rows, and one with `tenants` sees only its
//!   own. The views read `documents` with their owner's privileges (the engine role). The reader
//!   has no privilege on any engine table. `default_transaction_read_only` and
//!   `statement_timeout` are defaults: the real limit is the privileges and the watchdog
//!   (`sqlharden`).
//! - **Browser.** Exception to the outside-SQL rule (`docs/operations/sql-read.md` and `docs/operations/data-browser.md`): the `NOLOGIN` role `<base>_vitral_browser` has `USAGE`
//!   on the engine schema and `SELECT` only on `vitral_browser_keys` (`table_name`, `id`,
//!   `tenant_id`, `version`; no data columns). No other role. Cells come from the
//!   `vitral_read` views. The full row reads `version` from that view in the same statement.
//!   See `docs/operations/data-browser.md`.
//! - The password does not travel in SQL: the engine computes the SCRAM-SHA-256 verifier and Postgres
//!   stores that text as-is.
//!
//! Writes still go only through mutations. See `docs/operations/sql-read.md`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sqlx::{Connection as _, PgPool, Postgres, Transaction};

use crate::registry::{TableSchema, V};

/// The view with every table.
pub const ALL_VIEW: &str = "_documents";
/// The column with the whole document.
const DOC_COLUMN: &str = "_doc";
/// Advisory lock for the views and the readers: two startups, or a startup and the CLI, do not
/// step on each other.
pub(crate) const LOCK_KEY: i64 = 7_243_003;
/// A long reader query on a view blocks `DROP VIEW`. Wait this long, then move on without
/// touching anything.
const LOCK_TIMEOUT: &str = "5s";
/// Postgres silently truncates names that are too long.
const MAX_IDENT: usize = 63;
/// Bump this if the shape of the views changes: the fingerprint stops matching and they are rebuilt.
const VIEWS_VERSION: &str = "2";
pub const DEFAULT_CONNECTIONS: i32 = 5;
pub const MAX_CONNECTIONS: i32 = 100;
/// `statement_timeout` for a reader's sessions.
pub(crate) const READER_STATEMENT_TIMEOUT: &str = "30s";
const SCRAM_ITERATIONS: u32 = 4096;

/// Short name of the role the data browser uses for `SET ROLE`.
pub const BROWSER_SHORT_NAME: &str = "vitral_browser";
/// Keys view in the engine schema. It has no `security_barrier`: the page by `id`
/// comes from the `documents` index. Columns: `table_name`, `id`, `tenant_id`, `version`.
/// No data columns. Exception to the outside-SQL rule: the browser role has `SELECT`
/// only on this view, not on `documents`. The browser SQL does not name `documents`.
pub const BROWSER_KEYS_VIEW: &str = "vitral_browser_keys";

/// Schema of the views for the given engine schema.
pub fn read_schema(engine_schema: &str) -> String {
    if engine_schema == "public" {
        "vitral_read".into()
    } else {
        format!("{engine_schema}_read")
    }
}

/// Column type of a declared field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnType {
    Text,
    Numeric,
    Boolean,
    Jsonb,
}

/// Presentation hint from the validator. `system` does not come from `V`: the
/// `id`, `tenantId`, `table`, and `_doc` columns set it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VKind {
    String,
    Id,
    Number,
    Int64,
    Boolean,
    Literal,
    Union,
    Array,
    Object,
    Record,
    Any,
    Null,
    System,
}

/// Type, hint, and whether the value may be missing. Used by the data browser; it does not change the SQL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldMeta {
    pub column_type: ColumnType,
    pub kind: VKind,
    pub ref_table: Option<String>,
    pub optional: bool,
}

/// `column_type` remains the only source of the SQL type. This only adds the hint and
/// `optional`.
pub fn field_meta(v: &V) -> FieldMeta {
    match v {
        V::Optional(inner) => {
            let mut meta = field_meta(inner);
            meta.optional = true;
            meta
        }
        V::Union(members) => FieldMeta {
            column_type: column_type(v),
            kind: VKind::Union,
            ref_table: None,
            optional: members.iter().any(value_optional),
        },
        V::String => FieldMeta {
            column_type: column_type(v),
            kind: VKind::String,
            ref_table: None,
            optional: false,
        },
        V::Id(table) => FieldMeta {
            column_type: column_type(v),
            kind: VKind::Id,
            ref_table: Some(table.clone()),
            optional: false,
        },
        V::Number => FieldMeta {
            column_type: column_type(v),
            kind: VKind::Number,
            ref_table: None,
            optional: false,
        },
        V::Int64 => FieldMeta {
            column_type: column_type(v),
            kind: VKind::Int64,
            ref_table: None,
            optional: false,
        },
        V::Boolean => FieldMeta {
            column_type: column_type(v),
            kind: VKind::Boolean,
            ref_table: None,
            optional: false,
        },
        V::Literal(value) => FieldMeta {
            column_type: column_type(v),
            kind: VKind::Literal,
            ref_table: None,
            optional: value.is_null(),
        },
        V::Array(_) => FieldMeta {
            column_type: column_type(v),
            kind: VKind::Array,
            ref_table: None,
            optional: false,
        },
        V::Object(_) => FieldMeta {
            column_type: column_type(v),
            kind: VKind::Object,
            ref_table: None,
            optional: false,
        },
        V::Record(_) => FieldMeta {
            column_type: column_type(v),
            kind: VKind::Record,
            ref_table: None,
            optional: false,
        },
        V::Any => FieldMeta {
            column_type: column_type(v),
            kind: VKind::Any,
            ref_table: None,
            optional: false,
        },
        V::Null => FieldMeta {
            column_type: column_type(v),
            kind: VKind::Null,
            ref_table: None,
            optional: true,
        },
    }
}

fn value_optional(v: &V) -> bool {
    match v {
        V::Optional(_) | V::Null => true,
        V::Literal(value) if value.is_null() => true,
        V::Union(members) => members.iter().any(value_optional),
        _ => false,
    }
}

pub fn column_type(v: &V) -> ColumnType {
    match v {
        V::String | V::Id(_) => ColumnType::Text,
        V::Number | V::Int64 => ColumnType::Numeric,
        V::Boolean => ColumnType::Boolean,
        V::Literal(value) => match value {
            serde_json::Value::String(_) => ColumnType::Text,
            serde_json::Value::Number(_) => ColumnType::Numeric,
            serde_json::Value::Bool(_) => ColumnType::Boolean,
            _ => ColumnType::Jsonb,
        },
        V::Optional(inner) => column_type(inner),
        V::Union(members) => {
            // `null` does not change the type: the column already allows NULL.
            let mut found: Option<ColumnType> = None;
            for member in members {
                if matches!(member, V::Null | V::Literal(serde_json::Value::Null)) {
                    continue;
                }
                let t = column_type(member);
                match found {
                    None => found = Some(t),
                    Some(prev) if prev == t => {}
                    Some(_) => return ColumnType::Jsonb,
                }
            }
            found.unwrap_or(ColumnType::Jsonb)
        }
        V::Array(_) | V::Object(_) | V::Record(_) | V::Any | V::Null => ColumnType::Jsonb,
    }
}

pub fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

pub fn quote_literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// A name Postgres stores as-is: no NUL, and at most 63 bytes.
fn usable_ident(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_IDENT && !name.contains('\0')
}

/// A column expression. It never fails: a value of another type (a document written before
/// `defineTable` changed) comes out as NULL, instead of aborting the whole query.
fn column_expr(field: &str, t: ColumnType) -> String {
    let key = quote_literal(field);
    match t {
        ColumnType::Text => {
            format!("CASE WHEN jsonb_typeof(d.data -> {key}) = 'string' THEN d.data ->> {key} END")
        }
        ColumnType::Numeric => format!(
            "CASE WHEN jsonb_typeof(d.data -> {key}) = 'number' THEN (d.data ->> {key})::numeric END"
        ),
        ColumnType::Boolean => format!(
            "CASE WHEN jsonb_typeof(d.data -> {key}) = 'boolean' THEN (d.data -> {key})::boolean END"
        ),
        ColumnType::Jsonb => format!("d.data -> {key}"),
    }
}

/// The access filter of every view. The two subqueries do not depend on the row: Postgres
/// evaluates them once per query. A role that is not in `sql_readers` gets NULL from both and sees nothing.
fn access_filter(engine_schema: &str) -> String {
    let readers = format!("{}.sql_readers", quote_ident(engine_schema));
    format!(
        "((SELECT r.tenants IS NULL FROM {readers} r WHERE r.role_name = current_user::text) \
         OR d.tenant_id = ANY ((SELECT r.tenants FROM {readers} r WHERE r.role_name = current_user::text)::text[]))"
    )
}

/// `column_sql` is already quoted (`"table"`, `v."table"`, or `k.table_name`).
/// The prefix is [`crate::auth_area::RESERVED_PREFIX`]; each name in
/// [`crate::auth_area::exact_reserved_names`] is also excluded.
pub(crate) fn exclude_hidden_sql(column_sql: &str) -> String {
    let mut sql = format!(
        "NOT starts_with({column_sql}, {})",
        quote_literal(crate::auth_area::RESERVED_PREFIX)
    );
    for name in crate::auth_area::exact_reserved_names() {
        sql.push_str(" AND ");
        sql.push_str(column_sql);
        sql.push_str(" <> ");
        sql.push_str(&quote_literal(name));
    }
    sql
}

/// A view column, in the same order it appears in the `SELECT`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewColumn {
    pub name: String,
    pub column_type: ColumnType,
    pub kind: VKind,
    pub ref_table: Option<String>,
    pub optional: bool,
    pub system: bool,
}

fn system_column(name: &str, column_type: ColumnType) -> ViewColumn {
    ViewColumn {
        name: name.to_string(),
        column_type,
        kind: VKind::System,
        ref_table: None,
        optional: false,
        system: true,
    }
}

fn user_column(name: &str, meta: FieldMeta) -> ViewColumn {
    ViewColumn {
        name: name.to_string(),
        column_type: meta.column_type,
        kind: meta.kind,
        ref_table: meta.ref_table,
        optional: meta.optional,
        system: false,
    }
}

/// A view to be created. `columns` is not part of [`fingerprint`]: it is metadata for the
/// data browser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewDef {
    pub name: String,
    pub sql: String,
    pub columns: Vec<ViewColumn>,
}

/// The views that correspond to these tables, plus what was left out and why.
pub fn plan_views(
    engine_schema: &str,
    read_schema: &str,
    tables: &BTreeMap<String, TableSchema>,
) -> (Vec<ViewDef>, Vec<String>) {
    let documents = format!("{}.documents", quote_ident(engine_schema));
    let access = access_filter(engine_schema);
    let schema = quote_ident(read_schema);
    let options = "WITH (security_barrier = true)";
    let mut views = vec![ViewDef {
        name: ALL_VIEW.into(),
        sql: format!(
            "CREATE VIEW {schema}.{view} {options} AS SELECT d.table_name AS \"table\", d.id AS \"id\", \
             d.tenant_id AS \"tenantId\", d.data AS {doc} FROM {documents} d WHERE {access} AND ({hidden})",
            view = quote_ident(ALL_VIEW),
            doc = quote_ident(DOC_COLUMN),
            hidden = exclude_hidden_sql("d.table_name"),
        ),
        columns: vec![
            system_column("table", ColumnType::Text),
            system_column("id", ColumnType::Text),
            system_column("tenantId", ColumnType::Text),
            system_column(DOC_COLUMN, ColumnType::Jsonb),
        ],
    }];
    let mut skipped = Vec::new();
    for (table, schema_def) in tables {
        if crate::auth_area::is_reserved_document_table(table) {
            skipped.push(crate::auth_area::reserved_message(table));
            continue;
        }
        if table == ALL_VIEW {
            skipped.push(format!("{table}: the name is that of the view with every table"));
            continue;
        }
        if !usable_ident(table) {
            skipped.push(format!("{table}: the name exceeds {MAX_IDENT} bytes"));
            continue;
        }
        let mut columns = vec!["d.id AS \"id\"".to_string(), "d.tenant_id AS \"tenantId\"".to_string()];
        let mut meta = vec![
            system_column("id", ColumnType::Text),
            system_column("tenantId", ColumnType::Text),
        ];
        for (field, v) in &schema_def.fields {
            if !usable_ident(field) {
                skipped.push(format!("{table}.{field}: the name exceeds {MAX_IDENT} bytes"));
                continue;
            }
            let info = field_meta(v);
            columns.push(format!("{} AS {}", column_expr(field, info.column_type), quote_ident(field)));
            meta.push(user_column(field, info));
        }
        if !schema_def.fields.contains_key(DOC_COLUMN) {
            columns.push(format!("d.data AS {}", quote_ident(DOC_COLUMN)));
            meta.push(system_column(DOC_COLUMN, ColumnType::Jsonb));
        }
        views.push(ViewDef {
            name: table.clone(),
            sql: format!(
                "CREATE VIEW {schema}.{view} {options} AS SELECT {cols} FROM {documents} d \
                 WHERE d.table_name = {name} AND {access}",
                view = quote_ident(table),
                cols = columns.join(", "),
                name = quote_literal(table),
            ),
            columns: meta,
        });
    }
    (views, skipped)
}

/// Fingerprint of the views: if the one in the schema matches, startup leaves them alone.
/// Only the version, the name, and the SQL go into it. `columns` is browser metadata and does not move it.
pub fn fingerprint(views: &[ViewDef]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(VIEWS_VERSION.as_bytes());
    for view in views {
        h.update([0]);
        h.update(view.name.as_bytes());
        h.update([0]);
        h.update(view.sql.as_bytes());
    }
    format!("vitral:{}", hex(&h.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncOutcome {
    /// Nobody has created a reader: there is no schema and none is created.
    Off,
    /// The views were already up to date.
    Unchanged,
    /// The views were rebuilt.
    Rebuilt { views: usize },
}

async fn engine_schema(pool: &PgPool) -> Result<String, String> {
    sqlx::query_scalar("SELECT current_schema()::text")
        .fetch_one(pool)
        .await
        .map_err(|err| err.to_string())
}

fn tables_of(registry: &crate::registry::Registry) -> BTreeMap<String, TableSchema> {
    registry
        .tables()
        .map(|(name, schema)| (name.clone(), schema.clone()))
        .collect()
}

/// What each startup runs: if there is a read schema and the scenes changed, it rebuilds the views.
pub async fn sync_on_boot(
    pool: &PgPool,
    registry: &crate::registry::Registry,
) -> Result<SyncOutcome, String> {
    sync(pool, &tables_of(registry), false).await
}

/// Brings the views up to date. With `create`, it creates the schema if it is missing.
pub async fn sync(
    pool: &PgPool,
    tables: &BTreeMap<String, TableSchema>,
    create: bool,
) -> Result<SyncOutcome, String> {
    let engine = engine_schema(pool).await?;
    let read = read_schema(&engine);
    let (views, skipped) = plan_views(&engine, &read, tables);
    let print = fingerprint(&views);
    if !create && !schema_exists(pool, &read).await? {
        return Ok(SyncOutcome::Off);
    }
    if is_current(pool, &read, &print, views.len()).await? {
        regrant_missing(pool, &read).await?;
        return Ok(SyncOutcome::Unchanged);
    }
    let mut conn = sqlx::postgres::PgConnection::connect_with(&*pool.connect_options())
        .await
        .map_err(|err| err.to_string())?;
    let mut tx = conn.begin().await.map_err(|err| err.to_string())?;
    lock_readers(&mut tx).await?;
    let schema = quote_ident(&read);
    run(&mut tx, &format!("CREATE SCHEMA IF NOT EXISTS {schema}")).await?;
    // The schema belongs to the engine: every view that is there is rebuilt.
    let existing: Vec<String> = sqlx::query_scalar(
        "SELECT c.relname::text FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = $1 AND c.relkind = 'v'",
    )
    .bind(&read)
    .fetch_all(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    for name in existing {
        run(&mut tx, &format!("DROP VIEW IF EXISTS {schema}.{}", quote_ident(&name))).await?;
    }
    for view in &views {
        run(&mut tx, &view.sql).await?;
    }
    run(&mut tx, &format!("COMMENT ON SCHEMA {schema} IS {}", quote_literal(&print))).await?;
    for role in existing_readers(&mut tx).await? {
        grant(&mut tx, &read, &role).await?;
    }
    tx.commit().await.map_err(|err| err.to_string())?;
    for note in skipped {
        eprintln!("vitral: SQL view skipped: {note}");
    }
    Ok(SyncOutcome::Rebuilt { views: views.len() })
}

/// Takes the reader lock with a wait cap: if someone holds it, the operation fails
/// instead of hanging (`SET LOCAL` lasts until the end of the transaction).
pub(crate) async fn lock_readers(tx: &mut Transaction<'_, Postgres>) -> Result<(), String> {
    run(tx, &format!("SET LOCAL lock_timeout = '{LOCK_TIMEOUT}'")).await?;
    run(tx, &format!("SELECT pg_advisory_xact_lock({LOCK_KEY})")).await
}

async fn run(tx: &mut Transaction<'_, Postgres>, sql: &str) -> Result<(), String> {
    sqlx::query(sql)
        .execute(&mut **tx)
        .await
        .map(|_| ())
        .map_err(|err| describe(err, sql))
}

/// A permission error says what is missing; the others include the statement.
fn describe(err: sqlx::Error, sql: &str) -> String {
    if let Some(db) = err.as_database_error() {
        match db.code().as_deref() {
            Some("42501") => {
                return format!(
                    "{}: the engine role needs CREATEROLE (to create readers) and CREATE on the database \
                     (for the views schema)",
                    db.message()
                );
            }
            Some("55P03") => {
                return format!("{}: a query on the views did not release them in time", db.message());
            }
            _ => {}
        }
    }
    let head: String = sql.chars().take(80).collect();
    format!("{err} in: {head}")
}

async fn schema_exists(pool: &PgPool, read: &str) -> Result<bool, String> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = $1)")
        .bind(read)
        .fetch_one(pool)
        .await
        .map_err(|err| err.to_string())
}

async fn is_current(pool: &PgPool, read: &str, print: &str, count: usize) -> Result<bool, String> {
    let row: Option<(Option<String>, i64)> = sqlx::query_as(
        "SELECT obj_description(n.oid, 'pg_namespace'), \
                (SELECT count(*) FROM pg_class c WHERE c.relnamespace = n.oid AND c.relkind = 'v') \
           FROM pg_namespace n WHERE n.nspname = $1",
    )
    .bind(read)
    .fetch_optional(pool)
    .await
    .map_err(|err| err.to_string())?;
    Ok(matches!(row, Some((Some(comment), n)) if comment == print && n == count as i64))
}

/// A backup is restored with `--no-privileges`: readers lose their privileges even though the
/// views are unchanged. They are granted again only to readers that lack them.
async fn regrant_missing(pool: &PgPool, read: &str) -> Result<(), String> {
    let all_view = format!("{}.{}", quote_ident(read), quote_ident(ALL_VIEW));
    let missing: Vec<String> = sqlx::query_scalar(
        "SELECT s.role_name FROM sql_readers s JOIN pg_roles r ON r.rolname = s.role_name \
          WHERE NOT has_table_privilege(r.oid, $1, 'SELECT')",
    )
    .bind(&all_view)
    .fetch_all(pool)
    .await
    .map_err(|err| err.to_string())?;
    if missing.is_empty() {
        return Ok(());
    }
    let mut tx = pool.begin().await.map_err(|err| err.to_string())?;
    for role in missing {
        grant(&mut tx, read, &role).await?;
    }
    tx.commit().await.map_err(|err| err.to_string())
}

/// Readers in `sql_readers` whose role exists (after a restore on another server it may not).
async fn existing_readers(tx: &mut Transaction<'_, Postgres>) -> Result<Vec<String>, String> {
    sqlx::query_scalar(
        "SELECT s.role_name FROM sql_readers s JOIN pg_roles r ON r.rolname = s.role_name ORDER BY 1",
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(|err| err.to_string())
}

async fn grant(tx: &mut Transaction<'_, Postgres>, read: &str, role: &str) -> Result<(), String> {
    let schema = quote_ident(read);
    let role = quote_ident(role);
    run(tx, &format!("GRANT USAGE ON SCHEMA {schema} TO {role}")).await?;
    run(tx, &format!("GRANT SELECT ON ALL TABLES IN SCHEMA {schema} TO {role}")).await
}

/// A newly created reader. The password is not stored anywhere: it is shown once.
#[derive(Debug, Clone)]
pub struct IssuedReader {
    pub role: String,
    pub password: String,
    pub database: String,
    pub schema: String,
    pub tenants: Option<Vec<String>>,
    pub allowed_ips: Vec<String>,
    pub connections: i32,
    pub skipped: Vec<String>,
}

/// The browser role of this database (`<base>_vitral_browser`), and only that one.
///
/// A reader whose short name ends in `_vitral_browser` is not this role.
pub fn is_browser_role(database: &str, role: &str) -> bool {
    matches!(browser_role_name(database), Ok(expected) if expected == role)
}

/// The short name (`vitral_browser`) or the exact role. Does not check whether the role exists.
fn is_browser_name(database: &str, name: &str) -> bool {
    name == BROWSER_SHORT_NAME || is_browser_role(database, name)
}

/// `<base>_vitral_browser`. The database name cannot exceed 48 bytes: otherwise the role does not fit in 63.
pub fn browser_role_name(database: &str) -> Result<String, String> {
    if database.contains('\0') {
        return Err("the database name contains a null byte".into());
    }
    // `_` + `vitral_browser` is 15 bytes. 63 − 15 = 48.
    if database.len() + 1 + BROWSER_SHORT_NAME.len() > MAX_IDENT {
        return Err(
            "the database name exceeds 48 bytes: the browser role does not fit in 63".into(),
        );
    }
    role_name(database, BROWSER_SHORT_NAME)
}

/// A role ready for `SET LOCAL ROLE`. A test database has several schemas: the role belongs to
/// the whole database and the views belong to the schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserRole {
    pub database: String,
    pub role: String,
    pub engine_schema: String,
    pub read_schema: String,
}

/// Creates (or leaves as is) the browser role, its `sql_readers` row, and the keys view.
///
/// Idempotent. It does not set the door comment: with no comment and no `LOGIN`, the door does
/// not let it in. On a role that already exists only `NOLOGIN` is touched: an engine without
/// `CREATEDB` cannot repeat `NOCREATEDB` or the other attributes even if the value is unchanged.
pub async fn ensure_browser(
    pool: &PgPool,
    registry: &crate::registry::Registry,
) -> Result<BrowserRole, String> {
    let database: String = sqlx::query_scalar("SELECT current_database()::text")
        .fetch_one(pool)
        .await
        .map_err(|err| err.to_string())?;
    let engine = engine_schema(pool).await?;
    let role = browser_role_name(&database)?;
    sync(pool, &tables_of(registry), true).await?;
    let read = read_schema(&engine);

    let mut tx = pool.begin().await.map_err(|err| err.to_string())?;
    lock_readers(&mut tx).await?;
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = $1)")
        .bind(&role)
        .fetch_one(&mut *tx)
        .await
        .map_err(|err| err.to_string())?;
    let ident = quote_ident(&role);
    if exists {
        run(&mut tx, &format!("ALTER ROLE {ident} NOLOGIN")).await?;
    } else {
        run(
            &mut tx,
            &format!(
                "CREATE ROLE {ident} NOLOGIN NOINHERIT NOSUPERUSER NOCREATEDB NOCREATEROLE \
                 NOREPLICATION NOBYPASSRLS"
            ),
        )
        .await?;
    }
    // Without a comment the door does not even treat it as a reader.
    run(&mut tx, &format!("COMMENT ON ROLE {ident} IS NULL")).await?;
    sqlx::query(
        "INSERT INTO sql_readers (role_name, tenants, allowed_ips) VALUES ($1, NULL, '{}') \
         ON CONFLICT (role_name) DO UPDATE SET tenants = NULL, allowed_ips = '{}'",
    )
    .bind(&role)
    .execute(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    grant(&mut tx, &read, &role).await?;
    let engine_sql = quote_ident(&engine);
    let keys = quote_ident(BROWSER_KEYS_VIEW);
    let documents = quote_ident("documents");
    // Owner: the engine role. No `security_barrier`: otherwise the index is not used for the page.
    // Exception to the outside-SQL rule: only this NOLOGIN role has USAGE on the
    // engine schema and SELECT on this view (table_name, id, tenant_id, version; no
    // data columns and no access_filter). `version` goes last: CREATE OR REPLACE can
    // add a column, not reorder. The engine builds the keys-page SQL and the
    // row SQL (the version in the same statement as the document); cells come from the
    // vitral_read views. No other role receives it. Do not grant `documents` or any other
    // engine table. If `sql_readers.tenants` were later used to scope this role, the filter must be
    // in the view first: without it it would still return ids of every tenant.
    run(
        &mut tx,
        &format!(
            "CREATE OR REPLACE VIEW {engine_sql}.{keys} AS \
             SELECT table_name, id, tenant_id, version FROM {engine_sql}.{documents}"
        ),
    )
    .await?;
    run(&mut tx, &format!("GRANT USAGE ON SCHEMA {engine_sql} TO {ident}")).await?;
    run(&mut tx, &format!("GRANT SELECT ON TABLE {engine_sql}.{keys} TO {ident}")).await?;
    // The CREATEROLE creator has ADMIN OPTION and SET false. This grant, from another
    // grantor, leaves SET true. Without it `SET ROLE` fails on PG 16 and 17.
    run(
        &mut tx,
        &format!("GRANT {ident} TO CURRENT_USER WITH INHERIT FALSE, SET TRUE"),
    )
    .await?;
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(BrowserRole {
        database,
        role,
        engine_schema: engine,
        read_schema: read,
    })
}

/// `name` → `<database>_<name>`: roles belong to the whole Postgres server, and several
/// deployments can share one.
pub fn role_name(database: &str, name: &str) -> Result<String, String> {
    let ok = !name.is_empty()
        && name.len() <= 32
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if !ok {
        return Err("invalid reader name: use 1–32 of [a-z0-9_], starting with a letter".into());
    }
    let role = format!("{database}_{name}");
    if !usable_ident(&role) {
        return Err(format!("role {role} exceeds {MAX_IDENT} bytes"));
    }
    Ok(role)
}

/// A reader error, with the class the admin API turns into an HTTP status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReaderError {
    /// Invalid data (400).
    Invalid(String),
    /// The reader or the role already exists (409).
    Exists(String),
    /// There is no reader with that name (404).
    NotFound(String),
    /// Everything else (500).
    Internal(String),
    /// The database is not hardened to create readers, or this role cannot take locks (409).
    Unhardened(String),
}

impl std::fmt::Display for ReaderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(m) | Self::Exists(m) | Self::NotFound(m) | Self::Internal(m) | Self::Unhardened(m) => f.write_str(m),
        }
    }
}

impl From<String> for ReaderError {
    fn from(message: String) -> Self {
        Self::Internal(message)
    }
}

fn db_err(err: sqlx::Error) -> ReaderError {
    ReaderError::Internal(err.to_string())
}

/// Maximum number of networks per reader.
pub const MAX_ALLOWED_IPS: usize = 32;
/// Prefix of the role comment that the SQL door reads (`src/sqldoor.rs`).
pub const DOOR_COMMENT_PREFIX: &str = "vitral-sql-reader ";

/// Normalizes the networks from which the SQL door lets the reader in: `1.2.3.4` → `1.2.3.4/32`.
/// With no networks, the door does not let it in (a direct self-host connection can: `pg_hba` decides).
pub fn parse_allowed_ips(list: &[String]) -> Result<Vec<String>, ReaderError> {
    if list.len() > MAX_ALLOWED_IPS {
        return Err(ReaderError::Invalid(format!("at most {MAX_ALLOWED_IPS} networks per reader")));
    }
    let mut out = Vec::new();
    for raw in list {
        let text = raw.trim();
        let net = match text.parse::<ipnet::IpNet>() {
            Ok(net) => net.trunc(),
            Err(_) => match text.parse::<std::net::IpAddr>() {
                Ok(ip) => ipnet::IpNet::from(ip),
                Err(_) => return Err(ReaderError::Invalid(format!("invalid network: {raw}"))),
            },
        };
        let net = net.to_string();
        if !out.contains(&net) {
            out.push(net);
        }
    }
    Ok(out)
}

/// The role comment: the only thing the door needs to know about the reader, in the shared catalog
/// (`pg_shdescription`) that it can read without entering the deployment database.
pub fn door_comment(database: &str, allowed_ips: &[String]) -> String {
    format!(
        "{DOOR_COMMENT_PREFIX}{}",
        serde_json::json!({ "db": database, "ips": allowed_ips })
    )
}

/// Creates a reader role and, if needed, the schema and the views.
pub async fn create_reader(
    pool: &PgPool,
    registry: &crate::registry::Registry,
    name: &str,
    tenants: Option<Vec<String>>,
    allowed_ips: &[String],
    connections: i32,
) -> Result<IssuedReader, ReaderError> {
    if let Some(list) = &tenants
        && (list.is_empty() || list.iter().any(|t| t.is_empty()))
    {
        return Err(ReaderError::Invalid("empty tenant".into()));
    }
    if !(1..=MAX_CONNECTIONS).contains(&connections) {
        return Err(ReaderError::Invalid(format!("connections: 1 to {MAX_CONNECTIONS}")));
    }
    let allowed_ips = parse_allowed_ips(allowed_ips)?;
    let database: String = sqlx::query_scalar("SELECT current_database()::text")
        .fetch_one(pool)
        .await
        .map_err(db_err)?;
    if name == BROWSER_SHORT_NAME {
        return Err(ReaderError::Invalid(
            "that name is reserved for the data browser".into(),
        ));
    }
    let role = role_name(&database, name).map_err(ReaderError::Invalid)?;
    if is_browser_role(&database, &role) {
        return Err(ReaderError::Invalid(
            "that name is reserved for the data browser".into(),
        ));
    }
    // Before the schema and the role: a `Pending` due to locks or `lo_*` leaves nothing created.
    let state = crate::sqlharden::ensure(pool).await?;
    if !state.can_lock {
        return Err(ReaderError::Unhardened(crate::sqlharden::cannot_lock_message()));
    }
    if state.blocks_new_reader() {
        return Err(ReaderError::Unhardened(crate::sqlharden::unhardened_message(
            &database, &state,
        )));
    }
    let tables = tables_of(registry);
    sync(pool, &tables, true).await?;
    let engine = engine_schema(pool).await?;
    let read = read_schema(&engine);
    let (_, skipped) = plan_views(&engine, &read, &tables);
    let password = new_password();
    let verifier = scram_verifier(&password, &random_bytes::<16>());

    let mut tx = pool.begin().await.map_err(db_err)?;
    lock_readers(&mut tx).await?;
    let taken: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = $1) \
             OR EXISTS (SELECT 1 FROM sql_readers WHERE role_name = $1)",
    )
    .bind(&role)
    .fetch_one(&mut *tx)
    .await
    .map_err(db_err)?;
    if taken {
        return Err(ReaderError::Exists(format!(
            "role {role} already exists; to change its password or tenants, revoke it and create it again"
        )));
    }
    sqlx::query("INSERT INTO sql_readers (role_name, tenants, allowed_ips) VALUES ($1, $2, $3)")
        .bind(&role)
        .bind(&tenants)
        .bind(&allowed_ips)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    let ident = quote_ident(&role);
    run(
        &mut tx,
        &format!(
            "CREATE ROLE {ident} LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOINHERIT NOREPLICATION \
             NOBYPASSRLS CONNECTION LIMIT {connections} PASSWORD {}",
            quote_literal(&verifier)
        ),
    )
    .await?;
    run(
        &mut tx,
        &format!("COMMENT ON ROLE {ident} IS {}", quote_literal(&door_comment(&database, &allowed_ips))),
    )
    .await?;
    for stmt in crate::sqlharden::reader_defaults(&role, &database, &read) {
        run(&mut tx, &stmt).await?;
    }
    // The watchdog can see and cut sessions only if it inherits the role. A `NOINHERIT` does not inherit it
    // from the automatic membership of `CREATE ROLE`. The GRANT is idempotent.
    run(&mut tx, &crate::sqlharden::membership_grant_sql(&role)).await?;
    let db = quote_ident(&database);
    run(&mut tx, &format!("GRANT CONNECT ON DATABASE {db} TO {ident}")).await?;
    grant(&mut tx, &read, &role).await?;
    tx.commit().await.map_err(db_err)?;
    Ok(IssuedReader {
        role,
        password,
        database,
        schema: read,
        tenants,
        allowed_ips,
        connections,
        skipped,
    })
}

#[derive(Debug, Clone)]
pub struct ReaderRow {
    pub role: String,
    pub tenants: Option<Vec<String>>,
    pub allowed_ips: Vec<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    /// The role exists on this Postgres server.
    pub exists: bool,
    /// `pg_roles.rolcanlogin`. False if the role is already gone.
    pub login: bool,
}

pub async fn list_readers(pool: &PgPool) -> Result<Vec<ReaderRow>, ReaderError> {
    type Row = (String, Option<Vec<String>>, Vec<String>, chrono::DateTime<chrono::Utc>, bool, bool);
    let database: String = sqlx::query_scalar("SELECT current_database()::text")
        .fetch_one(pool)
        .await
        .map_err(db_err)?;
    let browser = browser_role_name(&database).ok();
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT s.role_name, s.tenants, s.allowed_ips, s.created_at, \
                EXISTS (SELECT 1 FROM pg_roles r WHERE r.rolname = s.role_name), \
                COALESCE((SELECT r.rolcanlogin FROM pg_roles r WHERE r.rolname = s.role_name), false) \
           FROM sql_readers s ORDER BY s.role_name",
    )
    .fetch_all(pool)
    .await
    .map_err(db_err)?;
    Ok(rows
        .into_iter()
        .filter(|(role, _, _, _, _, _)| browser.as_deref() != Some(role.as_str()))
        .map(|(role, tenants, allowed_ips, created_at, exists, login)| ReaderRow {
            role,
            tenants,
            allowed_ips,
            created_at,
            exists,
            login,
        })
        .collect())
}

/// The role of a reader that exists in `sql_readers`, by short name or by role name.
async fn find_reader(
    tx: &mut Transaction<'_, Postgres>,
    database: &str,
    name: &str,
) -> Result<String, ReaderError> {
    let candidates = [role_name(database, name).ok(), Some(name.to_string())];
    for candidate in candidates.into_iter().flatten() {
        let found: Option<String> =
            sqlx::query_scalar("SELECT role_name FROM sql_readers WHERE role_name = $1 FOR UPDATE")
                .bind(&candidate)
                .fetch_optional(&mut **tx)
                .await
                .map_err(db_err)?;
        if let Some(role) = found {
            return Ok(role);
        }
    }
    Err(ReaderError::NotFound(format!("there is no reader {name}")))
}

async fn role_exists(tx: &mut Transaction<'_, Postgres>, role: &str) -> Result<bool, ReaderError> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = $1)")
        .bind(role)
        .fetch_one(&mut **tx)
        .await
        .map_err(db_err)
}

/// 400 if `name` is the browser role, even if the row does not exist yet.
///
/// The short name `vitral_browser` and the exact role are rejected before the lookup. A different
/// reader whose short name is spelled the same as the full role (it fits in 32 bytes) still proceeds:
/// `find_reader` resolves that short name first.
async fn reject_browser_name(
    pool: &PgPool,
    database: &str,
    name: &str,
    message: &str,
) -> Result<(), ReaderError> {
    if !is_browser_name(database, name) {
        return Ok(());
    }
    if name != BROWSER_SHORT_NAME
        && let Ok(browser) = browser_role_name(database)
        && name == browser
        && let Ok(short_role) = role_name(database, name)
        && short_role != browser
    {
        let taken: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM sql_readers WHERE role_name = $1)")
                .bind(&short_role)
                .fetch_one(pool)
                .await
                .map_err(db_err)?;
        if taken {
            return Ok(());
        }
    }
    Err(ReaderError::Invalid(message.into()))
}

/// Changes the networks from which the SQL door lets the reader in. The password does not change.
/// An already-open session continues; the next connection already uses the new list.
pub async fn set_reader_ips(pool: &PgPool, name: &str, allowed_ips: &[String]) -> Result<ReaderRow, ReaderError> {
    let allowed_ips = parse_allowed_ips(allowed_ips)?;
    let database: String = sqlx::query_scalar("SELECT current_database()::text")
        .fetch_one(pool)
        .await
        .map_err(db_err)?;
    reject_browser_name(pool, &database, name, "the browser reader cannot be modified").await?;
    let mut tx = pool.begin().await.map_err(db_err)?;
    lock_readers(&mut tx).await?;
    let role = find_reader(&mut tx, &database, name).await?;
    if is_browser_role(&database, &role) {
        return Err(ReaderError::Invalid(
            "the browser reader cannot be modified".into(),
        ));
    }
    sqlx::query("UPDATE sql_readers SET allowed_ips = $2 WHERE role_name = $1")
        .bind(&role)
        .bind(&allowed_ips)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    if role_exists(&mut tx, &role).await? {
        run(
            &mut tx,
            &format!(
                "COMMENT ON ROLE {} IS {}",
                quote_ident(&role),
                quote_literal(&door_comment(&database, &allowed_ips))
            ),
        )
        .await?;
    }
    tx.commit().await.map_err(db_err)?;
    list_readers(pool)
        .await?
        .into_iter()
        .find(|row| row.role == role)
        .ok_or_else(|| ReaderError::NotFound(format!("there is no reader {name}")))
}

/// Removes the reader: it stops seeing rows immediately (the views look at `sql_readers`), loses its
/// privileges, and its role is dropped. Accepts the short name or the role name.
///
/// First it closes the door (`NOLOGIN` committed and sessions cut, without waiting on the reader
/// lock), then it deletes with a wait cap on that lock. The reader
/// may have created objects (a large object, with `default_transaction_read_only = off`): without
/// `DROP OWNED`, `DROP ROLE` fails and the credential would stay alive.
pub async fn revoke_reader(pool: &PgPool, name: &str) -> Result<String, ReaderError> {
    let database: String = sqlx::query_scalar("SELECT current_database()::text")
        .fetch_one(pool)
        .await
        .map_err(db_err)?;
    reject_browser_name(pool, &database, name, "the browser reader cannot be revoked").await?;

    // 1. No new logins, in a transaction that commits on its own and WITHOUT the reader lock:
    // a reader session (with privilege on `pg_advisory_lock`) could hold the lock and the
    // door would never close. With `lock_timeout`, even a held row does not hang it. Role
    // membership is also granted (the creator has ADMIN OPTION): with it (PG16+) the engine
    // can cut its sessions in step 2 and run `DROP OWNED` in step 3.
    let mut tx = pool.begin().await.map_err(db_err)?;
    run(&mut tx, &format!("SET LOCAL lock_timeout = '{LOCK_TIMEOUT}'")).await?;
    let role = find_reader(&mut tx, &database, name).await?;
    if is_browser_role(&database, &role) {
        return Err(ReaderError::Invalid(
            "the browser reader cannot be revoked".into(),
        ));
    }
    if role_exists(&mut tx, &role).await? {
        let ident = quote_ident(&role);
        run(&mut tx, &format!("ALTER ROLE {ident} NOLOGIN")).await?;
        run(&mut tx, &format!("GRANT {ident} TO CURRENT_USER")).await?;
    }
    tx.commit().await.map_err(db_err)?;

    // 2. Close open sessions. If the engine role cannot (no pg_signal_backend), those sessions
    // see no rows once the `sql_readers` row is deleted, and they end when they disconnect.
    let _ = sqlx::query(
        "WITH s AS MATERIALIZED (SELECT pid FROM pg_stat_activity WHERE usename = $1 AND pid <> pg_backend_pid()) \
         SELECT count(*) FILTER (WHERE pg_terminate_backend(pid)) FROM s",
    )
    .bind(&role)
    .execute(pool)
    .await;

    // 3. Delete the row, the privileges, whatever the role owns, and the role, all or nothing.
    // The reader is already NOLOGIN with no sessions: if the lock is not acquired in time, it fails
    // with the role closed and running the same command again finishes it.
    let mut tx = pool.begin().await.map_err(db_err)?;
    lock_readers(&mut tx).await.map_err(|err| {
        ReaderError::Internal(format!("reader {role} was left without login (NOLOGIN) but was not dropped: {err}"))
    })?;
    let role = find_reader(&mut tx, &database, &role).await?;
    sqlx::query("DELETE FROM sql_readers WHERE role_name = $1")
        .bind(&role)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    if role_exists(&mut tx, &role).await? {
        let engine: String = sqlx::query_scalar("SELECT current_schema()::text")
            .fetch_one(&mut *tx)
            .await
            .map_err(db_err)?;
        let read = quote_ident(&read_schema(&engine));
        let ident = quote_ident(&role);
        let db = quote_ident(&database);
        let read_exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = $1)")
            .bind(read_schema(&engine))
            .fetch_one(&mut *tx)
            .await
            .map_err(db_err)?;
        if read_exists {
            run(&mut tx, &format!("REVOKE ALL ON ALL TABLES IN SCHEMA {read} FROM {ident}")).await?;
            run(&mut tx, &format!("REVOKE ALL ON SCHEMA {read} FROM {ident}")).await?;
        }
        run(&mut tx, &format!("ALTER ROLE {ident} IN DATABASE {db} RESET ALL")).await?;
        run(&mut tx, &format!("REVOKE ALL ON DATABASE {db} FROM {ident}")).await?;
        // DROP OWNED requires being able to act as the role (membership was granted in step 1).
        // It drops (does not reassign) what the reader created: large objects, and so on.
        run(&mut tx, &format!("DROP OWNED BY {ident}")).await?;
        run(&mut tx, &format!("DROP ROLE {ident}")).await?;
    }
    tx.commit().await.map_err(db_err)?;
    Ok(role)
}

fn random_bytes<const N: usize>() -> [u8; N] {
    use rand::RngCore as _;
    let mut out = [0u8; N];
    rand::rngs::OsRng.fill_bytes(&mut out);
    out
}

/// 32 bytes from the system RNG in hex: ASCII, so Postgres does not apply SASLprep and the verifier
/// matches the one it would compute itself.
fn new_password() -> String {
    hex(&random_bytes::<32>())
}

/// `SCRAM-SHA-256$<iter>:<salt>$<StoredKey>:<ServerKey>` (RFC 5802 and 7677), what
/// `pg_authid.rolpassword` stores. Same as the console's `scramVerifier`.
pub fn scram_verifier(password: &str, salt: &[u8]) -> String {
    use base64::Engine as _;
    use sha2::{Digest, Sha256};
    let hmac = crate::alerts::hmac_sha256;
    // PBKDF2-HMAC-SHA256 with a single 32-byte block.
    let mut block = salt.to_vec();
    block.extend_from_slice(&1u32.to_be_bytes());
    let mut u = hmac(password.as_bytes(), &block);
    let mut salted = u;
    for _ in 1..SCRAM_ITERATIONS {
        u = hmac(password.as_bytes(), &u);
        for (acc, byte) in salted.iter_mut().zip(u.iter()) {
            *acc ^= byte;
        }
    }
    let client_key = hmac(&salted, b"Client Key");
    let stored_key = Sha256::digest(client_key);
    let server_key = hmac(&salted, b"Server Key");
    let b64 = base64::engine::general_purpose::STANDARD;
    format!(
        "SCRAM-SHA-256${SCRAM_ITERATIONS}:{}${}:{}",
        b64.encode(salt),
        b64.encode(stored_key),
        b64.encode(server_key)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema(fields: Vec<(&str, V)>) -> TableSchema {
        TableSchema {
            fields: fields.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
            strict: true,
            protected: false,
        }
    }

    #[test]
    fn browser_role_is_exact_name() {
        assert!(is_browser_role("app", "app_vitral_browser"));
        assert!(!is_browser_role("app", "app_x_vitral_browser"));
        assert!(!is_browser_role("app", "other_vitral_browser"));
        assert!(!is_browser_role("other", "app_vitral_browser"));
        assert!(!is_browser_role("app", "vitral_browser"));
        assert!(is_browser_name("app", "vitral_browser"));
        assert!(is_browser_name("app", "app_vitral_browser"));
        assert!(!is_browser_name("app", "x_vitral_browser"));
        assert_eq!(browser_role_name("app").unwrap(), "app_vitral_browser");
        assert!(browser_role_name(&"a".repeat(48)).is_ok());
        let err = browser_role_name(&"a".repeat(49)).unwrap_err();
        assert!(err.contains("48"), "{err}");
    }

    #[test]
    fn column_types() {
        assert_eq!(column_type(&V::String), ColumnType::Text);
        assert_eq!(column_type(&V::Id("users".into())), ColumnType::Text);
        assert_eq!(column_type(&V::Int64), ColumnType::Numeric);
        assert_eq!(column_type(&V::Optional(Box::new(V::Boolean))), ColumnType::Boolean);
        let status = V::Union(vec![
            V::Literal(serde_json::json!("lead")),
            V::Literal(serde_json::json!("customer")),
            V::Null,
        ]);
        assert_eq!(column_type(&status), ColumnType::Text);
        assert_eq!(column_type(&V::Union(vec![V::String, V::Number])), ColumnType::Jsonb);
        assert_eq!(column_type(&V::Array(Box::new(V::String))), ColumnType::Jsonb);
        assert_eq!(column_type(&V::Null), ColumnType::Jsonb);
    }

    #[test]
    fn hostile_names_stay_quoted() {
        let mut tables = BTreeMap::new();
        tables.insert(
            "a\"b'c".to_string(),
            schema(vec![("x\"; DROP TABLE documents; --", V::String), ("it's", V::Number)]),
        );
        let (views, skipped) = plan_views("public", "vitral_read", &tables);
        assert!(skipped.is_empty());
        let sql = &views[1].sql;
        assert!(sql.contains("\"vitral_read\".\"a\"\"b'c\""), "{sql}");
        assert!(sql.contains("'a\"b''c'"), "{sql}");
        assert!(sql.contains("AS \"x\"\"; DROP TABLE documents; --\""), "{sql}");
        assert!(sql.contains("d.data -> 'it''s'"), "{sql}");
    }

    #[test]
    fn skips_long_names_and_the_all_tables_view() {
        let mut tables = BTreeMap::new();
        tables.insert("x".repeat(64), schema(vec![]));
        tables.insert(ALL_VIEW.to_string(), schema(vec![]));
        tables.insert("ok".to_string(), schema(vec![("y".repeat(64).as_str(), V::String), ("_doc", V::Any)]));
        let (views, skipped) = plan_views("public", "vitral_read", &tables);
        assert_eq!(views.len(), 2, "{views:?}");
        assert_eq!(skipped.len(), 3, "{skipped:?}");
        // A declared `_doc` field wins: the document column is not added.
        assert_eq!(views[1].sql.matches("AS \"_doc\"").count(), 1, "{}", views[1].sql);
    }

    #[test]
    fn skips_auth_area() {
        let mut tables = BTreeMap::new();
        tables.insert("notes".to_string(), schema(vec![("text", V::String)]));
        tables.insert("_auth_sessions".to_string(), schema(vec![]));
        tables.insert("auth_sessions".to_string(), schema(vec![]));
        tables.insert("_authentication".to_string(), schema(vec![]));
        let (views, skipped) = plan_views("public", "vitral_read", &tables);
        let names: Vec<&str> = views.iter().map(|view| view.name.as_str()).collect();
        assert!(names.contains(&"_documents"), "{names:?}");
        assert!(names.contains(&"notes"), "{names:?}");
        assert_eq!(names.len(), 2, "{names:?}");
        assert_eq!(skipped.len(), 3, "{skipped:?}");
        for note in &skipped {
            assert!(note.contains("reserved name of the _auth area"), "{note}");
        }
    }

    #[test]
    fn sql_and_fingerprint_do_not_change_when_adding_metadata() {
        // SQL captured before returning columns: if the statement moves, this string must move too.
        const DOCUMENTS_SQL: &str = "CREATE VIEW \"vitral_read\".\"_documents\" WITH (security_barrier = true) AS SELECT d.table_name AS \"table\", d.id AS \"id\", d.tenant_id AS \"tenantId\", d.data AS \"_doc\" FROM \"public\".documents d WHERE ((SELECT r.tenants IS NULL FROM \"public\".sql_readers r WHERE r.role_name = current_user::text) OR d.tenant_id = ANY ((SELECT r.tenants FROM \"public\".sql_readers r WHERE r.role_name = current_user::text)::text[])) AND (NOT starts_with(d.table_name, '_auth') AND d.table_name <> 'auth_sessions' AND d.table_name <> 'auth_refresh_tokens' AND d.table_name <> 'auth_passwords' AND d.table_name <> 'auth_verified_emails' AND d.table_name <> 'auth_challenges' AND d.table_name <> 'auth_signing_keys' AND d.table_name <> 'auth_rate_limits' AND d.table_name <> 'auth_audit' AND d.table_name <> 'auth_issuer' AND d.table_name <> 'auth_users' AND d.table_name <> 'auth_accounts' AND d.table_name <> 'auth_oauth_requests' AND d.table_name <> 'auth_totp' AND d.table_name <> 'auth_backup_codes' AND d.table_name <> 'auth_mfa_challenges' AND d.table_name <> 'auth_passkeys' AND d.table_name <> 'auth_passkey_challenges')";
        const DEALS_SQL: &str = "CREATE VIEW \"vitral_read\".\"deals\" WITH (security_barrier = true) AS SELECT d.id AS \"id\", d.tenant_id AS \"tenantId\", CASE WHEN jsonb_typeof(d.data -> 'amount') = 'number' THEN (d.data ->> 'amount')::numeric END AS \"amount\", d.data -> 'meta' AS \"meta\", CASE WHEN jsonb_typeof(d.data -> 'open') = 'boolean' THEN (d.data -> 'open')::boolean END AS \"open\", CASE WHEN jsonb_typeof(d.data -> 'ownerId') = 'string' THEN d.data ->> 'ownerId' END AS \"ownerId\", CASE WHEN jsonb_typeof(d.data -> 'status') = 'string' THEN d.data ->> 'status' END AS \"status\", CASE WHEN jsonb_typeof(d.data -> 'title') = 'string' THEN d.data ->> 'title' END AS \"title\", d.data AS \"_doc\" FROM \"public\".documents d WHERE d.table_name = 'deals' AND ((SELECT r.tenants IS NULL FROM \"public\".sql_readers r WHERE r.role_name = current_user::text) OR d.tenant_id = ANY ((SELECT r.tenants FROM \"public\".sql_readers r WHERE r.role_name = current_user::text)::text[]))";

        let status = V::Union(vec![
            V::Literal(serde_json::json!("lead")),
            V::Literal(serde_json::json!("won")),
            V::Null,
        ]);
        let mut deals = schema(vec![
            ("amount", V::Number),
            ("meta", V::Any),
            ("open", V::Boolean),
            ("ownerId", V::Id("users".into())),
            ("status", status),
            ("title", V::String),
        ]);
        deals.fields.insert("z".repeat(64), V::String);
        let mut tables = BTreeMap::new();
        tables.insert("deals".to_string(), deals);
        let (views, skipped) = plan_views("public", "vitral_read", &tables);
        assert_eq!(skipped.len(), 1, "{skipped:?}");
        assert_eq!(views[0].sql, DOCUMENTS_SQL);
        assert_eq!(views[1].sql, DEALS_SQL);
        assert_eq!(
            fingerprint(&views),
            "vitral:9752f6882e303e5ec7dc14a39a5c72cfbac6181abce8ef7f726b09799a8313f5"
        );
        // The fingerprint only looks at name and SQL: clearing the columns does not change it.
        let mut bare = views.clone();
        for view in &mut bare {
            view.columns.clear();
        }
        assert_eq!(fingerprint(&views), fingerprint(&bare));

        assert_eq!(
            views[0].columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            vec!["table", "id", "tenantId", "_doc"]
        );
        assert!(views[0].columns.iter().all(|c| c.system && c.kind == VKind::System));
        let cols = &views[1].columns;
        assert_eq!(
            cols.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            vec!["id", "tenantId", "amount", "meta", "open", "ownerId", "status", "title", "_doc"]
        );
        let owner = cols.iter().find(|c| c.name == "ownerId").unwrap();
        assert_eq!(owner.kind, VKind::Id);
        assert_eq!(owner.ref_table.as_deref(), Some("users"));
        assert_eq!(owner.column_type, ColumnType::Text);
        assert!(!owner.system);
        let status = cols.iter().find(|c| c.name == "status").unwrap();
        assert_eq!(status.kind, VKind::Union);
        assert!(status.optional);
        assert_eq!(status.column_type, ColumnType::Text);
        assert_eq!(cols.iter().find(|c| c.name == "amount").unwrap().kind, VKind::Number);
        assert_eq!(cols.iter().find(|c| c.name == "meta").unwrap().column_type, ColumnType::Jsonb);
        assert!(cols.iter().find(|c| c.name == "_doc").unwrap().system);
        assert!(cols.iter().all(|c| c.name.len() <= 63));
    }

    #[test]
    fn fingerprint_changes_with_scenes() {
        let mut tables = BTreeMap::new();
        tables.insert("t".to_string(), schema(vec![("a", V::String)]));
        let (one, _) = plan_views("public", "vitral_read", &tables);
        tables.insert("t".to_string(), schema(vec![("a", V::Number)]));
        let (two, _) = plan_views("public", "vitral_read", &tables);
        assert_ne!(fingerprint(&one), fingerprint(&two));
        assert_eq!(fingerprint(&one), fingerprint(&one.clone()));
    }

    #[test]
    fn role_names() {
        assert_eq!(role_name("vitral", "metabase").unwrap(), "vitral_metabase");
        assert!(role_name("vitral", "Metabase").is_err());
        assert!(role_name("vitral", "1x").is_err());
        assert!(role_name("vitral", "a-b").is_err());
        assert!(role_name("vitral", "").is_err());
        assert!(role_name(&"d".repeat(40), &"n".repeat(30)).is_err());
    }

    #[test]
    fn scram_verifier_reference_vector() {
        // The same vector as the console's `scramVerifier` test (Python hashlib).
        let salt: Vec<u8> = (0u8..16).collect();
        assert_eq!(
            scram_verifier("pencil", &salt),
            "SCRAM-SHA-256$4096:AAECAwQFBgcICQoLDA0ODw==$zHCdol2044/ZyWzPLi7oxApCkamKw9Z+E4U/QApd/5Y=:dd5peBOitVnLNFu7VmwP+HiDaaw4OUCv396eVCWhYiE="
        );
    }
}
