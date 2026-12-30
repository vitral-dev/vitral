//! Data-browser redacted view: `_auth.users` and `_auth.sessions`.
//!
//! These are not documents and not `vitral_read` views. This module builds the SQL with the
//! engine role, in a read-only transaction, and selects only these columns: never a hash,
//! a PHC, a ciphertext, a public key, a `credential_id`, a refresh token, or a challenge. The email
//! is returned as a `masked` cell; the full address comes only from `reveal`, which writes its
//! `admin_action` before responding.
//!
//! A `userId` containing `@` (the user id in `_auth.users`, `userId` in `_auth.sessions`) is returned
//! as a `masked` cell and the row id is an opaque handle (`auth_admin::user_ref`).
//! Filters, `GET` of a row, and `reveal` accept the handle or the raw id.
//!
//! Only the admin token or a `vak_` with `auth:admin` can see it, and only when native auth is requested.
//! The `databrowse` routes dispatch here after checking the scope and under the same permit.

use std::time::Instant;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::auth_admin::{
    HandleKeys, SessionRow, UserQuery, UserRow, load_users, mask_email, resolve_user_ref, user_id_hidden, user_id_preview, user_ref,
};
use crate::databrowse::{
    ApiError, BrowseFail, Cell, ColumnInfo, CountRequest, CountResponse, DataRow, Dir, EXACT_COUNT_CAP,
    ErrorCode, Filter, FilterOp, IndexInfo, MaskKind, PAGE_SIZES, RowResponse, RowsRequest, RowsResponse, SqlType,
    TableInfo, filters_hash,
};
use crate::databrowse_write::TableAccess;
use crate::sqlread::VKind;
use crate::subscribe::Engine;

pub const USERS: &str = "_auth.users";
pub const SESSIONS: &str = "_auth.sessions";
/// The two names. [`crate::databrowse_write::table_policy`] returns `redacted` only for these.
pub const TABLES: [&str; 2] = [USERS, SESSIONS];

const ROWS_TIMEOUT: &str = "5s";
const MAX_CURSOR_BYTES: usize = 2048;

pub fn is_table(name: &str) -> bool {
    TABLES.contains(&name)
}

struct Col {
    name: &'static str,
    sql_type: SqlType,
    kind: VKind,
    optional: bool,
    system: bool,
    /// Only `id` sorts. `eq` on `id` and, for sessions, on `userId`.
    sortable: bool,
    eq: bool,
}

const fn col(name: &'static str, sql_type: SqlType, kind: VKind, optional: bool) -> Col {
    Col { name, sql_type, kind, optional, system: false, sortable: false, eq: false }
}

const ID: Col = Col {
    name: "id",
    sql_type: SqlType::Text,
    kind: VKind::System,
    optional: false,
    system: true,
    sortable: true,
    eq: true,
};

const USER_COLUMNS: &[Col] = &[
    ID,
    col("email", SqlType::Text, VKind::String, true),
    col("emailCount", SqlType::Numeric, VKind::Number, false),
    col("passwordKind", SqlType::Text, VKind::String, true),
    col("providers", SqlType::Jsonb, VKind::Array, false),
    col("totp", SqlType::Text, VKind::String, true),
    col("backupCodesLeft", SqlType::Numeric, VKind::Number, false),
    col("passkeyCount", SqlType::Numeric, VKind::Number, false),
    col("activeSessions", SqlType::Numeric, VKind::Number, false),
    col("disabledAt", SqlType::Text, VKind::String, true),
    col("importedAt", SqlType::Text, VKind::String, true),
    col("lastSignInAt", SqlType::Text, VKind::String, true),
];

const SESSION_COLUMNS: &[Col] = &[
    ID,
    Col {
        name: "userId",
        sql_type: SqlType::Text,
        kind: VKind::String,
        optional: false,
        system: false,
        sortable: false,
        eq: true,
    },
    col("createdAt", SqlType::Text, VKind::String, false),
    col("expiresAt", SqlType::Text, VKind::String, false),
    col("revokedAt", SqlType::Text, VKind::String, true),
    col("lastUsedAt", SqlType::Text, VKind::String, true),
    col("state", SqlType::Text, VKind::String, false),
];

