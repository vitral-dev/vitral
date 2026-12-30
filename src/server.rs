use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::IntoResponse;
use axum::routing::{any, get, post};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use crate::apikeys::{self, AuthError};
use crate::limits::{self, env_usize};
use crate::subscribe::{Engine, Principal};

pub struct Listener {
    pub port: u16,
    pub handle: JoinHandle<()>,
}

pub async fn serve(engine: Arc<Engine>, addr: &str) -> Result<Listener, String> {
    let tcp = TcpListener::bind(addr)
        .await
        .map_err(|err| err.to_string())?;
    let port = tcp.local_addr().map_err(|err| err.to_string())?.port();
    let mut cancel = engine.cancel_watch();
    let app = Router::new()
        .route("/", get(ws))
        .route("/health", get(health))
        .route("/auth/.well-known/jwks.json", get(jwks))
        .route(
            "/auth/token/refresh",
            post(crate::auth_http::refresh_token).options(crate::auth_http::preflight),
        )
        .route(
            "/auth/sign-out",
            post(crate::auth_http::sign_out).options(crate::auth_http::preflight),
        )
        .route(
            "/auth/account",
            get(crate::auth_account::account).options(crate::auth_http::preflight),
        )
        .route(
            "/auth/sessions",
            get(crate::auth_http::list_sessions).options(crate::auth_http::preflight),
        )
        .route(
            "/auth/sessions/revoke",
            post(crate::auth_http::revoke_session).options(crate::auth_http::preflight),
        )
        .route(
            "/auth/sessions/revoke-others",
            post(crate::auth_http::revoke_other_sessions).options(crate::auth_http::preflight),
        )
        .route(
            "/auth/password/sign-up",
            post(crate::auth_flow::sign_up).options(crate::auth_http::preflight),
        )
        .route(
            "/auth/password/verify",
            post(crate::auth_flow::verify_email).options(crate::auth_http::preflight),
        )
        .route(
            "/auth/password/sign-in",
            post(crate::auth_flow::sign_in).options(crate::auth_http::preflight),
        )
        .route(
            "/auth/password/recovery",
            post(crate::auth_flow::recovery_start).options(crate::auth_http::preflight),
        )
        .route(
            "/auth/password/recovery/complete",
            post(crate::auth_flow::recovery_complete).options(crate::auth_http::preflight),
        )
        .route(
            "/auth/password/change",
            post(crate::auth_flow::change_password).options(crate::auth_http::preflight),
        )
        .route(
            "/auth/oauth/google/start",
            post(crate::auth_oauth::google_start).options(crate::auth_http::preflight),
        )
        .route(
            "/auth/oauth/google/callback",
            post(crate::auth_oauth::google_callback).options(crate::auth_http::preflight),
        )
        .route(
            "/auth/oauth/github/start",
            post(crate::auth_oauth::github_start).options(crate::auth_http::preflight),
        )
        .route(
            "/auth/oauth/github/callback",
            post(crate::auth_oauth::github_callback).options(crate::auth_http::preflight),
        )
        .route(
            "/auth/oauth/claude/start",
            post(crate::auth_oauth::claude_start).options(crate::auth_http::preflight),
        )
        .route(
            "/auth/oauth/claude/callback",
            post(crate::auth_oauth::claude_callback).options(crate::auth_http::preflight),
        )
        .route(
            "/auth/email/magic",
            post(crate::auth_email::magic_start)
                .get(crate::auth_email::ignore_get)
                .options(crate::auth_http::preflight),
        )
        .route(
            "/auth/email/magic/complete",
            post(crate::auth_email::magic_complete)
                .get(crate::auth_email::ignore_get)
                .options(crate::auth_http::preflight),
        )
        .route(
            "/auth/email/otp",
            post(crate::auth_email::otp_start)
                .get(crate::auth_email::ignore_get)
                .options(crate::auth_http::preflight),
        )
        .route(
            "/auth/email/otp/complete",
            post(crate::auth_email::otp_complete)
                .get(crate::auth_email::ignore_get)
                .options(crate::auth_http::preflight),
        )
        .route(
            "/auth/totp/enroll",
            post(crate::auth_totp::enroll).options(crate::auth_http::preflight),
        )
        .route(
            "/auth/totp/enroll/complete",
            post(crate::auth_totp::enroll_complete).options(crate::auth_http::preflight),
        )
        .route(
            "/auth/totp/verify",
            post(crate::auth_totp::verify).options(crate::auth_http::preflight),
        )
        .route(
            "/auth/totp/backup/regenerate",
            post(crate::auth_totp::regenerate).options(crate::auth_http::preflight),
        )
        .route(
            "/auth/totp/remove",
            post(crate::auth_totp::remove).options(crate::auth_http::preflight),
        )
        .route(
            "/auth/passkey/register/start",
            post(crate::auth_passkey::register_start).options(crate::auth_http::preflight),
        )
        .route(
            "/auth/passkey/register/complete",
            post(crate::auth_passkey::register_complete).options(crate::auth_http::preflight),
        )
        .route(
            "/auth/passkey/authenticate/start",
            post(crate::auth_passkey::authenticate_start).options(crate::auth_http::preflight),
        )
        .route(
            "/auth/passkey/authenticate/complete",
            post(crate::auth_passkey::authenticate_complete).options(crate::auth_http::preflight),
        )
        .route(
            "/auth/passkey/list",
            post(crate::auth_passkey::list).options(crate::auth_http::preflight),
        )
        .route(
            "/auth/passkey/rename",
            post(crate::auth_passkey::rename).options(crate::auth_http::preflight),
        )
        .route(
            "/auth/passkey/remove",
            post(crate::auth_passkey::remove).options(crate::auth_http::preflight),
        )
        .route("/metrics", get(metrics).post(metrics_reset))
        .route(
            "/files/{file_id}",
            get(crate::files::download).post(crate::files::upload),
        )
        .route("/api", any(crate::http_api::handle))
        .route("/api/{*rest}", any(crate::http_api::handle))
        .route("/http/{*rest}", any(crate::http_routes::handle))
        .merge(admin_routes(&engine))
        .layer(axum::middleware::from_fn(track_http))
        .with_state(engine);
    let handle = tokio::spawn(async move {
        let _ = axum::serve(tcp, app.into_make_service_with_connect_info::<SocketAddr>())
            .with_graceful_shutdown(async move {
                let _ = cancel.changed().await;
            })
            .await;
    });
    Ok(Listener { port, handle })
}

