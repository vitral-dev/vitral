//! User administration API: `/admin/auth/*`.
//!
//! Accepts the admin token or a `vak_` with `auth:admin`. A data `vak_` is 403
//! `insufficient_scope`. A `vtk_` (project or tenant), a JWT, or a native bearer is 401:
//! they are not of this family. A request that looks like a browser's is 403, with no CORS. Every
//! response has `Cache-Control: no-store`. With native auth off, 400 `native_off`.
//!
//! No response includes a hash, a PHC, a TOTP secret, a code, a token, or the public key
//! of a passkey. The email is masked (`a•••@e•••.com`) except in
//! `reveal-email`, which writes its `admin_action` before responding.
//! See `docs/operations/auth-admin.md`.

// The validation helpers return the error response already built; each route returns it
// as is. No hot path pays for the size of the `Err`.
#![allow(clippy::result_large_err)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use axum::Router;
use axum::body::Body;
use axum::extract::rejection::PathRejection;
use axum::extract::{FromRequestParts, Path, RawQuery, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, get, post};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use serde::Serialize;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::auth_audit::Event;
use crate::auth_session::{SessionErr, valid_sid, valid_user};
use crate::subscribe::Engine;

/// The `/admin/auth/*` routes. `server.rs` mounts from this list ([`mount`]) and
/// `tests/it_auth/auth_admin_secrets.rs` requires a case for each one.
pub const ROUTES: &[(&str, &str)] = &[
    ("GET", "/admin/auth/users"),
    ("POST", "/admin/auth/users/lookup"),
    ("GET", "/admin/auth/users/{user_id}"),
    ("GET", "/admin/auth/users/{user_id}/sessions"),
    ("POST", "/admin/auth/users/{user_id}/sessions/revoke"),
    ("POST", "/admin/auth/users/{user_id}/disable"),
    ("POST", "/admin/auth/users/{user_id}/enable"),
    ("POST", "/admin/auth/users/{user_id}/reveal-email"),
    ("POST", "/admin/auth/sessions/{session_id}/revoke"),
    ("POST", "/admin/auth/keys/emergency-rotate"),
    ("GET", "/admin/auth/audit"),
    ("POST", "/admin/auth/import"),
];

/// Maximum `limit` in the user list.
pub const MAX_USERS_PAGE: i64 = 200;
const DEFAULT_USERS_PAGE: i64 = 50;
/// Sessions per user returned by the route, newest first.
pub const MAX_SESSIONS: i64 = 200;
/// Maximum `limit` in the audit.
pub const MAX_AUDIT_PAGE: i64 = 500;
const DEFAULT_AUDIT_PAGE: i64 = 100;
/// Body of an action route (`{}`).
const MAX_ACTION_BODY: usize = 4 * 1024;
/// Body of the HTTP import. The CLI accepts larger files.
pub const MAX_IMPORT_BODY: usize = 16 * 1024 * 1024;
/// Time allowed to receive the import body. After that, 408 and nothing runs.
pub const IMPORT_BODY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
/// Import bodies this process reads at once. The next one is 429 `uploads_busy` without reading
/// anything. Counting the run slot, the worst case in memory is 3 × [`MAX_IMPORT_BODY`].
pub const MAX_IMPORT_UPLOADS: usize = 2;
const MAX_CURSOR: usize = 1024;

/// Mounts each route in [`ROUTES`] with its handler. A layer sets `Cache-Control: no-store` on
/// every response from these routes, including axum's 405 and extractor rejections. An unknown
/// path under `/admin/auth/` falls into [`UNKNOWN_ROUTE`]: the router's same empty 404, with
/// that layer. Routes in [`ROUTES`] always win over the wildcard.
pub fn mount(router: Router<Arc<Engine>>) -> Router<Arc<Engine>> {
    let mut auth = Router::new();
    for (method, path) in ROUTES {
        auth = auth.route(path, handler_for(method, path));
    }
    auth = auth.route(UNKNOWN_ROUTE, axum::routing::any(unknown_route));
    router.merge(auth.layer(axum::middleware::map_response(no_store_layer)))
}

/// The [`mount`] wildcard. It is not in [`ROUTES`]: it is not a route.
pub const UNKNOWN_ROUTE: &str = "/admin/auth/{*rest}";

/// 404 with no body and without checking the credential, like the router's fallback.
async fn unknown_route() -> Response {
    StatusCode::NOT_FOUND.into_response()
}

/// The [`mount`] layer. The `reveal` route of the redacted view uses it too.
pub(crate) async fn no_store_layer(res: Response) -> Response {
    no_store(res)
}

/// The handler for an entry in [`ROUTES`]. An entry without a handler is a programming error.
pub fn handler_for(method: &str, path: &str) -> MethodRouter<Arc<Engine>> {
    match (method, path) {
        ("GET", "/admin/auth/users") => get(users_list),
        ("POST", "/admin/auth/users/lookup") => post(users_lookup).get(user_get_lookup_id),
        ("GET", "/admin/auth/users/{user_id}") => get(user_get),
        ("GET", "/admin/auth/users/{user_id}/sessions") => get(user_sessions),
        ("POST", "/admin/auth/users/{user_id}/sessions/revoke") => post(user_revoke_all),
        ("POST", "/admin/auth/users/{user_id}/disable") => post(user_disable),
        ("POST", "/admin/auth/users/{user_id}/enable") => post(user_enable),
        ("POST", "/admin/auth/users/{user_id}/reveal-email") => post(user_reveal),
        ("POST", "/admin/auth/sessions/{session_id}/revoke") => post(session_revoke),
        ("POST", "/admin/auth/keys/emergency-rotate") => post(keys_emergency_rotate),
        ("GET", "/admin/auth/audit") => get(audit_list),
        ("POST", "/admin/auth/import") => post(import),
        _ => panic!("/admin/auth route without a handler: {method} {path}"),
    }
}

// ---------------------------------------------------------------------------------------------
// Responses

fn no_store(mut res: Response) -> Response {
    res.headers_mut()
        .insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
    res
}

/// `{"error":{"code","message"}}`, the same body as the data browser.
pub(crate) fn fail(status: StatusCode, code: &str, message: &str) -> Response {
    let body = json!({ "error": { "code": code, "message": message } });
    let mut res = no_store((status, axum::Json(body)).into_response());
    if status == StatusCode::UNAUTHORIZED {
        res.headers_mut()
            .insert(header::WWW_AUTHENTICATE, header::HeaderValue::from_static("Bearer"));
    }
    res
}

fn ok<T: Serialize>(body: &T) -> Response {
    no_store(axum::Json(body).into_response())
}

fn internal() -> Response {
    fail(StatusCode::INTERNAL_SERVER_ERROR, "internal", "internal error")
}

fn invalid(message: &str) -> Response {
    fail(StatusCode::BAD_REQUEST, "invalid_request", message)
}

fn not_found() -> Response {
    fail(StatusCode::NOT_FOUND, "not_found", "does not exist")
}

fn db_fail(context: &str) -> Response {
    // Without the error: it may quote a value.
    eprintln!("vitral: auth admin: {context}: database error");
    internal()
}

// ---------------------------------------------------------------------------------------------
// Caller

/// Admin token or a `vak_` with `auth:admin`.
///
/// `admin_keys` has no tenant: every `vak_` belongs to the project. A `--tenant` key is a
/// `vtk_` and never gets through. If `admin_keys` ever gains a tenant, a key that has one
/// must be rejected here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthAdminCaller {
    AdminToken,
    Key { key_id: String },
}

