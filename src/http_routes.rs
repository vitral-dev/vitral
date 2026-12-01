//! `/http/*`: routes the scene declares with `httpAction` (webhooks and the like).
//! The request runs as a synchronous action: no saved steps and no retries.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value};

use crate::apikeys;
use crate::http_api::{ReadFail, bearer, read_limited};
use crate::isolate::CallFail;
use crate::registry::RouteMatch;
use crate::subscribe::Engine;

/// Cap on concurrent executions per route: a flooded public route does not eat all the
/// isolates. Anything over the cap gets a 429 without running anything.
fn route_permit(name: &str) -> Option<tokio::sync::OwnedSemaphorePermit> {
    static SEMS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Semaphore>>>> =
        std::sync::OnceLock::new();
    let max = crate::limits::env_usize("VITRAL_HTTP_ROUTE_CONCURRENCY", crate::limits::HTTP_ROUTE_CONCURRENCY);
    let sem = {
        let mut map = SEMS.get_or_init(Default::default).lock().ok()?;
        map.entry(name.to_string()).or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(max))).clone()
    };
    sem.try_acquire_owned().ok()
}

pub async fn handle(State(engine): State<Arc<Engine>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let full = parts.uri.path();
    let path = match full.strip_prefix("/http") {
        Some("") => "/",
        Some(rest) if rest.starts_with('/') => rest,
        _ => return plain(StatusCode::NOT_FOUND, "unknown route"),
    };
    // No `.`/`..`/empty segments (encoded ones too): `/api/../admin` does not fall under the `/api/` prefix.
    let lower = path.to_ascii_lowercase();
    if lower.contains("%2e") || lower.contains("%2f") || lower.contains("%5c")
        || path[1..].split('/').enumerate().any(|(i, seg)| {
            seg == "." || seg == ".." || (seg.is_empty() && i + 1 < path[1..].split('/').count())
        })
    {
        return plain(StatusCode::NOT_FOUND, "unknown route");
    }
    let method = parts.method.as_str().to_string();
    let name = match engine.match_route(&method, path) {
        RouteMatch::Found(name) => name,
        RouteMatch::WrongMethod => return plain(StatusCode::METHOD_NOT_ALLOWED, "method not allowed"),
        RouteMatch::NotFound => return plain(StatusCode::NOT_FOUND, "unknown route"),
    };
    // The permit is taken before authenticating and reading the body: a burst never gets to spend
    // anything on that.
    let Some(_permit) = route_permit(&name) else {
        return plain(StatusCode::TOO_MANY_REQUESTS, "too many requests");
    };
    // A presented credential is verified: user JWT → ctx.auth; valid server key
    // → no identity. Anything that does not verify is a 401, not anonymous.
    let mut key_scope: Option<String> = None;
    let identity = match bearer(&parts.headers) {
        Some(token) if apikeys::is_server_key(&token) => {
            match apikeys::authenticate(engine.pool(), &token).await {
                Ok(scope) => {
                    key_scope = scope.clone();
                    Some(crate::subscribe::server_identity(scope.as_deref()).value)
                }
                Err(apikeys::AuthError::Unauthorized) => return plain(StatusCode::UNAUTHORIZED, "invalid key"),
                Err(apikeys::AuthError::Unavailable) => return plain(StatusCode::INTERNAL_SERVER_ERROR, "internal error"),
            }
        }
        Some(token) if engine.auth().enabled() => match engine.auth().verify(&token).await {
            Ok(identity) => Some(identity.value),
            Err(crate::auth::AuthFail::NotLoggedIn) => {
                return plain(StatusCode::UNAUTHORIZED, "NOT_LOGGED_IN");
            }
            Err(crate::auth::AuthFail::Unavailable) => {
                return plain(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
            }
            Err(crate::auth::AuthFail::Invalid | crate::auth::AuthFail::Disabled) => {
                return plain(StatusCode::UNAUTHORIZED, "invalid token");
            }
        },
        // No credential: the scene sees it as `ctx.auth.kind === "anonymous"`, not as a
        // job or a cron (which arrive with no identity: "system").
        _ => Some(serde_json::json!({ "$anonymous": true })),
    };
    // Tenant for metering and limiting: the scoped key's tenant or `?tenantId=` (this is not access
    // control). The cap is checked before reading the body: a rejection does not buffer it.
    let tenant = key_scope
        .clone()
        .or_else(|| {
            parts.uri.query().and_then(|raw| {
                form_urlencoded::parse(raw.as_bytes())
                    .find(|(k, _)| k == "tenantId")
                    .map(|(_, v)| v.into_owned())
            })
        })
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| crate::tenants::NONE.to_string());
    let call = crate::tenants::Call::begin(&tenant, crate::tenants::Class::Http);
    if let Err(limited) = crate::quota::take(call.usage(), &tenant, crate::quota::Rate::Actions, 1.0) {
        return crate::http_api::limited_response(&limited);
    }
    let bytes = match read_limited(&parts.headers, body).await {
        Ok(bytes) => bytes,
        Err(ReadFail::TooLarge) => return plain(StatusCode::PAYLOAD_TOO_LARGE, "the body exceeds the limit"),
        Err(_) => return plain(StatusCode::BAD_REQUEST, "unreadable body"),
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return plain(StatusCode::BAD_REQUEST, "the body is not UTF-8");
    };
    let mut headers = Map::new();
    for (key, value) in &parts.headers {
        if let Ok(value) = value.to_str() {
            headers
                .entry(key.as_str().to_string())
                .and_modify(|old| {
                    if let Value::String(old) = old {
                        old.push_str(if key == axum::http::header::COOKIE { "; " } else { ", " });
                        old.push_str(value);
                    }
                })
                .or_insert_with(|| Value::String(value.to_string()));
        }
    }
    let mut query = Map::new();
    if let Some(raw) = parts.uri.query() {
        for (key, value) in form_urlencoded::parse(raw.as_bytes()) {
            if query.insert(key.into_owned(), Value::String(value.into_owned())).is_some() {
                return plain(StatusCode::BAD_REQUEST, "repeated query parameter");
            }
        }
    }
    let req = serde_json::json!({
        "method": method,
        "path": path,
        "url": parts.uri.to_string(),
        "query": query,
        "headers": headers,
        "body": text,
    });
    let ran = engine.http_action(&name, &req, identity.as_ref(), Some(tenant.as_str())).await;
    // As with queries and mutations, only what belongs to the engine counts: a throw from the scene does not.
    call.end(matches!(&ran, Err(CallFail::Busy)));
    match ran {
        Ok(out) => build(out),
        Err(err) => route_error(&name, &err),
    }
}

