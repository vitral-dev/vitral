//! Caller session routes. The refresh token travels in the JSON. There is no cookie and no proxy.
//! If `Origin` is present, it must be in `allowedOrigins`. JWKS does not go through here.

use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use serde_json::{Value, json};

use crate::auth::{AuthFail, Identity};
use crate::auth_session::SessionErr;
use crate::http_api::bearer;
use crate::subscribe::Engine;

const MAX_BODY: usize = 16 * 1024;
const MSG_REAUTH: &str = "reauthentication required";
/// Window for adding a factor or removing a passkey. The same value applies to `auth_time` and
/// to the session's `created_at`.
const RECENT_AUTH_SECS: i64 = 10 * 60;

pub async fn preflight(State(engine): State<Arc<Engine>>, request: Request) -> Response {
    let Some(origin) = origin_of(request.headers()) else {
        return error(StatusCode::FORBIDDEN, "origin not allowed");
    };
    if !engine.auth().origin_allowed(&origin) {
        return error(StatusCode::FORBIDDEN, "origin not allowed");
    }
    let mut response = StatusCode::NO_CONTENT.into_response();
    add_cors(&mut response, &origin);
    let headers = response.headers_mut();
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        header::HeaderValue::from_static("GET, POST"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        header::HeaderValue::from_static("authorization, content-type"),
    );
    headers.insert(
        header::ACCESS_CONTROL_MAX_AGE,
        header::HeaderValue::from_static("600"),
    );
    response
}