impl AuthAdminCaller {
    /// `{"actor":"admin_token"}` or `{"actor":"vak","key_id":…}`. Without the key's name (a
    /// name made only of digits does not pass the audit) or `X-Vitral-Actor` (unverified).
    pub fn actor_meta(&self) -> Map<String, Value> {
        let mut meta = Map::new();
        match self {
            Self::AdminToken => {
                meta.insert("actor".into(), json!("admin_token"));
            }
            Self::Key { key_id } => {
                meta.insert("actor".into(), json!("vak"));
                meta.insert("key_id".into(), json!(key_id));
            }
        }
        meta
    }

    fn label(&self) -> String {
        match self {
            Self::AdminToken => "admin".into(),
            Self::Key { key_id } => format!("key:{key_id}"),
        }
    }
}

/// Resolves the `/admin/auth/*` credential. The rejection is already the response.
pub async fn resolve_auth_admin(engine: &Engine, headers: &HeaderMap) -> Result<AuthAdminCaller, Response> {
    let admin = match crate::admin::allowed(engine, headers) {
        Ok(()) => true,
        Err(res) if res.status() == StatusCode::UNAUTHORIZED => false,
        Err(_) => return Err(no_store(StatusCode::NOT_FOUND.into_response())),
    };
    let caller = if admin {
        AuthAdminCaller::AdminToken
    } else {
        let presented = crate::admin::bearer_token(headers);
        let key = match crate::adminkeys::authenticate(engine.pool(), presented).await {
            Ok(key) => key,
            Err(crate::adminkeys::AuthError::Unauthorized) => {
                return Err(fail(StatusCode::UNAUTHORIZED, "unauthorized", "not authorized"));
            }
            Err(crate::adminkeys::AuthError::Unavailable) => return Err(internal()),
        };
        if !key.scopes.iter().copied().any(crate::adminkeys::Scope::allows_auth_admin) {
            return Err(fail(
                StatusCode::FORBIDDEN,
                "insufficient_scope",
                "the key does not have auth:admin",
            ));
        }
        AuthAdminCaller::Key { key_id: key.id }
    };
    if crate::http_api::is_browser(headers) {
        return Err(fail(StatusCode::FORBIDDEN, "forbidden", "browser requests are not allowed"));
    }
    Ok(caller)
}

impl FromRequestParts<Arc<Engine>> for AuthAdminCaller {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &Arc<Engine>) -> Result<Self, Self::Rejection> {
        resolve_auth_admin(state, &parts.headers).await
    }
}

fn require_native(engine: &Engine) -> Result<(), Response> {
    if engine.auth().native_active() {
        Ok(())
    } else {
        Err(fail(StatusCode::BAD_REQUEST, "native_off", "native auth is off"))
    }
}

fn log(caller: &AuthAdminCaller, route: &str, outcome: &str) {
    // No user or session ids: the log is not the audit.
    eprintln!("auth admin: credential={} route={route} outcome={outcome}", caller.label());
}

/// A `userId` coming from outside (path, `?userId=`): the raw id or its `~u.` handle
/// ([`user_ref`]). This is the only place where an admin route opens the handle. A handle that
/// does not decrypt stays as an id (and does not exist: 404). `None` if the resulting id is invalid.
fn user_input(keys: &HandleKeys, raw: &str) -> Option<String> {
    let user = resolve_user_ref(keys, raw);
    valid_user(&user).then_some(user)
}

fn user_param(engine: &Engine, path: Result<Path<String>, PathRejection>) -> Result<String, Response> {
    match path {
        Ok(Path(raw)) => user_input(engine.handle_keys(), &raw).ok_or_else(|| invalid("invalid userId")),
        Err(_) => Err(invalid("invalid userId")),
    }
}

fn sid_param(path: Result<Path<String>, PathRejection>) -> Result<String, Response> {
    match path {
        Ok(Path(sid)) if valid_sid(&sid) => Ok(sid),
        _ => Err(invalid("invalid sessionId")),
    }
}

fn query_pairs(raw: Option<String>) -> Vec<(String, String)> {
    raw.map(|text| form_urlencoded::parse(text.as_bytes()).into_owned().collect())
        .unwrap_or_default()
}

/// A parameter that appears once. Repeated is 400. Empty counts as absent.
fn single(pairs: &[(String, String)], name: &str) -> Result<Option<String>, Response> {
    let mut found = pairs.iter().filter(|(key, _)| key == name);
    let first = found.next();
    if found.next().is_some() {
        return Err(invalid("repeated parameter"));
    }
    Ok(first.map(|(_, value)| value.clone()).filter(|value| !value.is_empty()))
}

fn only_known(pairs: &[(String, String)], known: &[&str]) -> Result<(), Response> {
    if pairs.iter().all(|(key, _)| known.contains(&key.as_str())) {
        Ok(())
    } else {
        Err(invalid("unknown parameter"))
    }
}

fn limit_param(raw: Option<String>, default: i64, max: i64) -> Result<i64, Response> {
    match raw {
        None => Ok(default),
        Some(text) => match text.parse::<i64>() {
            Ok(n) if (1..=max).contains(&n) => Ok(n),
            _ => Err(invalid("limit out of range")),
        },
    }
}

/// Body of an action: empty or `{}`. Any field is 400.
async fn empty_body(headers: &HeaderMap, body: Body) -> Result<(), Response> {
    let bytes = read_capped(headers, body, MAX_ACTION_BODY)
        .await
        .map_err(|fail| match fail {
            BodyFail::TooLarge => self::fail(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large", "body too large"),
            BodyFail::Bad => invalid("invalid body"),
        })?;
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(());
    }
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(map)) if map.is_empty() => Ok(()),
        _ => Err(invalid("expected {}")),
    }
}

pub(crate) enum BodyFail {
    TooLarge,
    Bad,
}