/// `/admin/*` only exists with `VITRAL_ADMIN_TOKEN` (see `admin.rs`). `/admin/auth/*` is mounted
/// from `auth_admin::ROUTES`.
fn admin_routes(engine: &Engine) -> Router<Arc<Engine>> {
    if !crate::admin::enabled(engine) {
        return Router::new();
    }
    crate::auth_admin::mount(Router::new())
        .route("/admin/env", get(crate::admin::env_list))
        .route("/admin/logs", get(crate::admin::logs))
        .route(
            "/admin/keys",
            get(crate::admin::keys_list).post(crate::admin::keys_create),
        )
        .route(
            "/admin/keys/{name_or_id}",
            axum::routing::delete(crate::admin::keys_revoke),
        )
        .route(
            "/admin/admin-keys",
            get(crate::admin::admin_keys_list).post(crate::admin::admin_keys_create),
        )
        .route(
            "/admin/admin-keys/{name_or_id}",
            axum::routing::delete(crate::admin::admin_keys_revoke),
        )
        .route(
            "/admin/sql-readers",
            get(crate::admin::sql_readers_list).post(crate::admin::sql_readers_create),
        )
        .route(
            "/admin/sql-readers/{name}",
            axum::routing::delete(crate::admin::sql_readers_revoke),
        )
        .route(
            "/admin/sql-readers/{name}/allowed-ips",
            axum::routing::put(crate::admin::sql_readers_allow),
        )
        .route("/admin/export", get(crate::admin::export))
        .route("/admin/external-write", post(crate::admin::external_write))
        // Development hot reload (push mode only; `deploy.rs`).
        .route("/admin/deploy", post(crate::deploy::http_deploy))
        .route("/admin/codegen", post(crate::deploy::http_codegen))
        .route("/admin/functions", get(crate::deploy::http_functions))
        .route("/admin/components", get(crate::components::http_components))
        .route("/admin/data/tables", get(crate::databrowse::http_tables))
        .route(
            "/admin/data/tables/{table}/rows",
            post(crate::databrowse::http_rows),
        )
        .route(
            "/admin/data/tables/{table}/rows/{id}",
            get(crate::databrowse::http_row),
        )
        .route(
            "/admin/data/tables/{table}/count",
            post(crate::databrowse::http_count),
        )
        .route(
            "/admin/data/tables/{table}/writes",
            post(crate::databrowse::http_writes),
        )
        .route(
            "/admin/data/tables/{table}/reveal",
            post(crate::databrowse::http_reveal)
                .layer(axum::middleware::map_response(crate::auth_admin::no_store_layer)),
        )
        .route("/admin/data/audit", get(crate::databrowse::http_audit))
        .route(
            "/admin/env/{name}",
            get(crate::admin::env_get)
                .put(crate::admin::env_put)
                .delete(crate::admin::env_delete),
        )
}