fn columns_of(table: &str) -> &'static [Col] {
    if table == USERS { USER_COLUMNS } else { SESSION_COLUMNS }
}

fn column_info(item: &Col) -> ColumnInfo {
    let mut info = ColumnInfo::new(item.name, item.sql_type, item.kind, None, item.optional, item.system, false);
    info.sortable = item.sortable;
    info.filter_ops = if item.eq { vec![FilterOp::Eq] } else { Vec::new() };
    info
}

/// The two catalog entries. `declared:false`, no indexes and no estimate.
pub fn table_infos() -> Vec<TableInfo> {
    TABLES
        .iter()
        .map(|name| TableInfo {
            name: (*name).to_string(),
            declared: false,
            strict: None,
            columns: columns_of(name).iter().map(column_info).collect(),
            indexes: Vec::<IndexInfo>::new(),
            estimated_rows: None,
            access: TableAccess::Redacted,
        })
        .collect()
}

fn invalid(message: &str) -> BrowseFail {
    BrowseFail::Api(ApiError::new(ErrorCode::InvalidRequest, message))
}

fn db_fail(_: sqlx::Error) -> BrowseFail {
    eprintln!("data browser: redacted view: database error");
    BrowseFail::Internal
}

/// `eq` on `id` or (sessions) on `userId`, with a string, once per column. Anything else is 400.
#[derive(Default)]
struct Where {
    id: Option<String>,
    user_id: Option<String>,
}

fn parse_filters(
    keys: &HandleKeys,
    table: &str,
    filters: &[Filter],
    tenant_id: Option<&str>,
) -> Result<Where, BrowseFail> {
    if tenant_id.is_some() {
        return Err(invalid("the redacted view has no tenantId"));
    }
    let mut out = Where::default();
    for filter in filters {
        let Some(Value::String(value)) = filter.value.as_ref() else {
            return Err(invalid("unsupported filter"));
        };
        let value = &resolve_user_ref(keys, value);
        if filter.op != FilterOp::Eq || value.is_empty() || value.as_bytes().contains(&0) || value.len() > 256 {
            return Err(invalid("unsupported filter"));
        }
        let slot = match filter.column.as_str() {
            "id" => &mut out.id,
            "userId" if table == SESSIONS => &mut out.user_id,
            _ => return Err(invalid("unsupported filter")),
        };
        if slot.replace(value.clone()).is_some() {
            return Err(invalid("repeated filter"));
        }
    }
    Ok(out)
}

fn cursor_text(table: &str, dir: Dir, hash: &str, last: &str) -> String {
    let dir = if dir == Dir::Desc { "desc" } else { "asc" };
    URL_SAFE_NO_PAD.encode(json!({ "v": 1, "t": table, "d": dir, "f": hash, "id": last }).to_string())
}

fn cursor_after(keys: &HandleKeys, raw: &str, table: &str, dir: Dir, hash: &str) -> Result<String, BrowseFail> {
    let bad = || BrowseFail::Api(ApiError::new(ErrorCode::CursorInvalid, "invalid cursor"));
    if raw.len() > MAX_CURSOR_BYTES {
        return Err(bad());
    }
    let bytes = URL_SAFE_NO_PAD.decode(raw).map_err(|_| bad())?;
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| bad())?;
    let map = value.as_object().ok_or_else(bad)?;
    let id = map.get("id").and_then(Value::as_str).ok_or_else(bad)?;
    if map.len() != 5 || map.get("v") != Some(&json!(1)) || id.is_empty() {
        return Err(bad());
    }
    let dir = if dir == Dir::Desc { "desc" } else { "asc" };
    if map.get("t").and_then(Value::as_str) != Some(table)
        || map.get("d").and_then(Value::as_str) != Some(dir)
        || map.get("f").and_then(Value::as_str) != Some(hash)
    {
        return Err(BrowseFail::Api(ApiError::new(
            ErrorCode::CursorMismatch,
            "the cursor does not match this query",
        )));
    }
    Ok(resolve_user_ref(keys, id))
}