/// Reads the body with a cap. An oversized `Content-Length` is rejected before reading.
pub(crate) async fn read_capped(headers: &HeaderMap, body: Body, cap: usize) -> Result<Vec<u8>, BodyFail> {
    if let Some(len) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        && len > cap as u64
    {
        return Err(BodyFail::TooLarge);
    }
    let mut buf = Vec::new();
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| BodyFail::Bad)?;
        if buf.len().saturating_add(chunk.len()) > cap {
            return Err(BodyFail::TooLarge);
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

// ---------------------------------------------------------------------------------------------
// Mask

/// Port of `partialEmail` (`ui/data-browser/src/core/mask.ts`): `ana@example.com` →
/// `a•••@e•••.com`. `None` if the text does not look like an email. The last label of the
/// domain stays visible; the rest does not. `contract/fixtures/mask-email.json` pins that both sides
/// agree.
pub fn mask_email(value: &str) -> Option<String> {
    let text = value.trim();
    if !email_shape(text) {
        return None;
    }
    let at = text.rfind('@')?;
    let local = &text[..at];
    let domain = &text[at + 1..];
    let first_label = domain.split('.').next().unwrap_or("");
    let last_label = domain.rsplit('.').next().unwrap_or("");
    if local.is_empty() || first_label.is_empty() || last_label.is_empty() {
        return None;
    }
    let local_char = local.chars().next()?;
    let host_char = first_label.chars().next()?;
    Some(format!("{local_char}\u{2022}\u{2022}\u{2022}@{host_char}\u{2022}\u{2022}\u{2022}.{last_label}"))
}

/// `/^[^\s@]{1,64}@[^\s@]+\.[^\s@]{2,}$/` from the UI. Length is in UTF-16 units, as in JS.
fn email_shape(text: &str) -> bool {
    let not_space_at = |ch: char| !ch.is_whitespace() && ch != '@';
    let Some((local, domain)) = text.split_once('@') else {
        return false;
    };
    let local_len = local.encode_utf16().count();
    if !(1..=64).contains(&local_len) || !local.chars().all(not_space_at) {
        return false;
    }
    if !domain.chars().all(not_space_at) {
        return false;
    }
    // Some `.` with at least one character before it and two (UTF-16) after it.
    domain.char_indices().any(|(idx, ch)| {
        ch == '.' && idx > 0 && domain[idx + 1..].encode_utf16().count() >= 2
    })
}

// ---------------------------------------------------------------------------------------------
// userId with `@`
//
// An app may use the email as the user id. No admin response (API, the browser's redacted
// view, the import report) carries it raw: the same rule applies to all of them.
// JSON gets `userId: null` and `userIdMasked` with the email mask (`•••` if it does not look
// like an email). A cursor or row id that has to name it carries an opaque handle
// ([`user_ref`]), encrypted with a key derived from `VITRAL_MASTER_KEY` (without it, a
// per-engine random key). Next to `userIdMasked` comes `userRef`, that same handle, to open the user
// from the API. Routes that receive an id (path or `?userId=`) accept the raw id or the handle
// ([`user_input`]).

/// The rule: a `userId` with `@` is never output raw.
pub(crate) fn user_id_hidden(id: &str) -> bool {
    id.contains('@')
}

const BULLETS: &str = "\u{2022}\u{2022}\u{2022}";

/// What is shown in place of a hidden id.
pub(crate) fn user_id_preview(id: &str) -> String {
    mask_email(id).unwrap_or_else(|| BULLETS.to_string())
}

/// `userId` (or `null` if hidden) and, if hidden, `userIdMasked` and `userRef` (the handle
/// from [`user_ref`], which routes accept in place of the id). An id that is not hidden has no
/// `userRef`: the `userId` already works in the path.
pub(crate) fn put_user_id(keys: &HandleKeys, out: &mut Map<String, Value>, id: Option<&str>) {
    match id {
        Some(id) if user_id_hidden(id) => {
            out.insert("userId".into(), Value::Null);
            out.insert("userIdMasked".into(), Value::String(user_id_preview(id)));
            out.insert("userRef".into(), Value::String(user_ref(keys, id)));
        }
        Some(id) => {
            out.insert("userId".into(), Value::String(id.to_string()));
        }
        None => {
            out.insert("userId".into(), Value::Null);
        }
    }
}

/// Handle prefix. A real id that starts like this and does not decrypt is treated as an id.
const HANDLE_PREFIX: &str = "~u.";

/// The keys of the user handles. The engine derives them at boot ([`Engine::handle_keys`]).
pub(crate) struct HandleKeys {
    mac: [u8; 32],
    enc: [u8; 32],
}

impl HandleKeys {
    /// With the master key, every process in the deployment opens the same handle. Without it
    /// (`None`), a random key: only this engine opens its handles.
    pub(crate) fn new(master: Option<[u8; 32]>) -> Self {
        use sha2::{Digest, Sha256};
        let base = master.unwrap_or_else(rand::random);
        let derive = |label: &[u8]| -> [u8; 32] {
            let mut hasher = Sha256::new();
            hasher.update(label);
            hasher.update(base);
            hasher.finalize().into()
        };
        Self { mac: derive(b"vitral:auth-admin:user-handle:mac\0"), enc: derive(b"vitral:auth-admin:user-handle:enc\0") }
    }
}

/// Opaque, stable handle for an id: the nonce comes from an HMAC of the id, so the same id gives the
/// same handle (it only reveals whether two rows are the same user).
fn seal_user_id(keys: &HandleKeys, id: &str) -> Option<String> {
    use chacha20poly1305::aead::{Aead, KeyInit, Payload};
    use hmac::{Hmac, Mac};
    let mut mac = <Hmac<sha2::Sha256> as Mac>::new_from_slice(&keys.mac).ok()?;
    mac.update(id.as_bytes());
    let tag = mac.finalize().into_bytes();
    let nonce = chacha20poly1305::Nonce::from_slice(&tag[..12]);
    let cipher = chacha20poly1305::ChaCha20Poly1305::new(chacha20poly1305::Key::from_slice(&keys.enc));
    let ct = cipher.encrypt(nonce, Payload { msg: id.as_bytes(), aad: HANDLE_PREFIX.as_bytes() }).ok()?;
    let mut raw = tag[..12].to_vec();
    raw.extend_from_slice(&ct);
    Some(format!("{HANDLE_PREFIX}{}", URL_SAFE_NO_PAD.encode(raw)))
}

fn open_user_id(keys: &HandleKeys, text: &str) -> Option<String> {
    use chacha20poly1305::aead::{Aead, KeyInit, Payload};
    let body = text.strip_prefix(HANDLE_PREFIX)?;
    if body.len() > 1024 {
        return None;
    }
    let raw = URL_SAFE_NO_PAD.decode(body).ok()?;
    if raw.len() < 12 + 16 {
        return None;
    }
    let (nonce, ct) = raw.split_at(12);
    let cipher = chacha20poly1305::ChaCha20Poly1305::new(chacha20poly1305::Key::from_slice(&keys.enc));
    let plain = cipher
        .decrypt(chacha20poly1305::Nonce::from_slice(nonce), Payload { msg: ct, aad: HANDLE_PREFIX.as_bytes() })
        .ok()?;
    String::from_utf8(plain).ok()
}

/// The id as is, or its handle if hidden. For cursors and row ids.
pub(crate) fn user_ref(keys: &HandleKeys, id: &str) -> String {
    if user_id_hidden(id) {
        // Encryption does not fail with a 32-byte key; if it did, the mask leaks nothing.
        seal_user_id(keys, id).unwrap_or_else(|| user_id_preview(id))
    } else {
        id.to_string()
    }
}

/// The reverse of [`user_ref`]: a handle is opened; any other text is the id.
pub(crate) fn resolve_user_ref(keys: &HandleKeys, text: &str) -> String {
    open_user_id(keys, text).unwrap_or_else(|| text.to_string())
}

// ---------------------------------------------------------------------------------------------
// Reading users

/// A summary row. The PHC never leaves SQL: only `password_kind`.
#[derive(sqlx::FromRow)]
pub(crate) struct UserRow {
    pub user_id: String,
    pub primary_email: Option<String>,
    pub email_count: i64,
    pub password_kind: Option<String>,
    pub providers: Vec<String>,
    pub totp: Option<String>,
    pub backup_left: i64,
    pub passkeys: i64,
    pub active_sessions: i64,
    pub disabled_at: Option<DateTime<Utc>>,
    pub imported_at: Option<DateTime<Utc>>,
    pub last_sign_in_at: Option<DateTime<Utc>>,
}

/// A page of users in `user_id COLLATE "C"` order. `fetch` is `limit + 1`.
pub(crate) struct UserQuery<'a> {
    pub after: Option<&'a str>,
    pub desc: bool,
    pub fetch: i64,
    pub email: Option<&'a str>,
    pub user_id: Option<&'a str>,
}

/// A user exists if its id is in any of these four tables. Passkeys, TOTP and sessions
/// always belong to a user that already exists.
const USER_EXISTS_SQL: &str = "SELECT EXISTS (SELECT 1 FROM auth_verified_emails WHERE user_id = $1) \
    OR EXISTS (SELECT 1 FROM auth_passwords WHERE user_id = $1) \
    OR EXISTS (SELECT 1 FROM auth_accounts WHERE user_id = $1) \
    OR EXISTS (SELECT 1 FROM auth_users WHERE user_id = $1)";

pub(crate) async fn user_exists<'e, E>(executor: E, user_id: &str) -> Result<bool, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    sqlx::query_scalar(USER_EXISTS_SQL).bind(user_id).fetch_one(executor).await
}