/// 200 if the database responds and the engine is not shutting down; 503 otherwise. No details.
/// `VITRAL_METRICS_TOKEN` enables `/metrics`; without it the route does not exist (404).
/// It is sent as `Authorization: Bearer <token>`.
fn metrics_allowed(headers: &HeaderMap) -> Result<(), StatusCode> {
    use subtle::ConstantTimeEq;
    let Ok(token) = std::env::var("VITRAL_METRICS_TOKEN") else {
        return Err(StatusCode::NOT_FOUND);
    };
    // A short token is treated as not configured.
    if token.len() < 16 {
        return Err(StatusCode::NOT_FOUND);
    }
    let given = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    if given.len() == token.len() && bool::from(given.as_bytes().ct_eq(token.as_bytes())) {
        Ok(())
    } else {
        Err(StatusCode::UNAUTHORIZED)
    }
}

/// Engine histograms (see `metrics.rs`) plus the state of the job queue.
async fn metrics(State(engine): State<Arc<Engine>>, headers: HeaderMap) -> axum::response::Response {
    if let Err(code) = metrics_allowed(&headers) {
        return code.into_response();
    }
    let jobs: Result<(i64, i64, i64, Option<f64>), _> = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE status = 'pending'), \
                count(*) FILTER (WHERE status = 'pending' AND run_at <= now()), \
                count(*) FILTER (WHERE status = 'running'), \
                (extract(epoch FROM now() - min(run_at) FILTER (WHERE status = 'pending' AND run_at <= now())) * 1000)::float8 \
         FROM jobs",
    )
    .fetch_one(engine.pool())
    .await;
    let extra = match jobs {
        Ok((pending, due, running, oldest)) => serde_json::json!({
            "jobs_pending": pending,
            "jobs_due": due,
            "jobs_running": running,
            "oldest_due_job_ms": oldest.unwrap_or(0.0),
        }),
        Err(err) => {
            eprintln!("metrics: {err}");
            serde_json::json!({ "jobs_error": "could not read the queue" })
        }
    };
    axum::Json(crate::metrics::snapshot(extra)).into_response()
}

/// Reset metrics to zero.
async fn metrics_reset(headers: HeaderMap) -> axum::response::Response {
    if let Err(code) = metrics_allowed(&headers) {
        return code.into_response();
    }
    crate::metrics::reset();
    StatusCode::NO_CONTENT.into_response()
}

