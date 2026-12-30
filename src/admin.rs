//! Administration API (`/admin/*`) for the remote CLI and a future dashboard.
//!
//! `VITRAL_ADMIN_TOKEN` (16 characters or more) enables it; without it the routes do not exist (404).
//! It is required as `Authorization: Bearer <token>`. Never from a browser with user
//! credentials: there is no CORS. Neither a `vtk_` key, nor a `vak_`, nor a JWT gets through here. `/admin/data/*`
//! is the exception: it also accepts a live `vak_` (`databrowse`). `/admin/auth/*` accepts a
//! `vak_` with `auth:admin` (`auth_admin`). `/admin/admin-keys` does not.

use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::json;

use crate::subscribe::Engine;

pub const TOKEN_VAR: &str = "VITRAL_ADMIN_TOKEN";

/// With a token configured (16 characters or more), the `/admin/*` routes are mounted.
pub fn enabled(engine: &Engine) -> bool {
    configured_token(engine).is_some()
}

/// The token this engine started with. A short one is treated as not configured.
fn configured_token(engine: &Engine) -> Option<&str> {
    engine.auth_admin_config().admin_token.as_deref().filter(|token| token.len() >= 16)
}

/// Public development value of `VITRAL_ADMIN_TOKEN`. The engine refuses to start
/// with this token when bound to a non-loopback address.
pub const DEV_ADMIN_TOKEN: &str = "vitral-dev-admin-token-do-not-use";