pub(crate) async fn load_users<'e, E>(executor: E, query: &UserQuery<'_>) -> Result<Vec<UserRow>, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    // `cmp` and `dir` are constants, not input.
    let (cmp, dir) = if query.desc { ("<", "DESC") } else { (">", "ASC") };
    let sql = format!(
        "WITH ids AS ( \
           SELECT user_id FROM auth_verified_emails WHERE $1::text IS NULL OR user_id COLLATE \"C\" {cmp} $1 \
           UNION SELECT user_id FROM auth_passwords WHERE $1::text IS NULL OR user_id COLLATE \"C\" {cmp} $1 \
           UNION SELECT user_id FROM auth_accounts WHERE $1::text IS NULL OR user_id COLLATE \"C\" {cmp} $1 \
           UNION SELECT user_id FROM auth_users WHERE $1::text IS NULL OR user_id COLLATE \"C\" {cmp} $1), \
         page AS ( \
           SELECT user_id FROM ids \
           WHERE ($3::text IS NULL OR user_id IN (SELECT e.user_id FROM auth_verified_emails e WHERE e.email = $3)) \
             AND ($4::text IS NULL OR user_id = $4) \
           ORDER BY user_id COLLATE \"C\" {dir} LIMIT $2) \
         SELECT p.user_id, \
           (SELECT email FROM auth_verified_emails e WHERE e.user_id = p.user_id ORDER BY verified_at, email LIMIT 1) AS primary_email, \
           (SELECT count(*) FROM auth_verified_emails e WHERE e.user_id = p.user_id) AS email_count, \
           (SELECT CASE WHEN phc LIKE '$argon2id$%' THEN 'argon2id' WHEN phc LIKE '$scrypt$%' THEN 'scrypt' ELSE 'other' END \
              FROM auth_passwords w WHERE w.user_id = p.user_id) AS password_kind, \
           ARRAY(SELECT provider FROM auth_accounts a WHERE a.user_id = p.user_id ORDER BY provider, provider_account_id) AS providers, \
           (SELECT status FROM auth_totp t WHERE t.user_id = p.user_id) AS totp, \
           (SELECT count(*) FROM auth_backup_codes b WHERE b.user_id = p.user_id AND used_at IS NULL) AS backup_left, \
           (SELECT count(*) FROM auth_passkeys k WHERE k.user_id = p.user_id) AS passkeys, \
           (SELECT count(*) FROM auth_sessions s WHERE s.user_id = p.user_id AND revoked_at IS NULL AND expires_at > now()) AS active_sessions, \
           u.disabled_at, u.imported_at, \
           (SELECT max(at) FROM auth_audit x WHERE x.user_id = p.user_id AND x.event = 'sign_in_success') AS last_sign_in_at \
         FROM page p LEFT JOIN auth_users u USING (user_id) \
         ORDER BY p.user_id COLLATE \"C\" {dir}"
    );
    sqlx::query_as::<_, UserRow>(&sql)
        .bind(query.after)
        .bind(query.fetch)
        .bind(query.email)
        .bind(query.user_id)
        .fetch_all(executor)
        .await
}

fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn stamp_opt(at: Option<DateTime<Utc>>) -> Value {
    at.map(|at| Value::String(stamp(at))).unwrap_or(Value::Null)
}

fn summary_json(keys: &HandleKeys, row: &UserRow) -> Map<String, Value> {
    let mut out = Map::new();
    put_user_id(keys, &mut out, Some(row.user_id.as_str()));
    out.insert(
        "email".into(),
        row.primary_email.as_deref().and_then(mask_email).map(Value::String).unwrap_or(Value::Null),
    );
    out.insert("emailCount".into(), json!(row.email_count));
    out.insert("passwordKind".into(), json!(row.password_kind));
    let mut providers = row.providers.clone();
    providers.dedup();
    out.insert("providers".into(), json!(providers));
    out.insert("totp".into(), json!(row.totp));
    out.insert("backupCodesLeft".into(), json!(row.backup_left));
    out.insert("passkeyCount".into(), json!(row.passkeys));
    out.insert("activeSessions".into(), json!(row.active_sessions));
    out.insert("disabledAt".into(), stamp_opt(row.disabled_at));
    out.insert("importedAt".into(), stamp_opt(row.imported_at));
    out.insert("lastSignInAt".into(), stamp_opt(row.last_sign_in_at));
    out
}

/// `{"after": id}`. An id with `@` goes as a handle ([`user_ref`]): the cursor never carries it raw.
fn encode_cursor(keys: &HandleKeys, after: &str) -> String {
    URL_SAFE_NO_PAD.encode(json!({ "after": user_ref(keys, after) }).to_string())
}

fn decode_cursor(keys: &HandleKeys, raw: &str) -> Option<String> {
    if raw.len() > MAX_CURSOR {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD.decode(raw).ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    let map = value.as_object()?;
    if map.len() != 1 {
        return None;
    }
    let after = resolve_user_ref(keys, map.get("after")?.as_str()?);
    valid_user(&after).then_some(after)
}

type UsersParams = (i64, Option<String>, Option<String>, Option<String>);

fn users_params(keys: &HandleKeys, pairs: &[(String, String)]) -> Result<UsersParams, Response> {
    only_known(pairs, &["limit", "cursor", "email", "userId"])?;
    let limit = limit_param(single(pairs, "limit")?, DEFAULT_USERS_PAGE, MAX_USERS_PAGE)?;
    let cursor = match single(pairs, "cursor")? {
        None => None,
        Some(raw) => {
            Some(decode_cursor(keys, &raw).ok_or_else(|| fail(StatusCode::BAD_REQUEST, "invalid_cursor", "invalid cursor"))?)
        }
    };
    let email = match single(pairs, "email")? {
        None => None,
        Some(raw) => Some(crate::auth_flow::normalize_email(&raw).map_err(|_| invalid("invalid email"))?),
    };
    let user_id = match single(pairs, "userId")? {
        None => None,
        Some(raw) => Some(user_input(keys, &raw).ok_or_else(|| invalid("invalid userId"))?),
    };
    Ok((limit, cursor, email, user_id))
}

/// `GET /admin/auth/users?limit=&cursor=&email=&userId=`
async fn users_list(State(engine): State<Arc<Engine>>, caller: AuthAdminCaller, RawQuery(raw): RawQuery) -> Response {
    if let Err(res) = require_native(&engine) {
        return res;
    }
    let (limit, cursor, email, user_id) = match users_params(engine.handle_keys(), &query_pairs(raw)) {
        Ok(parts) => parts,
        Err(res) => return res,
    };
    let query = UserQuery {
        after: cursor.as_deref(),
        desc: false,
        fetch: limit + 1,
        email: email.as_deref(),
        user_id: user_id.as_deref(),
    };
    // With `email` the read confirms whether an address exists: it is audited before responding.
    // This parameter stays for compatibility; `POST /admin/auth/users/lookup` is preferred.
    let loaded = if email.is_some() {
        audited_lookup(engine.pool(), &caller, &query, "query").await
    } else {
        load_users(engine.pool(), &query).await.map_err(|_| db_fail("users"))
    };
    let mut rows = match loaded {
        Ok(rows) => rows,
        Err(res) => return res,
    };
    let more = rows.len() as i64 > limit;
    rows.truncate(usize::try_from(limit).unwrap_or(0));
    let next = if more { rows.last().map(|row| encode_cursor(engine.handle_keys(), &row.user_id)) } else { None };
    log(&caller, "users", "ok");
    let users: Vec<Value> = rows.iter().map(|row| Value::Object(summary_json(engine.handle_keys(), row))).collect();
    ok(&json!({ "users": users, "nextCursor": next }))
}

/// Reads the users for an email lookup and writes its `admin_action`
/// (`action: "lookup_email"`, `found`, `input`) in the same transaction, before responding.
/// If the audit is not written, 500 and no users. `meta` does not carry the address.
async fn audited_lookup(
    pool: &PgPool,
    caller: &AuthAdminCaller,
    query: &UserQuery<'_>,
    input: &str,
) -> Result<Vec<UserRow>, Response> {
    let done = async {
        let mut tx = pool.begin().await.map_err(|_| ())?;
        let rows = load_users(&mut *tx, query).await.map_err(|_| ())?;
        let mut meta = caller.actor_meta();
        meta.insert("action".into(), json!("lookup_email"));
        meta.insert("found".into(), json!(!rows.is_empty()));
        meta.insert("input".into(), json!(input));
        meta.insert("via".into(), json!("admin_api"));
        // A verified email belongs to a single user: the row carries that id, if there is one.
        let user = rows.first().map(|row| row.user_id.as_str());
        crate::auth_audit::append(&mut *tx, Event::AdminAction, user, None, &Value::Object(meta))
            .await
            .map_err(|_| ())?;
        tx.commit().await.map_err(|_| ())?;
        Ok::<_, ()>(rows)
    }
    .await;
    done.map_err(|()| {
        eprintln!("vitral: auth admin: lookup: could not audit");
        internal()
    })
}

/// Body of `POST /admin/auth/users/lookup`.
const MAX_LOOKUP_BODY: usize = 4 * 1024;

const LOOKUP_SHAPE: &str = "expected {\"email\"}";

/// `POST /admin/auth/users/lookup` with `{"email": "..."}`. The address goes in the body, not in the
/// URL, and the lookup records its `admin_action` before responding. Responds like the list.
async fn users_lookup(
    State(engine): State<Arc<Engine>>,
    caller: AuthAdminCaller,
    RawQuery(raw): RawQuery,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Err(res) = require_native(&engine) {
        return res;
    }
    if raw.as_deref().is_some_and(|text| !text.is_empty()) {
        return invalid("unknown parameter");
    }
    let bytes = match read_capped(&headers, body, MAX_LOOKUP_BODY).await {
        Ok(bytes) => bytes,
        Err(BodyFail::TooLarge) => {
            return fail(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large", "body too large");
        }
        Err(BodyFail::Bad) => return invalid("invalid body"),
    };
    let email = match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(map)) if map.len() == 1 => match map.get("email") {
            Some(Value::String(text)) => text.clone(),
            _ => return invalid(LOOKUP_SHAPE),
        },
        _ => return invalid(LOOKUP_SHAPE),
    };
    let email = match crate::auth_flow::normalize_email(&email) {
        Ok(email) => email,
        Err(_) => return invalid("invalid email"),
    };
    let query = UserQuery { after: None, desc: false, fetch: 1, email: Some(&email), user_id: None };
    let rows = match audited_lookup(engine.pool(), &caller, &query, "body").await {
        Ok(rows) => rows,
        Err(res) => return res,
    };
    log(&caller, "users_lookup", "ok");
    let users: Vec<Value> = rows.iter().map(|row| Value::Object(summary_json(engine.handle_keys(), row))).collect();
    ok(&json!({ "users": users, "nextCursor": null }))
}