/// 503 only when there was no free isolate (`CallFail::Busy`). Any other failure, including a
/// scene that throws "server busy", is a 500 that does not reveal the cause.
fn route_error(name: &str, err: &CallFail) -> Response {
    match err {
        CallFail::Busy => {
            eprintln!("httpAction {name:?}: no free isolates");
            plain(StatusCode::SERVICE_UNAVAILABLE, crate::isolate::BUSY)
        }
        err => {
            eprintln!("httpAction {name:?} failed: {:?}", crate::envvars::logged(err.message()));
            plain(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
}

fn build(out: Value) -> Response {
    let status = out
        .get("status")
        .and_then(Value::as_u64)
        .and_then(|s| u16::try_from(s).ok())
        .and_then(|s| StatusCode::from_u16(s).ok());
    let Some(status) = status else {
        return plain(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
    };
    let body = out.get("body").and_then(Value::as_str).unwrap_or("").to_string();
    let mut response = (status, Body::from(body)).into_response();
    if let Some(headers) = out.get("headers").and_then(Value::as_object) {
        for (key, value) in headers {
            let (Ok(name), Some(Ok(value))) = (
                HeaderName::from_bytes(key.as_bytes()),
                value.as_str().map(HeaderValue::from_str),
            ) else {
                continue;
            };
            // The server sets the length and the encoding.
            if matches!(
                name.as_str(),
                "content-length" | "transfer-encoding" | "connection" | "content-encoding" | "upgrade"
                    | "te" | "trailer" | "keep-alive" | "proxy-connection"
            ) {
                continue;
            }
            response.headers_mut().insert(name, value);
        }
    }
    response
}

fn plain(status: StatusCode, message: &'static str) -> Response {
    (status, message).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn parts(response: Response) -> (u16, String) {
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn only_no_free_isolate_is_503() {
        assert_eq!(parts(route_error("r", &CallFail::Busy)).await, (503, "server busy".into()));
        // A scene that throws the same text failed on its own: 500 without the cause.
        for err in [CallFail::caller("server busy"), CallFail::internal("server busy")] {
            assert_eq!(parts(route_error("r", &err)).await, (500, "internal error".into()));
        }
    }
}