async fn begin(pool: &PgPool) -> Result<sqlx::Transaction<'_, sqlx::Postgres>, BrowseFail> {
    let mut tx = pool.begin().await.map_err(db_fail)?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await
        .map_err(db_fail)?;
    sqlx::query(&format!("SET LOCAL statement_timeout = '{ROWS_TIMEOUT}'"))
        .execute(&mut *tx)
        .await
        .map_err(db_fail)?;
    Ok(tx)
}

fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn text_or_null(value: Option<String>) -> (Cell, Value) {
    match value {
        Some(text) => (Cell::Text(text.clone()), Value::String(text)),
        None => (Cell::Null, Value::Null),
    }
}

fn time_cell(at: Option<DateTime<Utc>>) -> (Cell, Value) {
    text_or_null(at.map(stamp))
}

fn num_cell(n: i64) -> (Cell, Value) {
    (Cell::Num(n.to_string()), json!(n))
}

/// A user id: as is, or masked if it contains `@` (the `auth_admin` rule).
fn user_id_cell(id: &str) -> (Cell, Value) {
    if user_id_hidden(id) {
        let preview = user_id_preview(id);
        (Cell::Masked { kind: MaskKind::Email, preview: Some(preview.clone()) }, Value::String(preview))
    } else {
        text_or_null(Some(id.to_string()))
    }
}

/// Cell and plain value of each column of a user, in [`USER_COLUMNS`] order.
fn user_cells(row: &UserRow) -> Vec<(Cell, Value)> {
    let preview = row.primary_email.as_deref().and_then(mask_email);
    let email = match (&row.primary_email, preview) {
        (None, _) => (Cell::Null, Value::Null),
        (Some(_), preview) => (
            Cell::Masked { kind: MaskKind::Email, preview: preview.clone() },
            preview.map(Value::String).unwrap_or(Value::Null),
        ),
    };
    let mut providers = row.providers.clone();
    providers.dedup();
    vec![
        user_id_cell(&row.user_id),
        email,
        num_cell(row.email_count),
        text_or_null(row.password_kind.clone()),
        (Cell::Json(json!(providers)), json!(providers)),
        text_or_null(row.totp.clone()),
        num_cell(row.backup_left),
        num_cell(row.passkeys),
        num_cell(row.active_sessions),
        time_cell(row.disabled_at),
        time_cell(row.imported_at),
        time_cell(row.last_sign_in_at),
    ]
}

fn session_cells(row: &SessionRow) -> Vec<(Cell, Value)> {
    vec![
        text_or_null(Some(row.id.clone())),
        user_id_cell(&row.user_id),
        time_cell(Some(row.created_at)),
        time_cell(Some(row.expires_at)),
        time_cell(row.revoked_at),
        time_cell(row.last_used_at),
        text_or_null(Some(row.state().to_string())),
    ]
}

const SESSION_SELECT: &str = "SELECT s.id, s.user_id, s.created_at, s.expires_at, s.revoked_at, \
    (SELECT max(r.last_used) FROM auth_refresh_tokens r WHERE r.session_id = s.id) AS last_used_at, \
    (s.expires_at <= now()) AS expired FROM auth_sessions s";

async fn load_sessions(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    after: Option<&str>,
    desc: bool,
    fetch: i64,
    filter: &Where,
) -> Result<Vec<SessionRow>, sqlx::Error> {
    let (cmp, dir) = if desc { ("<", "DESC") } else { (">", "ASC") };
    let sql = format!(
        "{SESSION_SELECT} WHERE ($1::text IS NULL OR s.id COLLATE \"C\" {cmp} $1) \
           AND ($2::text IS NULL OR s.id = $2) AND ($3::text IS NULL OR s.user_id = $3) \
         ORDER BY s.id COLLATE \"C\" {dir} LIMIT $4"
    );
    sqlx::query_as::<_, SessionRow>(&sql)
        .bind(after)
        .bind(filter.id.as_deref())
        .bind(filter.user_id.as_deref())
        .bind(fetch)
        .fetch_all(&mut **tx)
        .await
}

