//! `POST /api/query`, `/api/mutation`, and `/api/action`.
//! The key or JWT is checked before the body is read. CORS only for JWTs from `allowedOrigins`.
//! `/api/action` runs a public action synchronously: see the HTTP API section in `docs/architecture.md`.

use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use serde_json::{Map, Value};

use crate::apikeys::{self, AuthError};
use crate::isolate::CallFail;
use crate::limits::MAX_API_BODY_BYTES;
use crate::subscribe::{Engine, Principal};

const UNAUTHORIZED_MESSAGE: &str = "invalid key";
const TOKEN_INVALID_MESSAGE: &str = "invalid token";

fn unauthorized(engine: &Engine) -> &'static str {
    if engine.auth().enabled() {
        "key or token is required"
    } else {
        UNAUTHORIZED_MESSAGE
    }
}

fn preflight(origin: &str) -> Response {
    let mut response = StatusCode::NO_CONTENT.into_response();
    add_cors(&mut response, origin);
    let headers = response.headers_mut();
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        header::HeaderValue::from_static("POST"),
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

fn add_cors(response: &mut Response, origin: &str) {
    let Ok(value) = header::HeaderValue::from_str(origin) else {
        return;
    };
    let headers = response.headers_mut();
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
    headers.append(header::VARY, header::HeaderValue::from_static("Origin"));
}

enum Call {
    Query,
    Mutation,
    Action,
    Unknown,
    Method,
}

pub(crate) enum ReadFail {
    TooLarge,
    Bad,
}

pub async fn handle(State(engine): State<Arc<Engine>>, request: Request) -> Response {
    let origin = header_text(request.headers(), "origin").map(str::to_string);
    // Only a user JWT from an `allowedOrigins` origin gets CORS headers.
    let cors = origin.filter(|item| engine.auth().origin_allowed(item));
    if request.method() == Method::OPTIONS {
        return match cors {
            Some(origin) => preflight(&origin),
            None => error(StatusCode::FORBIDDEN, "browser request"),
        };
    }
    let browser = is_browser(request.headers());
    if browser && cors.is_none() {
        return error(StatusCode::FORBIDDEN, "browser request");
    }
    let mut response = serve(engine, request, browser).await;
    if let Some(origin) = cors {
        add_cors(&mut response, &origin);
    }
    response
}

async fn serve(engine: Arc<Engine>, request: Request, browser: bool) -> Response {
    let (parts, body) = request.into_parts();
    // Before reading or parsing the body.
    let presented = match bearer(&parts.headers) {
        Some(token) => token,
        None => return error(StatusCode::UNAUTHORIZED, unauthorized(&engine)),
    };
    let who = if apikeys::is_server_key(&presented) || !engine.auth().enabled() {
        // The server key never travels from a browser.
        if browser {
            return error(StatusCode::FORBIDDEN, "browser request");
        }
        match apikeys::authenticate(engine.pool(), &presented).await {
            Ok(scope) => Principal::Server(scope),
            Err(AuthError::Unauthorized) => {
                return error(StatusCode::UNAUTHORIZED, UNAUTHORIZED_MESSAGE);
            }
            Err(AuthError::Unavailable) => {
                return error(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
            }
        }
    } else {
        match engine.auth().verify(&presented).await {
            Ok(identity) => Principal::User(identity),
            Err(crate::auth::AuthFail::NotLoggedIn) => {
                return error(StatusCode::UNAUTHORIZED, "NOT_LOGGED_IN");
            }
            Err(crate::auth::AuthFail::Unavailable) => {
                return error(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
            }
            Err(crate::auth::AuthFail::Invalid | crate::auth::AuthFail::Disabled) => {
                return error(StatusCode::UNAUTHORIZED, TOKEN_INVALID_MESSAGE);
            }
        }
    };
    drop(presented);

    let call = match route(&parts.method, parts.uri.path()) {
        Call::Method => return error(StatusCode::METHOD_NOT_ALLOWED, "method not allowed"),
        Call::Unknown => return error(StatusCode::NOT_FOUND, "unknown route"),
        other => other,
    };

    let bytes = match read_limited(&parts.headers, body).await {
        Ok(bytes) => bytes,
        Err(ReadFail::TooLarge) => {
            return error(StatusCode::PAYLOAD_TOO_LARGE, "the body exceeds the limit");
        }
        Err(ReadFail::Bad) => return error(StatusCode::BAD_REQUEST, "could not read the body"),
    };
    let value: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(_) => return error(StatusCode::BAD_REQUEST, "invalid json"),
    };
    let Some(obj) = value.as_object() else {
        return error(StatusCode::BAD_REQUEST, "the body is not an object");
    };

    // An action takes no `idempotencyKey`: it runs once, with nothing stored (see `Engine::action_logged`).
    let (path, args, key) = match call_fields(obj, matches!(call, Call::Mutation)) {
        Ok(fields) => fields,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    match call {
        Call::Query => match engine.query_logged(&path, &args, &who).await {
            (Ok(out), _) => success(out.result, Some(out.commit), out.logs, false),
            (Err(err), lines) => with_lines(engine_error(err), lines).await,
        },
        Call::Mutation => match engine.mutation_logged(&path, &args, &who, key.as_deref()).await {
            (Ok(out), _) => success(out.result, Some(out.commit), out.logs, out.replayed),
            (Err(err), lines) => with_lines(engine_error(err), lines).await,
        },
        // The value is the handler's, with no commit: an action is not a transaction.
        Call::Action => match engine.action_logged(&path, &args, &who).await {
            (Ok(value), lines) => success(value, None, lines, false),
            (Err(err), lines) => with_lines(action_error(err), lines).await,
        },
        Call::Unknown | Call::Method => error(StatusCode::INTERNAL_SERVER_ERROR, "internal error"),
    }
}

/// `engine_error`, except that an action with no free isolate or worker is a retryable 503, as on
/// an `httpAction` route (`http_routes::route_error`).
fn action_error(err: CallFail) -> Response {
    match err {
        CallFail::Busy => error(StatusCode::SERVICE_UNAVAILABLE, crate::isolate::BUSY),
        err => engine_error(err),
    }
}

fn route(method: &Method, path: &str) -> Call {
    let path = path.trim_end_matches('/');
    let path = if path.is_empty() { "/" } else { path };
    match (method, path) {
        (&Method::POST, "/api/query") => Call::Query,
        (&Method::POST, "/api/mutation") => Call::Mutation,
        (&Method::POST, "/api/action") => Call::Action,
        (&Method::POST, _) => Call::Unknown,
        _ => Call::Method,
    }
}

fn call_fields(
    obj: &Map<String, Value>,
    mutation: bool,
) -> Result<(String, Value, Option<String>), String> {
    match obj.get("format") {
        None | Some(Value::Null) => {}
        Some(Value::String(text)) if text == "json" => {}
        _ => return Err("format must be json".into()),
    }
    let path = obj
        .get("path")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "path is required".to_string())?;
    let args = match obj.get("args") {
        None | Some(Value::Null) => Value::Object(Map::new()),
        Some(Value::Object(map)) => Value::Object(map.clone()),
        Some(_) => return Err("args is not an object".into()),
    };
    // In a query the field is ignored. In a mutation, null means "no key".
    let key = if mutation {
        crate::idempotency::parse_key(obj.get("idempotencyKey")).map_err(str::to_string)?
    } else {
        None
    };
    Ok((path.to_string(), args, key))
}

/// The status comes from the variant, not the text: a scene that throws `NOT_LOGGED_IN` or
/// `function not registered: x` gets a 400 like any other error it throws.
fn engine_error(err: CallFail) -> Response {
    match err {
        CallFail::NotRegistered(message) => error(StatusCode::NOT_FOUND, &message),
        CallFail::NotLoggedIn => error(StatusCode::UNAUTHORIZED, crate::isolate::NOT_LOGGED_IN),
        CallFail::Caller(message) => error(StatusCode::BAD_REQUEST, &message),
        CallFail::Limited(limited) => limited_response(&limited),
        // What this engine lacks and what to set; there is nothing secret in it.
        CallFail::Unavailable(message) => error(StatusCode::SERVICE_UNAVAILABLE, &message),
        CallFail::Internal(_) | CallFail::Busy | CallFail::Reread | CallFail::Unnumbered => {
            error(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
}

/// 429 with `Retry-After` and `errorData` (`code`, `limit`, `tenantId`, `max`, `retryAfterMs`).
pub(crate) fn limited_response(limited: &crate::quota::Limited) -> Response {
    let mut response = reply(
        StatusCode::TOO_MANY_REQUESTS,
        serde_json::json!({
            "status": "error",
            "errorMessage": limited.message,
            "errorData": limited.data(),
            "logLines": [],
        }),
    );
    if let Ok(v) = axum::http::HeaderValue::from_str(&limited.retry_after_secs().to_string()) {
        response.headers_mut().insert(header::RETRY_AFTER, v);
    }
    response
}

pub(crate) fn is_browser(headers: &HeaderMap) -> bool {
    if headers.contains_key(header::ORIGIN) {
        return true;
    }
    if let Some(mode) = header_text(headers, "sec-fetch-mode")
        && (mode.eq_ignore_ascii_case("cors") || mode.eq_ignore_ascii_case("navigate"))
    {
        return true;
    }
    if let Some(site) = header_text(headers, "sec-fetch-site")
        && !site.eq_ignore_ascii_case("none")
    {
        return true;
    }
    false
}

fn header_text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

pub(crate) fn bearer(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, rest) = raw.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = rest.trim();
    if token.is_empty() || token.chars().any(char::is_whitespace) {
        return None;
    }
    Some(token.to_string())
}

pub(crate) async fn read_limited(headers: &HeaderMap, body: Body) -> Result<Vec<u8>, ReadFail> {
    if let Some(len) = content_length(headers)
        && len > MAX_API_BODY_BYTES
    {
        return Err(ReadFail::TooLarge);
    }
    let mut buf = Vec::new();
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| ReadFail::Bad)?;
        let next = (buf.len() as u64).saturating_add(chunk.len() as u64);
        if next > MAX_API_BODY_BYTES {
            return Err(ReadFail::TooLarge);
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

fn content_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok())
}

/// `logLines` is empty unless `VITRAL_CLIENT_LOG_LINES=1` (`logs.rs`).
/// A replay carries `replayed: true` and an empty `logLines`: the handler did not run.
fn success(value: Value, commit: Option<i64>, log_lines: Vec<String>, replayed: bool) -> Response {
    let mut body = serde_json::json!({
        "status": "success",
        "value": value,
        "logLines": log_lines,
    });
    if let Some(commit) = commit {
        body["commit"] = Value::from(commit);
    }
    if replayed {
        body["replayed"] = Value::Bool(true);
        body["logLines"] = serde_json::json!([]);
    }
    reply(StatusCode::OK, body)
}

/// A function error with its `logLines` (if they are returned to the client).
async fn with_lines(response: Response, lines: Vec<String>) -> Response {
    if lines.is_empty() {
        return response;
    }
    let (parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 1 << 20).await else {
        return Response::from_parts(parts, Body::empty());
    };
    let mut value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if let Some(obj) = value.as_object_mut() {
        obj.insert("logLines".into(), lines.into());
    }
    let mut response = Response::from_parts(parts, Body::from(value.to_string()));
    response.headers_mut().remove(header::CONTENT_LENGTH);
    response
}

fn error(status: StatusCode, message: &str) -> Response {
    reply(
        status,
        serde_json::json!({
            "status": "error",
            "errorMessage": message,
            "logLines": [],
        }),
    )
}

fn reply(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn parts(response: Response) -> (u16, Value) {
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn estado_exits_of_variante() {
        let (status, body) = parts(engine_error(CallFail::not_registered("missing"))).await;
        assert_eq!((status, body["errorMessage"].as_str()), (404, Some("function not registered: missing")));
        let (status, body) = parts(engine_error(CallFail::NotLoggedIn)).await;
        assert_eq!((status, body["errorMessage"].as_str()), (401, Some("NOT_LOGGED_IN")));
        for engine in [CallFail::Busy, CallFail::Reread, CallFail::Unnumbered, CallFail::internal("sqlx")] {
            let (status, body) = parts(engine_error(engine)).await;
            assert_eq!((status, body["errorMessage"].as_str()), (500, Some("internal error")));
        }
    }

    #[tokio::test]
    async fn scene_that_lanza_text_of_motor_es_400() {
        for text in [
            "function not registered: other",
            "NOT_LOGGED_IN",
            "server busy",
            "retry read",
            "visible commit without a number",
        ] {
            let (status, body) = parts(engine_error(CallFail::caller(text))).await;
            assert_eq!((status, body["errorMessage"].as_str()), (400, Some(text)));
        }
    }
}