/// Public JWKS of the native issuer. 404 if the native issuer is off. Never includes the private key.
async fn jwks(State(engine): State<Arc<Engine>>) -> axum::response::Response {
    match engine.auth().jwks().await {
        Ok(Some(set)) => {
            let mut res = axum::Json(set).into_response();
            res.headers_mut().insert(
                header::CACHE_CONTROL,
                axum::http::HeaderValue::from_static("public, max-age=60"),
            );
            res
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(err) => {
            eprintln!("vitral: jwks: {err}");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
        }
    }
}

async fn health(State(engine): State<Arc<Engine>>) -> axum::response::Response {
    if engine.shutting_down() {
        return (StatusCode::SERVICE_UNAVAILABLE, "shutting down").into_response();
    }
    let ping = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        sqlx::query("SELECT 1").execute(engine.pool()),
    )
    .await;
    match ping {
        Ok(Ok(_)) => (StatusCode::OK, "ok").into_response(),
        _ => (StatusCode::SERVICE_UNAVAILABLE, "no database").into_response(),
    }
}

/// A browser can only open the WebSocket from an `allowedOrigins` origin (prevents CSWSH).
/// After that, nothing runs until an `authenticate` with a server key or a user JWT.
async fn ws(
    upgrade: WebSocketUpgrade,
    headers: HeaderMap,
    State(engine): State<Arc<Engine>>,
) -> axum::response::Response {
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    if let Some(origin) = &origin
        && !engine.auth().origin_allowed(origin)
    {
        return (StatusCode::FORBIDDEN, "origin not allowed").into_response();
    }
    let browser = origin.is_some();
    // Same cap as an HTTP body: the JSON is parsed before looking at the credential.
    let cap = limits::MAX_API_BODY_BYTES as usize;
    upgrade
        .max_message_size(cap)
        .max_frame_size(cap)
        .on_upgrade(move |socket| crate::cpu::track(crate::cpu::Area::TaskWs, handle_socket(engine, socket, browser)))
        .into_response()
}

fn drop_subscriptions(engine: &Arc<Engine>, ids: &mut Vec<String>) {
    for key in ids.drain(..) {
        engine.unsubscribe(&key);
    }
}

struct Conn {
    /// The server key it authenticated with, to check whether it was revoked. In memory only.
    key: Option<String>,
    /// When, and at which revocation generation, `key` was last validated.
    key_checked: Option<(std::time::Instant, u64)>,
    /// Prefix of this connection's subscriptions in the engine.
    scope: String,
    browser: bool,
    who: Option<Principal>,
    /// Instants of recent `authenticate` calls (cap per window).
    auths: std::collections::VecDeque<std::time::Instant>,
    inflight: Arc<tokio::sync::Semaphore>,
    /// This connection's slot in the connection cap of each tenant it touched (`quota.rs`).
    tenants: std::collections::HashMap<usize, crate::quota::Slot>,
}

/// CPU of each HTTP request (WebSockets are counted separately, in their own task).
async fn track_http(req: axum::extract::Request, next: axum::middleware::Next) -> axum::response::Response {
    crate::cpu::track(crate::cpu::Area::TaskHttp, next.run(req)).await
}