#[derive(sqlx::FromRow)]
struct EmailRow {
    email: String,
    verified_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct AccountRow {
    provider: String,
    provider_account_id: String,
    created_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct TotpRow {
    status: String,
    confirmed_at: Option<DateTime<Utc>>,
    last_used_counter: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct PasskeyRow {
    id: String,
    name: String,
    rp_id: String,
    transports: Vec<String>,
    created_at: DateTime<Utc>,
}

/// `GET /admin/auth/users/{userId}`
async fn user_get(
    State(engine): State<Arc<Engine>>,
    caller: AuthAdminCaller,
    path: Result<Path<String>, PathRejection>,
) -> Response {
    if let Err(res) = require_native(&engine) {
        return res;
    }
    let user = match user_param(&engine, path) {
        Ok(user) => user,
        Err(res) => return res,
    };
    detail_response(&engine, &caller, &user).await
}

/// `GET /admin/auth/users/lookup`: the static lookup route shadows
/// `GET /admin/auth/users/{userId}` for a user whose id is `lookup`. This GET serves that
/// detail, just as it did before the lookup existed.
async fn user_get_lookup_id(State(engine): State<Arc<Engine>>, caller: AuthAdminCaller) -> Response {
    if let Err(res) = require_native(&engine) {
        return res;
    }
    detail_response(&engine, &caller, "lookup").await
}

async fn detail_response(engine: &Engine, caller: &AuthAdminCaller, user: &str) -> Response {
    match user_detail(engine, user).await {
        Ok(Some(body)) => {
            log(caller, "user", "ok");
            ok(&body)
        }
        Ok(None) => not_found(),
        Err(_) => db_fail("user"),
    }
}

async fn user_detail(engine: &Engine, user: &str) -> Result<Option<Value>, sqlx::Error> {
    // A read-only transaction: the summary and the detail see the same snapshot.
    let mut tx = engine.pool().begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;
    let rows = load_users(
        &mut *tx,
        &UserQuery { after: None, desc: false, fetch: 1, email: None, user_id: Some(user) },
    )
    .await?;
    let Some(row) = rows.first() else {
        tx.commit().await?;
        return Ok(None);
    };
    let emails: Vec<EmailRow> = sqlx::query_as(
        "SELECT email, verified_at FROM auth_verified_emails WHERE user_id = $1 ORDER BY verified_at, email",
    )
    .bind(user)
    .fetch_all(&mut *tx)
    .await?;
    let accounts: Vec<AccountRow> = sqlx::query_as(
        "SELECT provider, provider_account_id, created_at FROM auth_accounts \
         WHERE user_id = $1 ORDER BY provider, provider_account_id",
    )
    .bind(user)
    .fetch_all(&mut *tx)
    .await?;
    let totp: Option<TotpRow> = sqlx::query_as(
        "SELECT status, confirmed_at, last_used_counter FROM auth_totp WHERE user_id = $1",
    )
    .bind(user)
    .fetch_optional(&mut *tx)
    .await?;
    let (total, unused): (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE used_at IS NULL) FROM auth_backup_codes WHERE user_id = $1",
    )
    .bind(user)
    .fetch_one(&mut *tx)
    .await?;
    // No `credential_id`, `public_key`, or `counter`.
    let passkeys: Vec<PasskeyRow> = sqlx::query_as(
        "SELECT id, name, rp_id, transports, created_at FROM auth_passkeys WHERE user_id = $1 ORDER BY created_at, id",
    )
    .bind(user)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut body = summary_json(engine.handle_keys(), row);
    body.insert(
        "emails".into(),
        Value::Array(
            emails
                .iter()
                .map(|item| json!({ "email": mask_email(&item.email), "verifiedAt": stamp(item.verified_at) }))
                .collect(),
        ),
    );
    body.insert(
        "accounts".into(),
        Value::Array(
            accounts
                .iter()
                .map(|item| {
                    json!({
                        "provider": item.provider,
                        "providerAccountId": item.provider_account_id,
                        "linkedAt": stamp(item.created_at),
                    })
                })
                .collect(),
        ),
    );
    body.insert(
        "totpDetail".into(),
        match totp {
            None => Value::Null,
            Some(item) => json!({
                "status": item.status,
                "confirmedAt": stamp_opt(item.confirmed_at),
                "lastUsedAt": stamp_opt(
                    item.last_used_counter
                        .and_then(|step| step.checked_mul(crate::auth_totp::PERIOD as i64))
                        .and_then(|secs| DateTime::from_timestamp(secs, 0))
                ),
            }),
        },
    );
    body.insert("backupCodes".into(), json!({ "total": total, "unused": unused }));
    body.insert(
        "passkeys".into(),
        Value::Array(
            passkeys
                .iter()
                .map(|item| {
                    json!({
                        "id": item.id,
                        "name": item.name,
                        "rpId": item.rp_id,
                        "transports": item.transports,
                        "createdAt": stamp(item.created_at),
                    })
                })
                .collect(),
        ),
    );
    Ok(Some(Value::Object(body)))
}

#[derive(sqlx::FromRow)]
pub(crate) struct SessionRow {
    pub id: String,
    pub user_id: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub revoked_at: Option<DateTime<Utc>>,
    pub last_used_at: Option<DateTime<Utc>>,
    pub expired: bool,
}

impl SessionRow {
    pub(crate) fn state(&self) -> &'static str {
        if self.revoked_at.is_some() {
            "revoked"
        } else if self.expired {
            "expired"
        } else {
            "active"
        }
    }
}

/// `GET /admin/auth/users/{userId}/sessions?includeRevoked=false`
async fn user_sessions(
    State(engine): State<Arc<Engine>>,
    caller: AuthAdminCaller,
    path: Result<Path<String>, PathRejection>,
    RawQuery(raw): RawQuery,
) -> Response {
    if let Err(res) = require_native(&engine) {
        return res;
    }
    let user = match user_param(&engine, path) {
        Ok(user) => user,
        Err(res) => return res,
    };
    let pairs = query_pairs(raw);
    let include_revoked = match only_known(&pairs, &["includeRevoked"]).and_then(|_| single(&pairs, "includeRevoked")) {
        Ok(None) => false,
        Ok(Some(text)) if text == "false" => false,
        Ok(Some(text)) if text == "true" => true,
        Ok(Some(_)) => return invalid("includeRevoked must be true or false"),
        Err(res) => return res,
    };
    let pool = engine.pool();
    match user_exists(pool, &user).await {
        Ok(true) => {}
        Ok(false) => return not_found(),
        Err(_) => return db_fail("sessions"),
    }
    let rows: Result<Vec<SessionRow>, _> = sqlx::query_as(
        "SELECT s.id, s.user_id, s.created_at, s.expires_at, s.revoked_at, \
                (SELECT max(r.last_used) FROM auth_refresh_tokens r WHERE r.session_id = s.id) AS last_used_at, \
                (s.expires_at <= now()) AS expired \
         FROM auth_sessions s \
         WHERE s.user_id = $1 AND ($2 OR s.revoked_at IS NULL) \
         ORDER BY s.created_at DESC, s.id DESC LIMIT $3",
    )
    .bind(&user)
    .bind(include_revoked)
    .bind(MAX_SESSIONS)
    .fetch_all(pool)
    .await;
    let rows = match rows {
        Ok(rows) => rows,
        Err(_) => return db_fail("sessions"),
    };
    log(&caller, "sessions", "ok");
    let sessions: Vec<Value> = rows
        .iter()
        .map(|row| {
            json!({
                "id": row.id,
                "createdAt": stamp(row.created_at),
                "expiresAt": stamp(row.expires_at),
                "revokedAt": stamp_opt(row.revoked_at),
                "lastUsedAt": stamp_opt(row.last_used_at),
                "state": row.state(),
            })
        })
        .collect();
    ok(&json!({ "sessions": sessions }))
}

fn action_meta(caller: &AuthAdminCaller, action: &str) -> Value {
    let mut meta = caller.actor_meta();
    meta.insert("action".into(), json!(action));
    Value::Object(meta)
}

/// `POST /admin/auth/sessions/{sessionId}/revoke`
async fn session_revoke(
    State(engine): State<Arc<Engine>>,
    caller: AuthAdminCaller,
    path: Result<Path<String>, PathRejection>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Err(res) = require_native(&engine) {
        return res;
    }
    let sid = match sid_param(path) {
        Ok(sid) => sid,
        Err(res) => return res,
    };
    if let Err(res) = empty_body(&headers, body).await {
        return res;
    }
    match engine.admin_revoke_session(&sid, &action_meta(&caller, "session_revoke")).await {
        Ok(revoked) => {
            log(&caller, "session_revoke", "ok");
            ok(&json!({ "revoked": revoked }))
        }
        Err(SessionErr::NotFound) => not_found(),
        Err(_) => internal(),
    }
}

/// Validates the route's user and the `{}` body, and requires the user to exist.
async fn user_action_prelude(
    engine: &Engine,
    path: Result<Path<String>, PathRejection>,
    headers: &HeaderMap,
    body: Body,
) -> Result<String, Response> {
    require_native(engine)?;
    let user = user_param(engine, path)?;
    empty_body(headers, body).await?;
    match user_exists(engine.pool(), &user).await {
        Ok(true) => Ok(user),
        Ok(false) => Err(not_found()),
        Err(_) => Err(db_fail("user")),
    }
}

/// `POST /admin/auth/keys/emergency-rotate`. For a compromised signing key. Deletes every signing key (no overlap), creates a new one and
/// revokes every session of every user.
async fn keys_emergency_rotate(
    State(engine): State<Arc<Engine>>,
    caller: AuthAdminCaller,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Err(res) = require_native(&engine) {
        return res;
    }
    if let Err(res) = empty_body(&headers, body).await {
        return res;
    }
    match engine.admin_emergency_rotate(&caller.actor_meta()).await {
        Ok(done) => {
            log(&caller, "keys_emergency_rotate", "ok");
            ok(&json!({
                "kid": done.kid,
                "previousKid": done.previous_kid,
                "revokedSessions": done.revoked_sessions,
            }))
        }
        Err(err) => {
            // Fixed texts and database errors about keys: never key material.
            eprintln!("vitral: auth admin: keys_emergency_rotate: {err}");
            internal()
        }
    }
}

/// `POST /admin/auth/users/{userId}/sessions/revoke`
async fn user_revoke_all(
    State(engine): State<Arc<Engine>>,
    caller: AuthAdminCaller,
    path: Result<Path<String>, PathRejection>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let user = match user_action_prelude(&engine, path, &headers, body).await {
        Ok(user) => user,
        Err(res) => return res,
    };
    match engine.admin_revoke_all(&user, &action_meta(&caller, "sessions_revoke_all")).await {
        Ok(count) => {
            log(&caller, "sessions_revoke_all", "ok");
            ok(&json!({ "revoked": count }))
        }
        Err(_) => internal(),
    }
}

/// `POST /admin/auth/users/{userId}/disable`
async fn user_disable(
    State(engine): State<Arc<Engine>>,
    caller: AuthAdminCaller,
    path: Result<Path<String>, PathRejection>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let user = match user_action_prelude(&engine, path, &headers, body).await {
        Ok(user) => user,
        Err(res) => return res,
    };
    match engine.admin_disable_user(&user, &action_meta(&caller, "user_disable")).await {
        Ok((at, count)) => {
            log(&caller, "user_disable", "ok");
            ok(&json!({ "disabledAt": stamp(at), "revokedSessions": count }))
        }
        Err(_) => internal(),
    }
}

/// `POST /admin/auth/users/{userId}/enable`. Does not restore revoked sessions.
async fn user_enable(
    State(engine): State<Arc<Engine>>,
    caller: AuthAdminCaller,
    path: Result<Path<String>, PathRejection>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let user = match user_action_prelude(&engine, path, &headers, body).await {
        Ok(user) => user,
        Err(res) => return res,
    };
    let done = async {
        let mut tx = engine.pool().begin().await?;
        sqlx::query("UPDATE auth_users SET disabled_at = NULL WHERE user_id = $1")
            .bind(&user)
            .execute(&mut *tx)
            .await?;
        crate::auth_audit::append(&mut *tx, Event::AdminAction, Some(&user), None, &action_meta(&caller, "user_enable"))
            .await
            .map_err(|_| sqlx::Error::Protocol("audit".into()))?;
        tx.commit().await
    }
    .await;
    match done {
        Ok(()) => {
            log(&caller, "user_enable", "ok");
            ok(&json!({ "disabledAt": null }))
        }
        Err(_) => db_fail("enable"),
    }
}

/// The verified addresses, with their `admin_action` written first. If the audit insert
/// fails, no address is returned. `via` is `admin_api` or `data_browser`.
pub(crate) async fn reveal_emails(
    pool: &PgPool,
    user: &str,
    actor: Map<String, Value>,
    via: &str,
    primary_only: bool,
) -> Result<Vec<String>, ()> {
    let mut tx = pool.begin().await.map_err(|_| ())?;
    let mut emails: Vec<String> = sqlx::query_scalar(
        "SELECT email FROM auth_verified_emails WHERE user_id = $1 ORDER BY verified_at, email",
    )
    .bind(user)
    .fetch_all(&mut *tx)
    .await
    .map_err(|_| ())?;
    if primary_only {
        emails.truncate(1);
    }
    let mut meta = actor;
    meta.insert("action".into(), json!("reveal_email"));
    meta.insert("count".into(), json!(emails.len()));
    meta.insert("via".into(), json!(via));
    crate::auth_audit::append(&mut *tx, Event::AdminAction, Some(user), None, &Value::Object(meta))
        .await
        .map_err(|_| ())?;
    tx.commit().await.map_err(|_| ())?;
    Ok(emails)
}

/// `POST /admin/auth/users/{userId}/reveal-email`
async fn user_reveal(
    State(engine): State<Arc<Engine>>,
    caller: AuthAdminCaller,
    path: Result<Path<String>, PathRejection>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let user = match user_action_prelude(&engine, path, &headers, body).await {
        Ok(user) => user,
        Err(res) => return res,
    };
    match reveal_emails(engine.pool(), &user, caller.actor_meta(), "admin_api", false).await {
        Ok(emails) => {
            log(&caller, "reveal_email", "ok");
            ok(&json!({ "emails": emails }))
        }
        Err(()) => {
            eprintln!("vitral: auth admin: reveal: could not audit");
            internal()
        }
    }
}

#[derive(sqlx::FromRow)]
struct AuditRow {
    id: i64,
    at: DateTime<Utc>,
    event: String,
    user_id: Option<String>,
    session_id: Option<String>,
    meta: sqlx::types::Json<Value>,
}

type AuditParams = (i64, Option<String>, Option<&'static str>, Option<i64>);

fn audit_params(keys: &HandleKeys, pairs: &[(String, String)]) -> Result<AuditParams, Response> {
    only_known(pairs, &["userId", "event", "before", "limit"])?;
    let limit = limit_param(single(pairs, "limit")?, DEFAULT_AUDIT_PAGE, MAX_AUDIT_PAGE)?;
    let user = match single(pairs, "userId")? {
        None => None,
        Some(raw) => Some(user_input(keys, &raw).ok_or_else(|| invalid("invalid userId"))?),
    };
    let event = match single(pairs, "event")? {
        None => None,
        Some(raw) => Some(
            Event::ALL
                .iter()
                .find(|event| event.as_str() == raw)
                .map(|event| event.as_str())
                .ok_or_else(|| invalid("event unknown"))?,
        ),
    };
    let before = match single(pairs, "before")? {
        None => None,
        Some(raw) => Some(raw.parse::<i64>().ok().filter(|n| *n > 0).ok_or_else(|| invalid("invalid before"))?),
    };
    Ok((limit, user, event, before))
}

/// `GET /admin/auth/audit?userId=&event=&before=&limit=100`. `meta` was already cleaned when written.
async fn audit_list(State(engine): State<Arc<Engine>>, caller: AuthAdminCaller, RawQuery(raw): RawQuery) -> Response {
    if let Err(res) = require_native(&engine) {
        return res;
    }
    let (limit, user, event, before) = match audit_params(engine.handle_keys(), &query_pairs(raw)) {
        Ok(parts) => parts,
        Err(res) => return res,
    };
    let rows: Result<Vec<AuditRow>, _> = sqlx::query_as(
        "SELECT id, at, event, user_id, session_id, meta FROM auth_audit \
         WHERE ($1::text IS NULL OR user_id = $1) \
           AND ($2::text IS NULL OR event = $2) \
           AND ($3::bigint IS NULL OR id < $3) \
         ORDER BY id DESC LIMIT $4",
    )
    .bind(user.as_deref())
    .bind(event)
    .bind(before)
    .bind(limit + 1)
    .fetch_all(engine.pool())
    .await;
    let mut rows = match rows {
        Ok(rows) => rows,
        Err(_) => return db_fail("audit"),
    };
    let more = rows.len() as i64 > limit;
    rows.truncate(usize::try_from(limit).unwrap_or(0));
    let next = if more { rows.last().map(|row| row.id) } else { None };
    log(&caller, "audit", "ok");
    let events: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            let mut out = Map::new();
            out.insert("id".into(), json!(row.id));
            out.insert("at".into(), json!(stamp(row.at)));
            out.insert("event".into(), json!(row.event));
            put_user_id(engine.handle_keys(), &mut out, row.user_id.as_deref());
            out.insert("sessionId".into(), json!(row.session_id));
            out.insert("meta".into(), row.meta.0);
            Value::Object(out)
        })
        .collect();
    ok(&json!({ "events": events, "nextBefore": next }))
}