/// True when `bind` (the `VITRAL_BIND` host, without a port) is a loopback address.
pub fn bind_is_loopback(bind: &str) -> bool {
    let host = bind.trim().trim_matches(|c| c == '[' || c == ']');
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Error if `token` is the public development admin token and `bind` is not loopback.
pub fn check_dev_admin_bind(bind: &str, token: Option<&str>) -> Result<(), String> {
    match token {
        Some(token) if token == DEV_ADMIN_TOKEN && !bind_is_loopback(bind) => Err(format!(
            "VITRAL_ADMIN_TOKEN is the public development secret; the engine will not start with it when bound to {bind}. Bind 127.0.0.1 (the default) or set a unique token of 16 or more characters."
        )),
        _ => Ok(()),
    }
}

/// The text after `Bearer ` (exact match, like the rest of `/admin`). Empty if the header is missing.
pub(crate) fn bearer_token(headers: &HeaderMap) -> &str {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("")
}

pub(crate) fn allowed(engine: &Engine, headers: &HeaderMap) -> Result<(), Box<Response>> {
    use sha2::{Digest, Sha256};
    use subtle::ConstantTimeEq;
    let Some(token) = configured_token(engine) else {
        return Err(Box::new(StatusCode::NOT_FOUND.into_response()));
    };
    let given = bearer_token(headers);
    // The SHA-256 digests are compared (always the same length), so timing does not reveal the token length.
    let (want, got) = (Sha256::digest(token.as_bytes()), Sha256::digest(given.as_bytes()));
    if bool::from(want.as_slice().ct_eq(got.as_slice())) {
        Ok(())
    } else {
        let mut res = StatusCode::UNAUTHORIZED.into_response();
        res.headers_mut().insert(header::WWW_AUTHENTICATE, header::HeaderValue::from_static("Bearer"));
        Err(Box::new(res))
    }
}

fn fail(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

/// `GET /admin/env`: names, source and date. Never values.
pub async fn env_list(State(engine): State<Arc<Engine>>, headers: HeaderMap) -> Response {
    if let Err(res) = allowed(&engine, &headers) {
        return *res;
    }
    match crate::envvars::list(engine.pool()).await {
        Ok(entries) => Json(json!({ "vars": entries })).into_response(),
        Err(err) => {
            eprintln!("admin env list: {err}");
            fail(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
}

/// `GET /admin/env/{name}`: the value the scene sees.
pub async fn env_get(
    State(engine): State<Arc<Engine>>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(res) = allowed(&engine, &headers) {
        return *res;
    }
    if let Err(err) = crate::envvars::validate_name(&name) {
        return fail(StatusCode::BAD_REQUEST, &err);
    }
    match engine.env_snapshot().vars.get(&name) {
        Some((value, source)) => {
            let mut res = Json(json!({ "name": name, "value": value, "source": source.as_str() })).into_response();
            res.headers_mut().insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
            res
        }
        None => fail(StatusCode::NOT_FOUND, "does not exist"),
    }
}

/// `PUT /admin/env/{name}` with `{"value": "..."}`.
pub async fn env_put(
    State(engine): State<Arc<Engine>>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Err(res) = allowed(&engine, &headers) {
        return *res;
    }
    let bytes = match crate::http_api::read_limited(&headers, body).await {
        Ok(bytes) => bytes,
        Err(crate::http_api::ReadFail::TooLarge) => return fail(StatusCode::PAYLOAD_TOO_LARGE, "body too large"),
        Err(crate::http_api::ReadFail::Bad) => return fail(StatusCode::BAD_REQUEST, "invalid body"),
    };
    let value = match serde_json::from_slice::<serde_json::Value>(&bytes) {
        Ok(v) => match v.get("value").and_then(|v| v.as_str()) {
            Some(s) => s.to_string(),
            None => return fail(StatusCode::BAD_REQUEST, "expected {\"value\": string}"),
        },
        Err(_) => return fail(StatusCode::BAD_REQUEST, "invalid JSON"),
    };
    // Caller mistakes (name, size, caps) are 400; anything else is 500 without details.
    if let Err(err) = crate::envvars::validate_name(&name).and_then(|_| crate::envvars::validate_value(&name, &value)) {
        return fail(StatusCode::BAD_REQUEST, &err);
    }
    if let Err(err) = crate::envvars::set_as(
        engine.pool(),
        &engine.auth_admin_config().master_key,
        &name,
        &value,
    )
    .await
    {
        if crate::envvars::is_limit_error(&err) {
            return fail(StatusCode::BAD_REQUEST, &err);
        }
        eprintln!("admin env set: {err}");
        return fail(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
    }
    applied(&engine, "set").await
}

/// `DELETE /admin/env/{name}`: removes the variable from the table (a container variable stays).
pub async fn env_delete(
    State(engine): State<Arc<Engine>>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(res) = allowed(&engine, &headers) {
        return *res;
    }
    if let Err(err) = crate::envvars::validate_name(&name) {
        return fail(StatusCode::BAD_REQUEST, &err);
    }
    match crate::envvars::unset(engine.pool(), &name).await {
        Ok(true) => applied(&engine, "unset").await,
        Ok(false) => fail(StatusCode::NOT_FOUND, "it is not in the table"),
        Err(err) => {
            eprintln!("admin env unset: {err}");
            fail(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
}

/// The change is already in the table; this replica installs it before responding (it does not wait
/// for the NOTIFY). If it cannot, 500: the change stays saved and the next reload picks it up.
async fn applied(engine: &Arc<Engine>, what: &str) -> Response {
    match engine.reload_env().await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => {
            eprintln!("admin env {what}: saved, but could not be installed: {err}");
            fail(StatusCode::INTERNAL_SERVER_ERROR, "saved; could not be applied on this replica")
        }
    }
}

#[derive(serde::Deserialize, Default)]
pub struct LogsParams {
    function: Option<String>,
    tenant: Option<String>,
    level: Option<String>,
    /// `30m`, `2h`, `7d` or RFC 3339.
    since: Option<String>,
    /// Only rows with a greater `id`.
    after: Option<i64>,
    limit: Option<i64>,
    /// `1`: NDJSON that stays open and sends each new line.
    follow: Option<String>,
}

fn logs_filter(p: &LogsParams) -> Result<crate::logs::Filter, String> {
    let level = match p.level.as_deref() {
        None | Some("") => None,
        Some(text) => Some(
            crate::logs::Level::parse(text).ok_or_else(|| format!("level: {text:?} (debug, log, info, warn, error)"))?,
        ),
    };
    let since_ms = match p.since.as_deref() {
        None | Some("") => None,
        Some(text) => Some(crate::logs::parse_since(text)?),
    };
    Ok(crate::logs::Filter {
        function: p.function.clone().filter(|s| !s.is_empty()),
        tenant: p.tenant.clone().filter(|s| !s.is_empty()),
        level,
        since_ms,
        after_id: p.after,
        limit: p.limit.unwrap_or(100),
        settled: false,
    })
}

/// `GET /admin/logs`: `console.*` lines from functions (with variable values already removed).
/// With `follow=1`, NDJSON: first the last `limit` lines, then each new line (polling every half
/// second) until the client disconnects.
pub async fn logs(
    State(engine): State<Arc<Engine>>,
    headers: HeaderMap,
    axum::extract::Query(params): axum::extract::Query<LogsParams>,
) -> Response {
    if let Err(res) = allowed(&engine, &headers) {
        return *res;
    }
    let mut filter = match logs_filter(&params) {
        Ok(filter) => filter,
        Err(err) => return fail(StatusCode::BAD_REQUEST, &err),
    };
    let follow = matches!(params.follow.as_deref(), Some("1" | "true" | "yes"));
    // When following, the first page also contains only settled rows: the cursor never skips a
    // row that is not visible yet, and never repeats one already sent.
    filter.settled = follow;
    let first = match crate::logs::query(engine.pool(), &filter).await {
        Ok(page) => page,
        Err(err) => {
            eprintln!("admin logs: {err}");
            return fail(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
        }
    };
    if !follow {
        let mut res = Json(json!({ "logs": first.rows })).into_response();
        res.headers_mut().insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
        return res;
    }
    filter.after_id = Some(first.cursor);
    filter.since_ms = None;
    filter.limit = 1000;
    let pool = engine.pool().clone();
    let head = futures_util::stream::iter(vec![Ok::<_, std::convert::Infallible>(ndjson(&first.rows))]);
    let tail = futures_util::stream::unfold(Some((pool, filter)), |state| async move {
        let (pool, mut filter) = state?;
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            match crate::logs::query(&pool, &filter).await {
                Ok(page) => {
                    filter.after_id = Some(page.cursor);
                    if page.rows.is_empty() {
                        continue;
                    }
                    return Some((Ok(ndjson(&page.rows)), Some((pool, filter))));
                }
                Err(err) => {
                    // An error is not mistaken for "up to date": the last line is `{"error": ...}` and the stream closes.
                    eprintln!("admin logs follow: {err}");
                    return Some((Ok("{\"error\":\"internal error\"}\n".to_string()), None));
                }
            }
        }
    });
    let body = Body::from_stream(futures_util::StreamExt::chain(head, tail));
    let mut res = Response::new(body);
    res.headers_mut().insert(header::CONTENT_TYPE, header::HeaderValue::from_static("application/x-ndjson"));
    res.headers_mut().insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
    res
}

fn ndjson(rows: &[crate::logs::Entry]) -> String {
    let mut out = String::new();
    for row in rows {
        out.push_str(&serde_json::to_string(row).unwrap_or_default());
        out.push('\n');
    }
    out
}

/// A key without the hash, as `vitral keys list` shows it.
fn key_json(row: &crate::apikeys::KeyInfo) -> serde_json::Value {
    json!({
        "id": row.id,
        "project": row.project,
        "name": row.name,
        "prefix": row.prefix,
        "tenant": row.tenant_id,
        "createdAt": row.created_at.to_rfc3339(),
        "revokedAt": row.revoked_at.map(|at| at.to_rfc3339()),
        "lastUsedAt": row.last_used_at.map(|at| at.to_rfc3339()),
    })
}

/// `apikeys` errors caused by the caller get their own status; anything else is 500 without details.
fn key_error(what: &str, err: &str) -> Response {
    use crate::apikeys::{ERR_AMBIGUOUS, ERR_INVALID_NAME, ERR_INVALID_TENANT, ERR_NAME_TAKEN, ERR_NOT_FOUND};
    match err {
        ERR_INVALID_NAME | ERR_INVALID_TENANT => fail(StatusCode::BAD_REQUEST, err),
        ERR_NAME_TAKEN | ERR_AMBIGUOUS => fail(StatusCode::CONFLICT, err),
        ERR_NOT_FOUND => fail(StatusCode::NOT_FOUND, err),
        _ => {
            eprintln!("admin keys {what}: {err}");
            fail(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
}

/// `GET /admin/keys`: what `apikeys::list` returns (active and revoked). Never the hash or the plaintext.
pub async fn keys_list(State(engine): State<Arc<Engine>>, headers: HeaderMap) -> Response {
    if let Err(res) = allowed(&engine, &headers) {
        return *res;
    }
    match crate::apikeys::list(engine.pool()).await {
        Ok(rows) => {
            let keys: Vec<_> = rows.iter().map(key_json).collect();
            let mut res = Json(json!({ "keys": keys })).into_response();
            res.headers_mut().insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
            res
        }
        Err(err) => key_error("list", &err),
    }
}

/// `POST /admin/keys` with `{"name": "...", "tenant"?: "..."}`: 201 with the key plaintext, which
/// is shown only this once (like `vitral keys create NAME [--tenant T]`).
pub async fn keys_create(State(engine): State<Arc<Engine>>, headers: HeaderMap, body: Body) -> Response {
    if let Err(res) = allowed(&engine, &headers) {
        return *res;
    }
    let bytes = match crate::http_api::read_limited(&headers, body).await {
        Ok(bytes) => bytes,
        Err(crate::http_api::ReadFail::TooLarge) => return fail(StatusCode::PAYLOAD_TOO_LARGE, "body too large"),
        Err(crate::http_api::ReadFail::Bad) => return fail(StatusCode::BAD_REQUEST, "invalid body"),
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return fail(StatusCode::BAD_REQUEST, "invalid JSON");
    };
    const SHAPE: &str = "expected {\"name\": string, \"tenant\"?: string}";
    let Some(name) = value.get("name").and_then(|v| v.as_str()) else {
        return fail(StatusCode::BAD_REQUEST, SHAPE);
    };
    let tenant = match value.get("tenant") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(t)) => Some(t.as_str()),
        Some(_) => return fail(StatusCode::BAD_REQUEST, SHAPE),
    };
    match crate::apikeys::create_scoped(engine.pool(), name, tenant).await {
        Ok(issued) => {
            let body = json!({
                "id": issued.id,
                "name": issued.name,
                "prefix": issued.prefix,
                "key": issued.plaintext,
            });
            let mut res = (StatusCode::CREATED, Json(body)).into_response();
            res.headers_mut().insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
            res
        }
        Err(err) => key_error("create", &err),
    }
}

/// `DELETE /admin/keys/{nameOrId}`: `apikeys::revoke` (sends `NOTIFY keys_revoked`). Returns the
/// revoked key; revoking again by id does not change the date.
pub async fn keys_revoke(
    State(engine): State<Arc<Engine>>,
    Path(name_or_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(res) = allowed(&engine, &headers) {
        return *res;
    }
    match crate::apikeys::revoke(engine.pool(), &name_or_id).await {
        Ok(row) => Json(key_json(&row)).into_response(),
        Err(err) => key_error("revoke", &err),
    }
}

/// A `vak_` without the hash, as `vitral admin-keys list` shows it.
fn admin_key_json(row: &crate::adminkeys::KeyInfo) -> serde_json::Value {
    json!({
        "id": row.id,
        "name": row.name,
        "prefix": row.prefix,
        "scopes": row.scopes,
        "createdAt": row.created_at.to_rfc3339(),
        "revokedAt": row.revoked_at.map(|at| at.to_rfc3339()),
    })
}

fn admin_key_error(what: &str, err: &str) -> Response {
    use crate::adminkeys::{
        ERR_AMBIGUOUS, ERR_INVALID_NAME, ERR_INVALID_SCOPE, ERR_NAME_TAKEN, ERR_NOT_FOUND,
    };
    match err {
        ERR_INVALID_NAME | ERR_INVALID_SCOPE => fail(StatusCode::BAD_REQUEST, err),
        ERR_NAME_TAKEN | ERR_AMBIGUOUS => fail(StatusCode::CONFLICT, err),
        ERR_NOT_FOUND => fail(StatusCode::NOT_FOUND, err),
        _ => {
            eprintln!("admin admin-keys {what}: {err}");
            fail(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
}

/// `GET /admin/admin-keys`: active and revoked. Never the hash or the plaintext. Admin token only.
pub async fn admin_keys_list(State(engine): State<Arc<Engine>>, headers: HeaderMap) -> Response {
    if let Err(res) = allowed(&engine, &headers) {
        return *res;
    }
    match crate::adminkeys::list(engine.pool()).await {
        Ok(rows) => {
            let keys: Vec<_> = rows.iter().map(admin_key_json).collect();
            let mut res = Json(json!({ "adminKeys": keys })).into_response();
            res.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("no-store"),
            );
            res
        }
        Err(err) => admin_key_error("list", &err),
    }
}

/// `POST /admin/admin-keys` with `{"name","scope"}`: 201 with the plaintext, shown only this once.
/// `scope` is `data:read`, `data:write` or `auth:admin`. Admin token only: a `vak_` cannot mint keys.
pub async fn admin_keys_create(
    State(engine): State<Arc<Engine>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Err(res) = allowed(&engine, &headers) {
        return *res;
    }
    let bytes = match crate::http_api::read_limited(&headers, body).await {
        Ok(bytes) => bytes,
        Err(crate::http_api::ReadFail::TooLarge) => {
            return fail(StatusCode::PAYLOAD_TOO_LARGE, "body too large");
        }
        Err(crate::http_api::ReadFail::Bad) => {
            return fail(StatusCode::BAD_REQUEST, "invalid body");
        }
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return fail(StatusCode::BAD_REQUEST, "invalid JSON");
    };
    const SHAPE: &str =
        "expected {\"name\": string, \"scope\": \"data:read\" | \"data:write\" | \"auth:admin\"}";
    let Some(name) = value.get("name").and_then(|v| v.as_str()) else {
        return fail(StatusCode::BAD_REQUEST, SHAPE);
    };
    let Some(scope) = value.get("scope").and_then(|v| v.as_str()) else {
        return fail(StatusCode::BAD_REQUEST, SHAPE);
    };
    match crate::adminkeys::create(engine.pool(), name, scope).await {
        Ok(issued) => {
            let body = json!({
                "id": issued.id,
                "name": issued.name,
                "prefix": issued.prefix,
                "scopes": issued.scopes,
                "key": issued.plaintext,
            });
            let mut res = (StatusCode::CREATED, Json(body)).into_response();
            res.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("no-store"),
            );
            res
        }
        Err(err) => admin_key_error("create", &err),
    }
}

/// `DELETE /admin/admin-keys/{nameOrId}`: revokes immediately. The next read with that `vak_` gets 401.
pub async fn admin_keys_revoke(
    State(engine): State<Arc<Engine>>,
    Path(name_or_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(res) = allowed(&engine, &headers) {
        return *res;
    }
    match crate::adminkeys::revoke(engine.pool(), &name_or_id).await {
        Ok(row) => {
            let mut res = Json(admin_key_json(&row)).into_response();
            res.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("no-store"),
            );
            res
        }
        Err(err) => admin_key_error("revoke", &err),
    }
}

fn reader_json(row: &crate::sqlread::ReaderRow) -> serde_json::Value {
    json!({
        "role": row.role,
        "tenants": row.tenants,
        "allowedIps": row.allowed_ips,
        "createdAt": row.created_at.to_rfc3339(),
        "roleExists": row.exists,
        "login": row.login,
    })
}

fn reader_error(what: &str, err: crate::sqlread::ReaderError) -> Response {
    use crate::sqlread::ReaderError;
    match err {
        ReaderError::Invalid(m) => fail(StatusCode::BAD_REQUEST, &m),
        ReaderError::Exists(m) => fail(StatusCode::CONFLICT, &m),
        ReaderError::NotFound(m) => fail(StatusCode::NOT_FOUND, &m),
        ReaderError::Unhardened(m) => fail(StatusCode::CONFLICT, &m),
        ReaderError::Internal(m) => {
            eprintln!("admin sql-readers {what}: {m}");
            fail(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
}

fn no_store(mut res: Response) -> Response {
    res.headers_mut().insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
    res
}

async fn read_json(headers: &HeaderMap, body: Body) -> Result<serde_json::Value, Box<Response>> {
    let bytes = match crate::http_api::read_limited(headers, body).await {
        Ok(bytes) => bytes,
        Err(crate::http_api::ReadFail::TooLarge) => return Err(Box::new(fail(StatusCode::PAYLOAD_TOO_LARGE, "body too large"))),
        Err(crate::http_api::ReadFail::Bad) => return Err(Box::new(fail(StatusCode::BAD_REQUEST, "invalid body"))),
    };
    serde_json::from_slice(&bytes).map_err(|_| Box::new(fail(StatusCode::BAD_REQUEST, "invalid JSON")))
}

/// An optional array of strings: missing or null is `None`.
fn string_list(value: Option<&serde_json::Value>) -> Result<Option<Vec<String>>, ()> {
    match value {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .map(|item| item.as_str().map(str::to_string).ok_or(()))
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(_) => Err(()),
    }
}

/// `GET /admin/sql-readers`: the SQL readers (see `docs/operations/sql-read.md`). Never passwords.
pub async fn sql_readers_list(State(engine): State<Arc<Engine>>, headers: HeaderMap) -> Response {
    if let Err(res) = allowed(&engine, &headers) {
        return *res;
    }
    let rows = match crate::sqlread::list_readers(engine.pool()).await {
        Ok(rows) => rows,
        Err(err) => return reader_error("list", err),
    };
    let hardening = match crate::sqlharden::check(engine.pool()).await {
        Ok(state) => json!({ "status": state.status(), "missing": state.missing }),
        Err(err) => return reader_error("list", crate::sqlread::ReaderError::Internal(err)),
    };
    let readers: Vec<_> = rows.iter().map(reader_json).collect();
    no_store(Json(json!({ "readers": readers, "hardening": hardening })).into_response())
}

/// `POST /admin/sql-readers` with `{"name", "tenants"?, "allowedIps"?, "connections"?}`: 201 with the
/// password, which is shown only this once (like `vitral sql readers create`).
pub async fn sql_readers_create(State(engine): State<Arc<Engine>>, headers: HeaderMap, body: Body) -> Response {
    if let Err(res) = allowed(&engine, &headers) {
        return *res;
    }
    let value = match read_json(&headers, body).await {
        Ok(value) => value,
        Err(res) => return *res,
    };
    const SHAPE: &str =
        "expected {\"name\": string, \"tenants\"?: string[], \"allowedIps\"?: string[], \"connections\"?: number}";
    let Some(name) = value.get("name").and_then(|v| v.as_str()) else {
        return fail(StatusCode::BAD_REQUEST, SHAPE);
    };
    let Ok(tenants) = string_list(value.get("tenants")) else {
        return fail(StatusCode::BAD_REQUEST, SHAPE);
    };
    let Ok(ips) = string_list(value.get("allowedIps")) else {
        return fail(StatusCode::BAD_REQUEST, SHAPE);
    };
    let connections = match value.get("connections") {
        None | Some(serde_json::Value::Null) => crate::sqlread::DEFAULT_CONNECTIONS,
        Some(v) => match v.as_i64().and_then(|n| i32::try_from(n).ok()) {
            Some(n) => n,
            None => return fail(StatusCode::BAD_REQUEST, SHAPE),
        },
    };
    let registry = engine.registry_snapshot();
    let ips = ips.unwrap_or_default();
    match crate::sqlread::create_reader(engine.pool(), &registry, name, tenants, &ips, connections).await {
        Ok(issued) => {
            let body = json!({
                "role": issued.role,
                "password": issued.password,
                "database": issued.database,
                "schema": issued.schema,
                "tenants": issued.tenants,
                "allowedIps": issued.allowed_ips,
                "connections": issued.connections,
                "skipped": issued.skipped,
            });
            no_store((StatusCode::CREATED, Json(body)).into_response())
        }
        Err(err) => reader_error("create", err),
    }
}

/// `PUT /admin/sql-readers/{name}/allowed-ips` with `{"allowedIps": [...]}`: changes the networks
/// from which the SQL gateway lets the reader in. `[]` closes it.
pub async fn sql_readers_allow(
    State(engine): State<Arc<Engine>>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Err(res) = allowed(&engine, &headers) {
        return *res;
    }
    let value = match read_json(&headers, body).await {
        Ok(value) => value,
        Err(res) => return *res,
    };
    let Ok(Some(ips)) = string_list(value.get("allowedIps")) else {
        return fail(StatusCode::BAD_REQUEST, "expected {\"allowedIps\": string[]}");
    };
    match crate::sqlread::set_reader_ips(engine.pool(), &name, &ips).await {
        Ok(row) => no_store(Json(reader_json(&row)).into_response()),
        Err(err) => reader_error("allow", err),
    }
}

/// `DELETE /admin/sql-readers/{name}`: revokes the reader and drops its role (short name or role name).
pub async fn sql_readers_revoke(
    State(engine): State<Arc<Engine>>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(res) = allowed(&engine, &headers) {
        return *res;
    }
    match crate::sqlread::revoke_reader(engine.pool(), &name).await {
        Ok(role) => Json(json!({ "role": role, "revoked": true })).into_response(),
        Err(err) => reader_error("revoke", err),
    }
}

/// This engine's export in progress. Released when the download finishes or is cut off.
struct ExportSlot(Arc<std::sync::atomic::AtomicBool>);

impl ExportSlot {
    fn take(flag: Arc<std::sync::atomic::AtomicBool>) -> Option<Self> {
        use std::sync::atomic::Ordering;
        flag.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self(flag))
    }
}

impl Drop for ExportSlot {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

/// The temporary `.export-*.zip` (and the `.zip.part` that `transfer::export` leaves while writing).
/// Both are deleted on drop: on success, on error, and if the task dies.
struct ExportFile(std::path::PathBuf);

impl Drop for ExportFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(self.0.with_extension("zip.part"));
    }
}

#[derive(serde::Deserialize, Default)]
pub struct ExportParams {
    tenant: Option<String>,
}

/// `GET /admin/export[?tenant=t]`: the same ZIP as `vitral export`, taken from the engine that is
/// already running (it does not start another one with scenes that might not match this
/// deployment). One at a time per engine: the second gets 409.
pub async fn export(
    State(engine): State<Arc<Engine>>,
    headers: HeaderMap,
    axum::extract::Query(params): axum::extract::Query<ExportParams>,
) -> Response {
    if let Err(res) = allowed(&engine, &headers) {
        return *res;
    }
    let tenant = params.tenant.filter(|t| !t.is_empty());
    let Some(slot) = ExportSlot::take(engine.export_busy()) else {
        return fail(StatusCode::CONFLICT, "an export is already in progress");
    };
    let dir = crate::backup::dir_from_env();
    if let Err(err) = std::fs::create_dir_all(&dir) {
        eprintln!("admin export: {}: {err}", dir.display());
        return fail(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
    }
    let temp = ExportFile(dir.join(format!(".export-{}.zip", ulid::Ulid::new())));
    // In a separate task: if the client disconnects while the ZIP is being built, the task finishes
    // on its own, and dropping `temp` and `slot` deletes the temporary file and lets the next one in.
    let task_engine = engine.clone();
    let job = tokio::spawn(async move {
        let out = crate::transfer::export(&task_engine, &temp.0, tenant.as_deref()).await;
        (out, temp, slot)
    });
    let (out, temp, slot) = match job.await {
        Ok(done) => done,
        Err(err) => {
            eprintln!("admin export: the task died: {err}");
            return fail(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
        }
    };
    if let Err(err) = out {
        eprintln!("admin export: {err}");
        if crate::auth_area::is_export_blocked(&err) {
            return fail(StatusCode::BAD_REQUEST, &err);
        }
        return fail(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
    }
    let opened = std::fs::File::open(&temp.0).and_then(|file| Ok((file.metadata()?.len(), file)));
    // The file is deleted right away: the open descriptor keeps reading it (Linux). That way an
    // interrupted download leaves no `.export-*` behind.
    drop(temp);
    let (len, file) = match opened {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!("admin export: opening the ZIP: {err}");
            return fail(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
        }
    };
    let chunks = futures_util::stream::unfold(Some((tokio::fs::File::from_std(file), slot)), |state| async move {
        use tokio::io::AsyncReadExt;
        let (mut file, slot) = state?;
        let mut buf = vec![0u8; 64 * 1024];
        match file.read(&mut buf).await {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok(buf), Some((file, slot))))
            }
            Err(err) => Some((Err(err), None)),
        }
    });
    let mut res = Response::new(Body::from_stream(chunks));
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, header::HeaderValue::from_static("application/zip"));
    h.insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
    h.insert(
        header::CONTENT_DISPOSITION,
        header::HeaderValue::from_static("attachment; filename=\"vitral-export.zip\""),
    );
    h.insert(header::CONTENT_LENGTH, header::HeaderValue::from(len));
    res
}

/// `POST /admin/external-write` with `{"table", "tenantId"?, "ids"?, "rebuild"?}`: says that rows
/// of a document table changed without the capture seeing it (`exthint.rs`). 200
/// `{"commit", "scope"}`; 409 when `VITRAL_EXTERNAL_WRITES` is off. Beta.
pub async fn external_write(
    State(engine): State<Arc<Engine>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Err(res) = allowed(&engine, &headers) {
        return *res;
    }
    if !engine.ext_enabled() {
        return fail(
            StatusCode::CONFLICT,
            "writes made directly in Postgres are off (set VITRAL_EXTERNAL_WRITES)",
        );
    }
    let bytes = match crate::http_api::read_limited(&headers, body).await {
        Ok(bytes) => bytes,
        Err(crate::http_api::ReadFail::TooLarge) => {
            return fail(StatusCode::PAYLOAD_TOO_LARGE, "body too large");
        }
        Err(crate::http_api::ReadFail::Bad) => {
            return fail(StatusCode::BAD_REQUEST, "invalid body");
        }
    };
    let request = match crate::exthint::parse(&bytes) {
        Ok(request) => request,
        Err(message) => return fail(StatusCode::BAD_REQUEST, &message),
    };
    match crate::exthint::announce(engine.pool(), engine.live_notify(), &request).await {
        Ok(written) => {
            // The table name and the scope only: never ids or document contents.
            eprintln!(
                "vitral: external write announced: table {} scope {}",
                crate::envvars::logged(&request.table),
                written.reach.as_str()
            );
            let body = json!({ "commit": written.commit, "scope": written.reach.as_str() });
            Json(body).into_response()
        }
        Err(crate::exthint::Failure::Busy) => {
            fail(StatusCode::SERVICE_UNAVAILABLE, "busy, try again")
        }
        Err(crate::exthint::Failure::Internal(err)) => {
            eprintln!("admin external-write: {err}");
            fail(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
}

#[cfg(test)]
mod dev_admin_bind {
    use super::{DEV_ADMIN_TOKEN, bind_is_loopback, check_dev_admin_bind};

    #[test]
    fn loopback_hosts() {
        for host in ["127.0.0.1", "::1", "[::1]", "localhost", "LOCALHOST", " 127.0.0.1 "] {
            assert!(bind_is_loopback(host), "{host}");
        }
        for host in ["0.0.0.0", "::", "[::]", "192.168.1.10", "10.0.0.1", "example.com", ""] {
            assert!(!bind_is_loopback(host), "{host}");
        }
    }

    #[test]
    fn rejects_dev_token_off_loopback() {
        let err = check_dev_admin_bind("0.0.0.0", Some(DEV_ADMIN_TOKEN)).unwrap_err();
        assert!(err.contains("public development secret"), "{err}");
        assert!(err.contains("0.0.0.0"), "{err}");
        assert!(check_dev_admin_bind("192.168.0.8", Some(DEV_ADMIN_TOKEN)).is_err());
    }

    #[test]
    fn allows_dev_token_on_loopback_and_other_tokens_anywhere() {
        assert!(check_dev_admin_bind("127.0.0.1", Some(DEV_ADMIN_TOKEN)).is_ok());
        assert!(check_dev_admin_bind("::1", Some(DEV_ADMIN_TOKEN)).is_ok());
        assert!(check_dev_admin_bind("0.0.0.0", Some("a-unique-admin-token")).is_ok());
        assert!(check_dev_admin_bind("0.0.0.0", None).is_ok());
        assert!(check_dev_admin_bind("0.0.0.0", Some("")).is_ok());
    }
}