/// Page of a redacted table. Sorted only by `id`; the cursor belongs to this view.
pub async fn rows(engine: &Engine, table: &str, req: &RowsRequest) -> Result<RowsResponse, BrowseFail> {
    let started = Instant::now();
    let (pool, keys) = (engine.pool(), engine.handle_keys());
    let filter = parse_filters(keys, table, &req.filters, req.tenant_id.as_deref())?;
    if !PAGE_SIZES.contains(&req.limit) {
        return Err(invalid("limit must be 50, 100, 250 or 500"));
    }
    let dir = match &req.sort {
        None => Dir::Asc,
        Some(sort) if sort.column == "id" => sort.dir,
        Some(_) => return Err(invalid("only sorting by id is supported")),
    };
    let all = columns_of(table);
    let picked: Vec<usize> = match &req.columns {
        None => (0..all.len()).collect(),
        Some(names) => {
            let mut out = Vec::new();
            for name in names {
                let Some(idx) = all.iter().position(|item| item.name == name) else {
                    return Err(BrowseFail::Api(ApiError::new(ErrorCode::UnknownColumn, "unknown column")));
                };
                if !out.contains(&idx) {
                    out.push(idx);
                }
            }
            out
        }
    };
    let hash = filters_hash(&req.filters, None);
    let after = match req.cursor.as_deref() {
        None => None,
        Some(raw) => Some(cursor_after(keys, raw, table, dir, &hash)?),
    };
    let fetch = i64::from(req.limit) + 1;
    let desc = dir == Dir::Desc;
    let mut tx = begin(pool).await?;
    let mut page: Vec<(String, Vec<(Cell, Value)>)> = if table == USERS {
        let query = UserQuery {
            after: after.as_deref(),
            desc,
            fetch,
            email: None,
            user_id: filter.id.as_deref(),
        };
        load_users(&mut *tx, &query)
            .await
            .map_err(db_fail)?
            .iter()
            .map(|row| (user_ref(keys, &row.user_id), user_cells(row)))
            .collect()
    } else {
        load_sessions(&mut tx, after.as_deref(), desc, fetch, &filter)
            .await
            .map_err(db_fail)?
            .iter()
            .map(|row| (row.id.clone(), session_cells(row)))
            .collect()
    };
    tx.commit().await.map_err(db_fail)?;
    let more = page.len() > usize::from(req.limit);
    page.truncate(usize::from(req.limit));
    let next_cursor = if more { page.last().map(|(id, _)| cursor_text(table, dir, &hash, id)) } else { None };
    let rows = page
        .into_iter()
        .map(|(id, cells)| {
            let mut cells: Vec<Option<Cell>> = cells.into_iter().map(|(cell, _)| Some(cell)).collect();
            DataRow { id, cells: picked.iter().map(|idx| cells[*idx].take().unwrap_or(Cell::Null)).collect() }
        })
        .collect();
    Ok(RowsResponse {
        columns: picked.iter().map(|idx| all[*idx].name.to_string()).collect(),
        rows,
        next_cursor,
        elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
}

/// One row. `values` carries the email preview, not the address. `version` is 0:
/// a redacted row is not editable.
pub async fn row(engine: &Engine, table: &str, id: &str) -> Result<RowResponse, BrowseFail> {
    let (pool, keys) = (engine.pool(), engine.handle_keys());
    let not_found = || BrowseFail::Api(ApiError::new(ErrorCode::RowNotFound, "the row is not there"));
    let id: &str = &resolve_user_ref(keys, id);
    if id.is_empty() || id.len() > 256 || id.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
        return Err(not_found());
    }
    let mut tx = begin(pool).await?;
    let found: Option<Vec<(Cell, Value)>> = if table == USERS {
        let query = UserQuery { after: None, desc: false, fetch: 1, email: None, user_id: Some(id) };
        load_users(&mut *tx, &query).await.map_err(db_fail)?.first().map(user_cells)
    } else {
        let filter = Where { id: Some(id.to_string()), user_id: None };
        load_sessions(&mut tx, None, false, 1, &filter)
            .await
            .map_err(db_fail)?
            .first()
            .map(session_cells)
    };
    tx.commit().await.map_err(db_fail)?;
    let Some(cells) = found else {
        return Err(not_found());
    };
    let mut values = Map::new();
    for (item, (_, value)) in columns_of(table).iter().zip(cells) {
        values.insert(item.name.to_string(), value);
    }
    // The row id is the same as on the page: a handle if the user id contains `@`.
    let row_id = if table == USERS { user_ref(keys, id) } else { id.to_string() };
    Ok(RowResponse { id: row_id, tenant_id: String::new(), values, bytes: 0, version: 0 })
}

/// Exact count with the same limit as the rest of the browser. `estimate` counts too.
pub async fn count(engine: &Engine, table: &str, req: &CountRequest) -> Result<CountResponse, BrowseFail> {
    let (pool, keys) = (engine.pool(), engine.handle_keys());
    let filter = parse_filters(keys, table, &req.filters, req.tenant_id.as_deref())?;
    let scan = i64::try_from(EXACT_COUNT_CAP + 1).unwrap_or(i64::MAX);
    let mut tx = begin(pool).await?;
    let counted: i64 = if table == USERS {
        sqlx::query_scalar(
            "SELECT count(*) FROM (SELECT user_id FROM ( \
               SELECT user_id FROM auth_verified_emails UNION SELECT user_id FROM auth_passwords \
               UNION SELECT user_id FROM auth_accounts UNION SELECT user_id FROM auth_users) ids \
             WHERE $1::text IS NULL OR user_id = $1 LIMIT $2) capped",
        )
        .bind(filter.id.as_deref())
        .bind(scan)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_fail)?
    } else {
        sqlx::query_scalar(
            "SELECT count(*) FROM (SELECT 1 FROM auth_sessions s \
             WHERE ($1::text IS NULL OR s.id = $1) AND ($2::text IS NULL OR s.user_id = $2) LIMIT $3) capped",
        )
        .bind(filter.id.as_deref())
        .bind(filter.user_id.as_deref())
        .bind(scan)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_fail)?
    };
    tx.commit().await.map_err(db_fail)?;
    let counted = u64::try_from(counted).unwrap_or(0);
    Ok(if counted > EXACT_COUNT_CAP {
        CountResponse { value: Some(EXACT_COUNT_CAP), exact: true, capped: true }
    } else {
        CountResponse { value: Some(counted), exact: true, capped: false }
    })
}