// ---------------------------------------------------------------------------------------------
// HTTP import

/// What the HTTP import holds while it runs, per engine (a process runs one; tests run several).
#[derive(Default)]
pub(crate) struct ImportState {
    /// One import at a time in this process. The advisory lock covers other processes and the CLI.
    busy: Arc<AtomicBool>,
    /// Import requests reading their body, up to [`MAX_IMPORT_UPLOADS`]. Taken before reading and
    /// released when the read ends (successfully, with an error, on the cap or on the deadline) or
    /// if the request is dropped.
    uploads: Arc<AtomicUsize>,
}

struct ImportSlot(Arc<AtomicBool>);

impl ImportSlot {
    fn take(state: &ImportState) -> Option<Self> {
        state
            .busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self(state.busy.clone()))
    }
}

impl Drop for ImportSlot {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Takes this engine's import slot, as an in-flight request would.
#[doc(hidden)]
pub fn test_hold_import_slot(engine: &Engine) -> Option<impl Drop + use<>> {
    ImportSlot::take(engine.import_state())
}

struct UploadPermit(Arc<AtomicUsize>);

impl UploadPermit {
    fn take(state: &ImportState) -> Option<Self> {
        let mut now = state.uploads.load(Ordering::Acquire);
        while now < MAX_IMPORT_UPLOADS {
            match state.uploads.compare_exchange_weak(
                now,
                now + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(Self(state.uploads.clone())),
                Err(seen) => now = seen,
            }
        }
        None
    }
}

impl Drop for UploadPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// How many import handlers of this engine are reading the body right now. Only a test reads it;
/// it changes nothing.
#[doc(hidden)]
pub fn test_import_uploads_reading(engine: &Engine) -> usize {
    engine.import_state().uploads.load(Ordering::Acquire)
}

/// `POST /admin/auth/import?dryRun=true|false`. Off unless `VITRAL_AUTH_IMPORT` is on.
async fn import(
    State(engine): State<Arc<Engine>>,
    caller: AuthAdminCaller,
    RawQuery(raw): RawQuery,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Err(res) = require_native(&engine) {
        return res;
    }
    if !engine.auth_admin_config().auth_import {
        return fail(StatusCode::FORBIDDEN, "import_disabled", "HTTP import is disabled");
    }
    let pairs = query_pairs(raw);
    let dry_run = match only_known(&pairs, &["dryRun"]).and_then(|_| single(&pairs, "dryRun")) {
        Ok(Some(text)) if text == "true" => true,
        Ok(Some(text)) if text == "false" => false,
        Ok(_) => return invalid("dryRun is required: true or false"),
        Err(res) => return res,
    };
    // A `Content-Length` that is too large is 413 even if the reads are already full: no need to read.
    if headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .is_some_and(|len| len > MAX_IMPORT_BODY as u64)
    {
        return fail(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large", "body exceeds 16 MiB");
    }
    // At most [`MAX_IMPORT_UPLOADS`] bodies being read at once. When full, 429 without reading the body.
    let Some(permit) = UploadPermit::take(engine.import_state()) else {
        return fail(StatusCode::TOO_MANY_REQUESTS, "uploads_busy", "too many import uploads at once");
    };
    // The body is read before taking the slot: a slow upload does not block another import in this
    // process. The cap (413) and the deadline (408) still apply.
    let read = tokio::time::timeout(IMPORT_BODY_TIMEOUT, read_capped(&headers, body, MAX_IMPORT_BODY)).await;
    drop(permit);
    let bytes = match read {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(BodyFail::TooLarge)) => {
            return fail(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large", "body exceeds 16 MiB");
        }
        Ok(Err(BodyFail::Bad)) => return invalid("invalid body"),
        Err(_) => return fail(StatusCode::REQUEST_TIMEOUT, "body_timeout", "body took too long"),
    };
    let Some(slot) = ImportSlot::take(engine.import_state()) else {
        return fail(StatusCode::TOO_MANY_REQUESTS, "busy", "an import is already running in this process");
    };
    let master = match engine.auth_admin_config().master_key {
        Ok(master) => master,
        Err(_) => {
            eprintln!("vitral: auth admin: import: invalid VITRAL_MASTER_KEY");
            return internal();
        }
    };
    let actor = crate::auth_import::Actor::http(caller.actor_meta());
    let mode = crate::auth_import::Mode { dry_run };
    // In a separate task: if the client disconnects, the records keep going to the end, the audit
    // is written and the slot is released when it finishes.
    let pool = engine.pool().clone();
    let job = tokio::spawn(async move {
        let outcome = crate::auth_import::run(&pool, master, &bytes, mode, &actor).await;
        drop(slot);
        outcome
    });
    let outcome = match job.await {
        Ok(outcome) => outcome,
        Err(_) => {
            eprintln!("vitral: auth admin: import: the task crashed");
            return internal();
        }
    };
    match outcome {
        Ok(report) => {
            let outcome = if dry_run {
                "dry_run"
            } else if report.audit_written {
                "ok"
            } else {
                "audit_not_written"
            };
            log(&caller, "import", outcome);
            ok(&report)
        }
        Err(err) => {
            log(&caller, "import", err.code());
            err.response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_route_has_a_handler() {
        for (method, path) in ROUTES {
            let _ = handler_for(method, path);
            assert!(path.starts_with("/admin/auth/"), "{path}");
        }
        let mut seen = std::collections::BTreeSet::new();
        for route in ROUTES {
            assert!(seen.insert(route), "duplicate: {route:?}");
        }
    }

    #[test]
    fn mask_matches_ui() {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("ui/data-browser/contract/fixtures/mask-email.json");
        let cases: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let cases = cases["cases"].as_array().unwrap();
        assert!(cases.len() >= 8);
        for case in cases {
            let input = case["input"].as_str().unwrap();
            let expected = case["preview"].as_str().map(str::to_string);
            assert_eq!(mask_email(input), expected, "{input:?}");
        }
    }

    #[test]
    fn cursor_is_opaque_and_strict() {
        let keys = &HandleKeys::new(None);
        let raw = encode_cursor(keys, "usr_1");
        assert_eq!(decode_cursor(keys, &raw).as_deref(), Some("usr_1"));
        assert!(decode_cursor(keys, "no-base64!").is_none());
        assert!(decode_cursor(keys, &URL_SAFE_NO_PAD.encode(r#"{"after":"a","x":1}"#)).is_none());
        assert!(decode_cursor(keys, &URL_SAFE_NO_PAD.encode(r#"{"after":"with space"}"#)).is_none());
        assert!(decode_cursor(keys, &URL_SAFE_NO_PAD.encode(r#"[1]"#)).is_none());
    }

    #[test]
    fn user_id_with_at_sign_is_hidden_and_its_handle_round_trips() {
        let keys = &HandleKeys::new(Some([7; 32]));
        let id = "ana.id@example.com";
        assert!(user_id_hidden(id));
        assert!(!user_id_hidden("usr_1"));
        let mut out = Map::new();
        put_user_id(keys, &mut out, Some(id));
        assert_eq!(out["userId"], Value::Null);
        assert_eq!(out["userIdMasked"], "a\u{2022}\u{2022}\u{2022}@e\u{2022}\u{2022}\u{2022}.com");
        assert_eq!(out["userRef"], user_ref(keys, id));
        assert_eq!(user_input(keys, out["userRef"].as_str().unwrap()).as_deref(), Some(id));
        assert_eq!(user_input(keys, "usr_1").as_deref(), Some("usr_1"));
        assert_eq!(user_input(keys, "with space"), None);
        let mut odd = Map::new();
        put_user_id(keys, &mut odd, Some("a@b"));
        assert_eq!(odd["userIdMasked"], BULLETS);
        let mut plain = Map::new();
        put_user_id(keys, &mut plain, Some("usr_1"));
        assert_eq!(plain, json!({"userId": "usr_1"}).as_object().unwrap().clone());

        let handle = user_ref(keys, id);
        assert!(handle.starts_with(HANDLE_PREFIX) && !handle.contains('@'));
        assert_eq!(user_ref(keys, id), handle, "the handle is stable");
        assert_eq!(user_ref(&HandleKeys::new(Some([7; 32])), id), handle, "the same master key gives the same handle");
        assert_eq!(resolve_user_ref(&HandleKeys::new(None), &handle), handle, "another key does not open it");
        assert_eq!(resolve_user_ref(keys, &handle), id);
        assert_eq!(user_ref(keys, "usr_1"), "usr_1");
        assert_eq!(resolve_user_ref(keys, "usr_1"), "usr_1");
        // A tampered handle does not open: it is just another id.
        let mut forged = handle.clone();
        forged.pop();
        forged.push(if handle.ends_with('A') { 'B' } else { 'A' });
        assert_eq!(resolve_user_ref(keys, &forged), forged);
        // The list cursor does not carry the raw id and decodes back to the id.
        let cursor = encode_cursor(keys, id);
        let inside = String::from_utf8(URL_SAFE_NO_PAD.decode(&cursor).unwrap()).unwrap();
        assert!(!inside.contains(id));
        assert_eq!(decode_cursor(keys, &cursor).as_deref(), Some(id));
    }

    #[test]
    fn actor_passes_audit() {
        let key = AuthAdminCaller::Key { key_id: "01JABCDEFGHJKMNPQRSTVWXYZ0".into() };
        let meta = action_meta(&key, "user_disable");
        assert_eq!(meta["actor"], "vak");
        assert_eq!(meta["key_id"], "01JABCDEFGHJKMNPQRSTVWXYZ0");
        assert!(meta.get("key_name").is_none());
        let admin = action_meta(&AuthAdminCaller::AdminToken, "reveal_email");
        assert_eq!(admin, json!({ "actor": "admin_token", "action": "reveal_email" }));
    }
}