pub async fn refresh_token(State(engine): State<Arc<Engine>>, request: Request) -> Response {
    let origin = match allowed_origin(&engine, request.headers()) {
        Ok(origin) => origin,
        Err(response) => return *response,
    };
    let value = match json_body(request.into_body()).await {
        Ok(value) => value,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    let Some(token) = value.get("refreshToken").and_then(Value::as_str) else {
        return finish(origin.as_deref(), error(StatusCode::BAD_REQUEST, "invalid json"));
    };
    match engine.refresh_auth_token(token).await {
        Ok(done) => finish(
            origin.as_deref(),
            json_ok(json!({
                "accessToken": done.access_token(),
                "refreshToken": done.refresh_token(),
            })),
        ),
        Err(err) => finish(origin.as_deref(), session_error(err)),
    }
}

pub async fn sign_out(State(engine): State<Arc<Engine>>, request: Request) -> Response {
    let origin = match allowed_origin(&engine, request.headers()) {
        Ok(origin) => origin,
        Err(response) => return *response,
    };
    let identity = match user_identity(&engine, request.headers()).await {
        Ok(identity) => identity,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    let (Some(user_id), Some(sid)) = (subject(&identity), identity.sid.as_deref()) else {
        return finish(
            origin.as_deref(),
            error(StatusCode::NOT_FOUND, "session not found"),
        );
    };
    match engine.revoke_user_session(user_id, sid).await {
        Ok(()) => finish(origin.as_deref(), json_ok(json!({"ok": true}))),
        Err(err) => finish(origin.as_deref(), session_error(err)),
    }
}

pub async fn list_sessions(State(engine): State<Arc<Engine>>, request: Request) -> Response {
    let origin = match allowed_origin(&engine, request.headers()) {
        Ok(origin) => origin,
        Err(response) => return *response,
    };
    let identity = match user_identity(&engine, request.headers()).await {
        Ok(identity) => identity,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    let Some(user_id) = subject(&identity) else {
        return finish(origin.as_deref(), json_ok(json!({"sessions": []})));
    };
    let current = identity.sid.as_deref();
    match engine.list_user_sessions(user_id).await {
        Ok(rows) => {
            let sessions: Vec<Value> = rows
                .into_iter()
                .map(|row| {
                    json!({
                        "current": current == Some(row.id.as_str()),
                        "id": row.id,
                        "createdAt": row.created_at.to_rfc3339(),
                        "expiresAt": row.expires_at.to_rfc3339(),
                        "lastSeenAt": row.last_seen_at.to_rfc3339(),
                        "device": row.device,
                    })
                })
                .collect();
            finish(origin.as_deref(), json_ok(json!({"sessions": sessions})))
        }
        Err(err) => finish(origin.as_deref(), session_error(err)),
    }
}

pub async fn revoke_session(State(engine): State<Arc<Engine>>, request: Request) -> Response {
    let origin = match allowed_origin(&engine, request.headers()) {
        Ok(origin) => origin,
        Err(response) => return *response,
    };
    let (parts, body) = request.into_parts();
    let identity = match user_identity(&engine, &parts.headers).await {
        Ok(identity) => identity,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    let value = match json_body(body).await {
        Ok(value) => value,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    let Some(sid) = value.get("sessionId").and_then(Value::as_str) else {
        return finish(origin.as_deref(), error(StatusCode::BAD_REQUEST, "invalid json"));
    };
    let Some(user_id) = subject(&identity) else {
        return finish(
            origin.as_deref(),
            error(StatusCode::NOT_FOUND, "session not found"),
        );
    };
    match engine.revoke_user_session(user_id, sid).await {
        Ok(()) => finish(origin.as_deref(), json_ok(json!({"ok": true}))),
        Err(err) => finish(origin.as_deref(), session_error(err)),
    }
}

/// Closes the caller's other sessions. The one that asks stays open with its tokens.
pub async fn revoke_other_sessions(State(engine): State<Arc<Engine>>, request: Request) -> Response {
    let origin = match allowed_origin(&engine, request.headers()) {
        Ok(origin) => origin,
        Err(response) => return *response,
    };
    let identity = match user_identity(&engine, request.headers()).await {
        Ok(identity) => identity,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    let (Some(user_id), Some(sid)) = (subject(&identity), identity.sid.as_deref()) else {
        return finish(
            origin.as_deref(),
            error(StatusCode::NOT_FOUND, "session not found"),
        );
    };
    match engine.revoke_other_sessions(user_id, sid).await {
        Ok(revoked) => finish(
            origin.as_deref(),
            json_ok(json!({"ok": true, "revoked": revoked})),
        ),
        Err(err) => finish(origin.as_deref(), session_error(err)),
    }
}

pub(crate) fn subject(identity: &Identity) -> Option<&str> {
    identity
        .value
        .get("subject")
        .and_then(Value::as_str)
        .filter(|user| !user.is_empty())
}

pub(crate) async fn user_identity(engine: &Engine, headers: &HeaderMap) -> Result<Identity, Box<Response>> {
    let Some(token) = bearer(headers) else {
        return Err(Box::new(error(StatusCode::UNAUTHORIZED, "token is required")));
    };
    match engine.auth().verify(&token).await {
        // Native access tokens only. A provider JWT, even if its `sub` is a local userId
        // or it carries its own `sid`, does not list or revoke `auth_sessions`.
        Ok(identity) if engine.auth().is_native_user(&identity) => Ok(identity),
        Ok(_) => Err(Box::new(error(StatusCode::UNAUTHORIZED, "invalid token"))),
        Err(AuthFail::NotLoggedIn) => Err(Box::new(error(StatusCode::UNAUTHORIZED, "NOT_LOGGED_IN"))),
        Err(AuthFail::Unavailable) => {
            Err(Box::new(error(StatusCode::INTERNAL_SERVER_ERROR, "internal error")))
        }
        Err(AuthFail::Invalid | AuthFail::Disabled) => {
            Err(Box::new(error(StatusCode::UNAUTHORIZED, "invalid token")))
        }
    }
}

pub(crate) fn account_ok(subject: &str) -> bool {
    !subject.is_empty()
        && subject.len() <= 256
        && !subject.chars().any(|ch| ch.is_whitespace() || ch.is_control() || ch == '@')
}

/// A native access token whose session is open.
pub(crate) struct Bearer {
    pub(crate) user: String,
    pub(crate) sid: String,
    auth_time: Option<u64>,
}

pub(crate) async fn open_native(engine: &Engine, headers: &HeaderMap) -> Result<Bearer, Box<Response>> {
    let identity = user_identity(engine, headers).await?;
    let Some(user) = subject(&identity).filter(|user| account_ok(user)) else {
        return Err(bad(StatusCode::UNAUTHORIZED, "invalid token"));
    };
    let Some(sid) = identity.sid.as_deref().filter(|sid| !sid.is_empty()) else {
        return Err(bad(StatusCode::UNAUTHORIZED, "invalid token"));
    };
    Ok(Bearer {
        user: user.to_string(),
        sid: sid.to_string(),
        auth_time: identity.value.get("auth_time").and_then(Value::as_u64),
    })
}

/// `auth_time` is compared with `now_secs` (the clock that signed the access token). The session
/// is compared with the database `now()` (the clock behind `created_at`). Either one is enough.
fn auth_time_recent(stamp: Option<u64>) -> bool {
    let Some(stamp) = stamp else {
        return false;
    };
    match crate::auth::now_secs().checked_sub(stamp) {
        Some(age) => i64::try_from(age).is_ok_and(|age| age <= RECENT_AUTH_SECS),
        // An `auth_time` in the future was just issued.
        None => true,
    }
}

/// A recent sign-in or step-up: `auth_time`, or the session's `created_at`, within
/// [`RECENT_AUTH_SECS`]. Otherwise 401 `reauthentication required`.
pub(crate) async fn require_recent(engine: &Engine, opened: &Bearer) -> Result<(), Box<Response>> {
    if auth_time_recent(opened.auth_time) {
        return Ok(());
    }
    let fresh: Option<bool> = sqlx::query_scalar(
        "SELECT created_at >= now() - ($3::bigint * interval '1 second') \
         FROM auth_sessions \
         WHERE id = $1 AND user_id = $2 AND revoked_at IS NULL AND expires_at > now()",
    )
    .bind(&opened.sid)
    .bind(&opened.user)
    .bind(RECENT_AUTH_SECS)
    .fetch_optional(engine.pool())
    .await
    .map_err(|_| {
        eprintln!("vitral: auth session: database error");
        bad(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
    })?;
    match fresh {
        Some(true) => Ok(()),
        Some(false) => Err(bad(StatusCode::UNAUTHORIZED, MSG_REAUTH)),
        None => Err(bad(StatusCode::UNAUTHORIZED, "NOT_LOGGED_IN")),
    }
}

fn bad(status: StatusCode, message: &str) -> Box<Response> {
    Box::new(error(status, message))
}

pub(crate) fn allowed_origin(engine: &Engine, headers: &HeaderMap) -> Result<Option<String>, Box<Response>> {
    let Some(origin) = origin_of(headers) else {
        return Ok(None);
    };
    if engine.auth().origin_allowed(&origin) {
        Ok(Some(origin))
    } else {
        Err(Box::new(error(StatusCode::FORBIDDEN, "origin not allowed")))
    }
}

fn origin_of(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

pub(crate) async fn json_body(body: Body) -> Result<Value, Box<Response>> {
    let mut buf = Vec::new();
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| Box::new(error(StatusCode::BAD_REQUEST, "invalid json")))?;
        if buf.len().saturating_add(chunk.len()) > MAX_BODY {
            return Err(Box::new(error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "the body exceeds the limit",
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&buf).map_err(|_| Box::new(error(StatusCode::BAD_REQUEST, "invalid json")))
}

fn session_error(err: SessionErr) -> Response {
    error(status_of(err), err.message())
}

fn status_of(err: SessionErr) -> StatusCode {
    match err {
        SessionErr::Invalid | SessionErr::Inactive | SessionErr::NotLoggedIn => {
            StatusCode::UNAUTHORIZED
        }
        SessionErr::TooManySessions
        | SessionErr::TooManyRefresh
        | SessionErr::DuplicateSession
        | SessionErr::DuplicateRefresh => StatusCode::CONFLICT,
        SessionErr::NotFound => StatusCode::NOT_FOUND,
        SessionErr::BadInput => StatusCode::BAD_REQUEST,
        SessionErr::Internal => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

pub(crate) fn json_ok(body: Value) -> Response {
    (StatusCode::OK, Json(body)).into_response()
}

pub(crate) fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}

pub(crate) fn finish(origin: Option<&str>, mut response: Response) -> Response {
    if let Some(origin) = origin {
        add_cors(&mut response, origin);
    }
    response
}

fn add_cors(response: &mut Response, origin: &str) {
    let Ok(value) = header::HeaderValue::from_str(origin) else {
        return;
    };
    let headers = response.headers_mut();
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
    headers.append(header::VARY, header::HeaderValue::from_static("Origin"));
}