async fn handle_socket(engine: Arc<Engine>, socket: WebSocket, browser: bool) {
    let mut conn = Conn {
        key: None,
        key_checked: None,
        scope: ulid::Ulid::new().to_string(),
        browser,
        who: None,
        auths: Default::default(),
        inflight: Arc::new(tokio::sync::Semaphore::new(env_usize(
            "VITRAL_WS_MAX_INFLIGHT",
            limits::WS_MAX_INFLIGHT,
        ))),
        tenants: Default::default(),
    };
    let (mut sink, mut stream) = socket.split();
    let (out_tx, mut out_rx) =
        crate::subscribe::Outbound::channel(engine.ws_out_enqueued_counter());
    let max_queue = env_usize("VITRAL_WS_MAX_QUEUE", limits::WS_MAX_QUEUE);
    let queue_engine = engine.clone();
    // The read loop asks the writer to close with a code (the sink belongs to the writer).
    let (close_tx, mut close_rx) = tokio::sync::oneshot::channel::<(u16, &'static str)>();
    let mut writer = tokio::spawn(crate::cpu::track(crate::cpu::Area::TaskWsWriter, async move {
        loop {
            let text = tokio::select! {
                biased;
                close = &mut close_rx => {
                    if let Ok((code, reason)) = close {
                        let frame = Message::Close(Some(axum::extract::ws::CloseFrame {
                            code,
                            reason: reason.into(),
                        }));
                        let _ = tokio::time::timeout(limits::WS_SEND_TIMEOUT, sink.send(frame)).await;
                    }
                    break;
                }
                text = out_rx.recv() => match text {
                    Some(text) => text,
                    None => break,
                },
            };
            // It is no longer in the queue. It is subtracted before the cutoff: the observed
            // depth is what is still queued, not this message.
            queue_engine.note_ws_out_taken();
            // A client that does not read cannot grow memory without bound: it gets cut off.
            // This is only checked when taking a message. A stuck `send` (the TCP window
            // full) does not look at the queue again: it waits at most `WS_SEND_TIMEOUT`
            // and, if that expires, exits without 1008. The cutoff counter goes up when it is decided,
            // before the Close.
            if out_rx.len() > max_queue {
                queue_engine.note_ws_queue_close();
                let _ = sink
                    .send(Message::Close(Some(axum::extract::ws::CloseFrame {
                        code: 1008,
                        reason: "queue full".into(),
                    })))
                    .await;
                break;
            }
            // A stuck send (the client does not read and the TCP window filled up) also cuts off:
            // while it waits, the queue is not checked.
            // CPU of the send's first poll (framing and writing); if the socket is not ready, the
            // rest runs afterwards and is not counted here.
            let send = sink.send(Message::Text(text.into()));
            tokio::pin!(send);
            // A poll does not block (it returns Pending); the rest stays under the `timeout`.
            let cpu0 = crate::cpu::thread_ns_opt();
            let first = futures_util::poll!(&mut send);
            crate::cpu::since(crate::cpu::Area::WsSend, cpu0);
            let sent = match first {
                std::task::Poll::Ready(done) => Ok(done),
                std::task::Poll::Pending => tokio::time::timeout(limits::WS_SEND_TIMEOUT, send).await,
            };
            match sent {
                Ok(Ok(())) => {}
                _ => break,
            }
        }
    }));
    let mut ids = Vec::new();
    // A socket that never presents a valid credential does not stay open: it is closed with 1008
    // `VITRAL_WS_AUTH_TIMEOUT_SECS` after opening. After the first
    // `authenticate` that passes, the deadline no longer runs (a `token: null` does not re-arm it).
    let auth_timeout = std::time::Duration::from_secs(
        env_usize("VITRAL_WS_AUTH_TIMEOUT_SECS", limits::WS_AUTH_TIMEOUT_SECS as usize) as u64,
    );
    let auth_deadline = tokio::time::sleep(auth_timeout);
    tokio::pin!(auth_deadline);
    let mut authed = false;
    let mut close_tx = Some(close_tx);
    loop {
        let incoming = tokio::select! {
            incoming = stream.next() => Some(incoming),
            _ = &mut writer => break,
            _ = &mut auth_deadline, if !authed => None,
        };
        let Some(incoming) = incoming else {
            if let Some(close) = close_tx.take() {
                let _ = close.send((1008, "not authenticated"));
            }
            let _ = tokio::time::timeout(limits::WS_SEND_TIMEOUT, &mut writer).await;
            break;
        };
        // A message or frame over the cap arrives as an error and closes the socket.
        let Some(Ok(incoming)) = incoming else { break };
        let Message::Text(text) = incoming else {
            continue;
        };
        on_text(&engine, &mut conn, text.as_str(), &out_tx, &mut ids).await;
        authed |= conn.who.is_some();
    }
    for id in ids {
        engine.unsubscribe(&id);
    }
    drop(out_tx);
    writer.abort();
}

async fn on_text(
    engine: &Arc<Engine>,
    conn: &mut Conn,
    text: &str,
    out: &crate::subscribe::Outbound,
    ids: &mut Vec<String>,
) {
    let parsed = {
        let _cpu = crate::cpu::Scope::new(crate::cpu::Area::WsRecv);
        serde_json::from_str::<Value>(text)
    };
    let msg: Value = match parsed {
        Ok(value) => value,
        Err(_) => {
            let _ = out.send(error_msg("", "invalid json"));
            return;
        }
    };
    let kind = msg.get("type").and_then(Value::as_str).unwrap_or("");
    let id = msg
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if kind == "unsubscribe" {
        let key = format!("{}:{id}", conn.scope);
        engine.unsubscribe(&key);
        ids.retain(|item| item != &key);
        return;
    }
    if kind == "authenticate" {
        // Switching or closing the session cuts off, first, the subscriptions made with the previous one.
        drop_subscriptions(engine, ids);
        let now = std::time::Instant::now();
        while conn.auths.front().is_some_and(|t| now.duration_since(*t) > limits::WS_AUTH_WINDOW) {
            conn.auths.pop_front();
        }
        if conn.auths.len() >= limits::WS_MAX_AUTH {
            conn.who = None;
            conn.key = None;
            let _ = out.send(error_msg(&id, "too many authenticate"));
            return;
        }
        conn.auths.push_back(now);
        authenticate(engine, conn, &id, msg.get("token"), out).await;
        return;
    }
    if !matches!(kind, "subscribe" | "mutation") {
        let _ = out.send(error_msg(&id, "unknown message"));
        return;
    }
    let who = match &conn.who {
        None => {
            let _ = out.send(error_msg(&id, "not authenticated"));
            return;
        }
        Some(Principal::User(identity)) if identity.expired() => {
            conn.who = None;
            drop_subscriptions(engine, ids);
            let _ = out.send(error_msg(&id, "token expired"));
            return;
        }
        Some(Principal::Server(scope)) if key_fresh(conn.key_checked, engine.key_generation()) => {
            Principal::Server(scope.clone())
        }
        Some(Principal::Server(_)) => {
            // A revoked key also stops working on an already open socket. It is checked again
            // after a revocation NOTIFY or once WS_KEY_RECHECK_SECS passes, not on every message: before, it was
            // two statements per message in the read loop, competing for the pool.
            let generation = engine.key_generation();
            let checked = match conn.key.as_deref() {
                Some(key) => apikeys::authenticate(engine.pool(), key).await,
                None => Err(AuthError::Unauthorized),
            };
            match checked {
                Ok(scope) => {
                    conn.key_checked = Some((std::time::Instant::now(), generation));
                    conn.who = Some(Principal::Server(scope.clone()));
                    Principal::Server(scope)
                }
                // No free connection (e.g. the pool timed out waiting) does not mean a revoked key:
                // only this message is rejected, and the session and its subscriptions carry on.
                Err(AuthError::Unavailable) => {
                    let _ = out.send(error_msg(&id, "server busy"));
                    return;
                }
                Err(AuthError::Unauthorized) => {
                    conn.who = None;
                    conn.key = None;
                    conn.key_checked = None;
                    drop_subscriptions(engine, ids);
                    let _ = out.send(error_msg(&id, "invalid key"));
                    return;
                }
            }
        }
        Some(who) => who.clone(),
    };
    // The first time the connection touches a tenant it takes a slot in that tenant's connection cap.
    // Counted per counter (not per name): tenants that go to `(otros)` share one.
    let tenant = who.tenant(msg.get("args").unwrap_or(&Value::Null));
    let usage = crate::tenants::usage(tenant);
    let counter = Arc::as_ptr(&usage) as usize;
    if let std::collections::hash_map::Entry::Vacant(entry) = conn.tenants.entry(counter) {
        match crate::quota::connection_slot(&usage, tenant) {
            Ok(slot) => {
                entry.insert(slot);
            }
            Err(limited) => {
                let _ = out.send(limited_msg(&id, &limited));
                return;
            }
        }
    }
    match kind {
        "subscribe" => {
            let Some(name) = msg.get("fn").and_then(Value::as_str) else {
                let _ = out.send(error_msg(&id, "missing fn"));
                return;
            };
            let args = msg.get("args").cloned().unwrap_or(serde_json::json!({}));
            let key = format!("{}:{id}", conn.scope);
            if !ids.contains(&key)
                && ids.len() >= env_usize("VITRAL_WS_MAX_SUBSCRIPTIONS", limits::WS_MAX_SUBSCRIPTIONS)
            {
                let _ = out.send(error_msg(&id, "too many subscriptions"));
                return;
            }
            // Re-subscribing with the same id does not take another slot.
            if !ids.contains(&key) {
                ids.push(key.clone());
            }
            if let Err(err) = engine
                .subscribe(key.clone(), id.clone(), name.to_string(), args, &who, out.clone())
                .await
            {
                ids.retain(|item| item != &key);
                engine.unsubscribe(&key);
                let _ = out.send(fail_msg(&id, &err, name));
            }
        }
        "mutation" => {
            let Some(name) = msg.get("fn").and_then(Value::as_str).map(str::to_string) else {
                let _ = out.send(error_msg(&id, "missing fn"));
                return;
            };
            let idem = match crate::idempotency::parse_key(msg.get("idempotencyKey")) {
                Ok(key) => key,
                Err(message) => {
                    let _ = out.send(error_msg(&id, message));
                    return;
                }
            };
            let args = msg.get("args").cloned().unwrap_or(serde_json::json!({}));
            let Ok(permit) = conn.inflight.clone().try_acquire_owned() else {
                let _ = out.send(error_msg(&id, "too many mutations in progress"));
                return;
            };
            let engine = engine.clone();
            let out = out.clone();
            tokio::spawn(crate::cpu::track(crate::cpu::Area::TaskMutation, async move {
                let _permit = permit;
                match engine.mutation(&name, &args, &who, idem.as_deref()).await {
                    Ok(done) => {
                        let mut msg = serde_json::json!({
                            "type": "mutation_ok",
                            "id": id,
                            "commit": done.commit,
                            "result": done.result,
                        });
                        if done.replayed {
                            msg["replayed"] = serde_json::Value::Bool(true);
                            msg["logLines"] = serde_json::json!([]);
                        } else if !done.logs.is_empty() {
                            msg["logLines"] = done.logs.into();
                        }
                        let _ = out.send(msg.to_string());
                    }
                    Err(err) => {
                        let _ = out.send(fail_msg(&id, &err, &name));
                    }
                }
            }));
        }
        _ => {
            let _ = out.send(error_msg(&id, "unknown message"));
        }
    }
}

async fn authenticate(
    engine: &Arc<Engine>,
    conn: &mut Conn,
    id: &str,
    token: Option<&Value>,
    out: &crate::subscribe::Outbound,
) {
    let token = match token {
        None | Some(Value::Null) => {
            conn.who = None;
            conn.key = None;
            let _ = out.send(authenticated_msg(id, None));
            return;
        }
        Some(Value::String(token)) if !token.is_empty() => token.as_str(),
        Some(_) => {
            let _ = out.send(error_msg(id, "invalid token"));
            return;
        }
    };
    // A failure leaves the connection without a credential: it does not keep the previous one.
    conn.who = None;
    conn.key = None;
    conn.key_checked = None;
    if apikeys::is_server_key(token) {
        if conn.browser {
            let _ = out.send(error_msg(id, "a server key cannot be used from a browser"));
            return;
        }
        let generation = engine.key_generation();
        match apikeys::authenticate(engine.pool(), token).await {
            Ok(scope) => {
                conn.who = Some(Principal::Server(scope));
                conn.key = Some(token.to_string());
                conn.key_checked = Some((std::time::Instant::now(), generation));
                let _ = out.send(authenticated_msg(id, None));
            }
            Err(AuthError::Unauthorized) => {
                let _ = out.send(error_msg(id, "invalid key"));
            }
            Err(AuthError::Unavailable) => {
                let _ = out.send(error_msg(id, "internal error"));
            }
        }
        return;
    }
    match engine.auth().verify(token).await {
        Ok(identity) => {
            let _ = out.send(authenticated_msg(id, Some(&identity.value)));
            conn.who = Some(Principal::User(identity));
        }
        Err(crate::auth::AuthFail::NotLoggedIn) => {
            let _ = out.send(error_msg(id, "NOT_LOGGED_IN"));
        }
        Err(crate::auth::AuthFail::Unavailable) => {
            let _ = out.send(error_msg(id, "internal error"));
        }
        Err(crate::auth::AuthFail::Invalid | crate::auth::AuthFail::Disabled) => {
            let _ = out.send(error_msg(id, "invalid token"));
        }
    }
}

fn authenticated_msg(id: &str, identity: Option<&Value>) -> String {
    serde_json::json!({
        "type": "authenticated",
        "id": id,
        "identity": identity.cloned().unwrap_or(Value::Null),
        "idempotency": true,
    })
    .to_string()
}

/// A tenant limit: the message plus `code`, `limit`, `retryAfterMs` (like `errorData` over HTTP).
fn limited_msg(id: &str, limited: &crate::quota::Limited) -> String {
    let mut msg = serde_json::json!({
        "type": "error",
        "id": id,
        "message": limited.message,
    });
    if let (Some(m), Value::Object(data)) = (msg.as_object_mut(), limited.data()) {
        m.extend(data);
    }
    msg.to_string()
}

fn fail_msg(id: &str, err: &crate::isolate::CallFail, what: &str) -> String {
    match err {
        crate::isolate::CallFail::Limited(limited) => limited_msg(id, limited),
        other => error_msg(id, &other.public_message(what)),
    }
}

fn error_msg(id: &str, message: &str) -> String {
    serde_json::json!({
        "type": "error",
        "id": id,
        "message": message,
    })
    .to_string()
}

/// The cached key validation is still good if there were no revocations since then and it has not expired.
fn key_fresh(checked: Option<(std::time::Instant, u64)>, generation: u64) -> bool {
    let ttl = std::time::Duration::from_secs(env_usize("VITRAL_WS_KEY_RECHECK_SECS", limits::WS_KEY_RECHECK_SECS as usize) as u64);
    checked.is_some_and(|(at, seen)| seen == generation && at.elapsed() < ttl)
}

#[cfg(test)]
mod key_cache_tests {
    use super::key_fresh;
    use std::time::{Duration, Instant};

    #[test]
    fn cached_validation_expires_on_revocation_or_deadline() {
        let now = Instant::now();
        assert!(key_fresh(Some((now, 3)), 3));
        assert!(!key_fresh(Some((now, 3)), 4), "a revocation NOTIFY forces a recheck");
        assert!(!key_fresh(None, 0));
        if let Some(old) = now.checked_sub(Duration::from_secs(31)) {
            assert!(!key_fresh(Some((old, 3)), 3), "expires after 30 s");
        }
    }
}