/// `POST …/reveal` with `{"id","column"}`. Only `_auth.users` + `email` (the primary address).
/// The `admin_action` (`via: data_browser`) is written before responding.
pub async fn reveal(
    engine: &Engine,
    table: &str,
    body: &Value,
    actor: Map<String, Value>,
) -> Result<Value, BrowseFail> {
    let (pool, keys) = (engine.pool(), engine.handle_keys());
    let Some(map) = body.as_object() else {
        return Err(invalid("expected {\"id\",\"column\"}"));
    };
    let id = map.get("id").and_then(Value::as_str).map(|id| resolve_user_ref(keys, id));
    let column = map.get("column").and_then(Value::as_str);
    let (Some(id), Some("email")) = (id.as_deref(), column) else {
        return Err(invalid("only email on _auth.users can be revealed"));
    };
    if map.len() != 2 || table != USERS || !crate::auth_session::valid_user(id) {
        return Err(invalid("only email on _auth.users can be revealed"));
    }
    let exists = crate::auth_admin::user_exists(pool, id).await.map_err(db_fail)?;
    if !exists {
        return Err(BrowseFail::Api(ApiError::new(ErrorCode::RowNotFound, "the row is not there")));
    }
    let emails = crate::auth_admin::reveal_emails(pool, id, actor, "data_browser", true)
        .await
        .map_err(|()| {
            eprintln!("data browser: reveal: could not write the audit record");
            BrowseFail::Internal
        })?;
    Ok(json!({ "cell": emails.into_iter().next() }))
}
