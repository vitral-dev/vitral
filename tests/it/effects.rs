use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use vitral::harness::{self, TestServer, WsClient};
use vitral::jobs::JobTick;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Clone)]
struct Hook {
    hits: Arc<AtomicUsize>,
    seen: Arc<Mutex<Vec<(String, String)>>>,
}

async fn start_hook() -> (String, Hook) {
    let hook = Hook {
        hits: Arc::new(AtomicUsize::new(0)),
        seen: Arc::new(Mutex::new(Vec::new())),
    };
    let app = Router::new()
        .route("/hook", post(record))
        .with_state(hook.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let addr = format!("127.0.0.1:{port}");
    for _ in 0..50 {
        if tokio::net::TcpStream::connect(&addr).await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    (format!("http://{addr}/hook"), hook)
}

async fn record(State(hook): State<Hook>, headers: HeaderMap, body: String) -> StatusCode {
    hook.hits.fetch_add(1, Ordering::SeqCst);
    let idem = headers
        .get("idempotency-key")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    hook.seen.lock().unwrap().push((idem, body));
    StatusCode::OK
}

fn status_of(result: &Value) -> Option<&str> {
    result
        .as_array()
        .and_then(|rows| rows.first())
        .and_then(|doc| doc.get("status"))
        .and_then(Value::as_str)
}

async fn wait_ping(client: &WsClient, status: &str, after_commit: i64) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        for msg in client.results("c1") {
            if harness::as_i64(&msg["commit"]) > after_commit
                && status_of(&msg["result"]) == Some(status)
            {
                return msg;
            }
        }
        if tokio::time::Instant::now() > deadline {
            panic!("{status} never arrived: {:?}", client.results("c1"));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
#[allow(non_snake_case)]
async fn if_the_mutation_fails_there_is_no_HTTP() {
    let (url, hook) = start_hook().await;
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let msg = client
        .mutate(
            "m1",
            "requestPing",
            json!({
                "tenantId": "A",
                "url": url,
                "fail": true,
                "failFirstAttempt": false,
            }),
        )
        .await
        .unwrap();
    assert_eq!(msg["type"], "error", "{msg}");
    assert!(
        msg["message"].as_str().unwrap_or("").contains("fail"),
        "{msg}"
    );
    let jobs: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM jobs")
        .fetch_one(server.pool())
        .await
        .unwrap();
    let pings: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM documents WHERE table_name = 'pings'")
            .fetch_one(server.pool())
            .await
            .unwrap();
    assert_eq!(jobs, 0);
    assert_eq!(pings, 0);
    let tick = server.tick_job().await.unwrap();
    assert_eq!(tick, JobTick::Empty);
    assert_eq!(hook.hits.load(Ordering::SeqCst), 0);

    let denied = client
        .mutate(
            "m2",
            "deliverPing",
            json!({
                "tenantId": "A",
                "pingId": "x",
                "url": url,
                "failFirstAttempt": false,
            }),
        )
        .await
        .unwrap();
    assert_eq!(denied["type"], "error", "{denied}");
    let subscribed = client
        .subscribe(
            "s1",
            "deliverPing",
            json!({
                "tenantId": "A",
                "pingId": "x",
                "url": url,
                "failFirstAttempt": false,
            }),
        )
        .await
        .unwrap();
    assert_eq!(subscribed["type"], "error", "{subscribed}");
    assert_eq!(hook.hits.load(Ordering::SeqCst), 0);
    server.shutdown().await;
}

#[tokio::test]
async fn retry_does_not_repeat_already_recorded_steps() {
    let (url, hook) = start_hook().await;
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let msg = client
        .mutate(
            "m1",
            "requestPing",
            json!({
                "tenantId": "A",
                "url": url,
                "fail": false,
                "failFirstAttempt": true,
            }),
        )
        .await
        .unwrap();
    assert_eq!(msg["type"], "mutation_ok", "{msg}");

    let first = server.tick_job().await.unwrap();
    assert_eq!(first, JobTick::Failed);
    assert_eq!(hook.hits.load(Ordering::SeqCst), 1);
    let (status, attempts): (String, i32) = sqlx::query_as("SELECT status, attempts FROM jobs")
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(status, "pending");
    assert_eq!(attempts, 1);
    let sent: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM documents WHERE table_name = 'pings' AND data->>'status' = 'sent'",
    )
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert_eq!(sent, 0);

    sqlx::query("UPDATE jobs SET run_at = to_timestamp(0) WHERE status = 'pending'")
        .execute(server.pool())
        .await
        .unwrap();
    let second = server.tick_job().await.unwrap();
    assert_eq!(second, JobTick::Ran);
    assert_eq!(hook.hits.load(Ordering::SeqCst), 1);

    let seen = hook.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    let body: Value = serde_json::from_str(&seen[0].1).unwrap();
    let ping_id = body["pingId"].as_str().unwrap();
    assert_eq!(seen[0].0, format!("{ping_id}:0"));

    let effects: Vec<(String, String)> =
        sqlx::query_as("SELECT key, kind FROM effects ORDER BY key")
            .fetch_all(server.pool())
            .await
            .unwrap();
    assert_eq!(
        effects,
        vec![
            (format!("{ping_id}:0"), "fetch".to_string()),
            (format!("{ping_id}:1"), "mutation".to_string()),
        ]
    );
    let data: Value = sqlx::query_scalar("SELECT data FROM documents WHERE table_name = 'pings'")
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(data["status"], "sent");
    assert_eq!(harness::as_i64(&data["httpStatus"]), 200);
    let done: (String, i32) = sqlx::query_as("SELECT status, attempts FROM jobs")
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(done.0, "done");
    assert_eq!(done.1, 1);
    server.shutdown().await;
}

#[tokio::test]
async fn screen_sees_status_when_result_mutation_commits() {
    let (url, hook) = start_hook().await;
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let photo = client
        .subscribe("c1", "listPings", json!({"tenantId": "A"}))
        .await
        .unwrap();
    assert_eq!(photo["type"], "result", "{photo}");
    assert!(photo["result"].as_array().unwrap().is_empty());
    let before = harness::as_i64(&photo["commit"]);
    let created = client
        .mutate(
            "m1",
            "requestPing",
            json!({
                "tenantId": "A",
                "url": url,
                "fail": false,
                "failFirstAttempt": false,
            }),
        )
        .await
        .unwrap();
    assert_eq!(created["type"], "mutation_ok", "{created}");
    let requested = wait_ping(&client, "requested", before).await;
    let mid = harness::as_i64(&requested["commit"]);
    assert!(mid > before);

    let tick = server.tick_job().await.unwrap();
    assert_eq!(tick, JobTick::Ran);
    let sent = wait_ping(&client, "sent", mid).await;
    assert!(harness::as_i64(&sent["commit"]) > mid);
    assert_eq!(hook.hits.load(Ordering::SeqCst), 1);
    assert_eq!(harness::as_i64(&sent["result"][0]["httpStatus"]), 200);
    server.shutdown().await;
}

#[tokio::test]
async fn query_has_no_fetch() {
    let dir = std::env::temp_dir().join(format!("vitral-fetch-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("probe.ts"),
        r#"
query("probe", {
  access: { public: "test: durable action steps" },
  args: {},
  handler: async (ctx) => {
    return {
      fetch: typeof ctx.fetch,
      runMutation: typeof ctx.runMutation,
      attempt: typeof ctx.attempt,
    };
  },
});
"#,
    )
    .unwrap();
    let server = TestServer::start(&dir, false).await.unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let msg = client.subscribe("c1", "probe", json!({})).await.unwrap();
    assert_eq!(msg["type"], "result", "{msg}");
    for key in ["fetch", "runMutation", "attempt"] {
        assert_eq!(msg["result"][key], "undefined", "{key}: {msg}");
    }
    server.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

const PULL_SCENE: &str = r#"
query("noop", {
  access: { public: "test: durable action steps" },
  args: {},
  handler: async () => [],
});

mutation("schedulePull", {
  access: { public: "test: durable action steps" },
  args: { url: v.string(), idempotencyKey: v.string(), failOn: v.number() },
  handler: async (ctx, args) => {
    await ctx.scheduler.runAt(
      ctx.now(),
      "pull",
      { url: args.url, failOn: args.failOn },
      { idempotencyKey: args.idempotencyKey },
    );
  },
});

internalAction("pull", {
  args: { url: v.string(), failOn: v.number() },
  handler: async (ctx, args) => {
    const res = await ctx.fetch(args.url, { method: "GET" });
    if (res.status === args.failOn) throw new Error("status " + res.status);
    await ctx.runMutation("note", { status: res.status, body: res.body });
  },
});

mutation("note", {
  access: { public: "test: durable action steps" },
  args: { status: v.number(), body: v.string() },
  handler: async (ctx, args) => {
    await ctx.db.insert("notes", {
      id: "note",
      tenantId: "A",
      status: args.status,
      body: args.body,
    });
  },
});
"#;

const RAW_PULL_SCENE: &str = r#"
query("noop", {
  access: { public: "test: durable action steps" },
  args: {},
  handler: async () => [],
});

mutation("schedulePull", {
  access: { public: "test: durable action steps" },
  args: { url: v.string(), idempotencyKey: v.string() },
  handler: async (ctx, args) => {
    await ctx.scheduler.runAt(
      ctx.now(),
      "pull",
      { url: args.url },
      { idempotencyKey: args.idempotencyKey },
    );
  },
});

internalAction("pull", {
  args: { url: v.string() },
  handler: async (ctx, args) => {
    await ctx.fetch(args.url, { method: "GET" });
  },
});
"#;

#[derive(Clone)]
struct SeqHook {
    hits: Arc<AtomicUsize>,
    keys: Arc<Mutex<Vec<String>>>,
    first: StatusCode,
    then: StatusCode,
}

async fn start_seq(first: StatusCode, then: StatusCode) -> (String, SeqHook) {
    let hook = SeqHook {
        hits: Arc::new(AtomicUsize::new(0)),
        keys: Arc::new(Mutex::new(Vec::new())),
        first,
        then,
    };
    let app = Router::new()
        .route("/hook", get(seq))
        .with_state(hook.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let addr = format!("127.0.0.1:{port}");
    for _ in 0..50 {
        if tokio::net::TcpStream::connect(&addr).await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    (format!("http://{addr}/hook"), hook)
}

async fn seq(State(hook): State<SeqHook>, headers: HeaderMap) -> (StatusCode, &'static str) {
    let n = hook.hits.fetch_add(1, Ordering::SeqCst);
    let idem = headers
        .get("idempotency-key")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    hook.keys.lock().unwrap().push(idem);
    if n == 0 {
        (hook.first, "no")
    } else {
        (hook.then, "ok")
    }
}

fn scratch(name: &str) -> std::path::PathBuf {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("vitral-{name}-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn server_with(name: &str, source: &str) -> (TestServer, std::path::PathBuf) {
    let dir = scratch(name);
    std::fs::write(dir.join("scene.ts"), source).unwrap();
    let server = TestServer::start(&dir, false).await.unwrap();
    (server, dir)
}

async fn due_key(server: &TestServer, key: &str) {
    sqlx::query(
        "UPDATE jobs SET run_at = to_timestamp(0) \
         WHERE idempotency_key = $1 AND status = 'pending'",
    )
    .bind(key)
    .execute(server.pool())
    .await
    .unwrap();
}

async fn effect_count(server: &TestServer) -> i64 {
    sqlx::query_scalar("SELECT count(*)::bigint FROM effects")
        .fetch_one(server.pool())
        .await
        .unwrap()
}

async fn job_error(server: &TestServer, key: &str) -> String {
    let err: Option<String> =
        sqlx::query_scalar("SELECT last_error FROM jobs WHERE idempotency_key = $1")
            .bind(key)
            .fetch_one(server.pool())
            .await
            .unwrap();
    err.unwrap_or_default()
}

async fn retry_repeats_fetch(status: u16) {
    let (url, hook) = start_seq(StatusCode::from_u16(status).unwrap(), StatusCode::OK).await;
    let (server, dir) = server_with("fetch-retry", PULL_SCENE).await;
    let client = WsClient::connect(&server.url).await.unwrap();
    let key = format!("retry-{status}");
    let scheduled = client
        .mutate(
            "m1",
            "schedulePull",
            json!({
                "url": url,
                "idempotencyKey": key,
                "failOn": status,
            }),
        )
        .await
        .unwrap();
    assert_eq!(scheduled["type"], "mutation_ok", "{scheduled}");
    due_key(&server, &key).await;
    let first = server.tick_job().await.unwrap();
    assert_eq!(first, JobTick::Failed);
    assert_eq!(hook.hits.load(Ordering::SeqCst), 1);
    assert_eq!(effect_count(&server).await, 0);
    let err = job_error(&server, &key).await;
    assert!(err.contains(&status.to_string()), "{err}");

    due_key(&server, &key).await;
    let second = server.tick_job().await.unwrap();
    assert_eq!(second, JobTick::Ran);
    assert_eq!(hook.hits.load(Ordering::SeqCst), 2);
    let seen = hook.keys.lock().unwrap().clone();
    assert_eq!(seen, vec![format!("{key}:0"), format!("{key}:0")]);
    let fetch: Value = sqlx::query_scalar("SELECT result FROM effects WHERE kind = 'fetch'")
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(harness::as_i64(&fetch["status"]), 200);
    assert_eq!(fetch["body"], "ok");
    let stored: Vec<(String, String)> =
        sqlx::query_as("SELECT key, kind FROM effects ORDER BY key")
            .fetch_all(server.pool())
            .await
            .unwrap();
    assert_eq!(
        stored,
        vec![
            (format!("{key}:0"), "fetch".to_string()),
            (format!("{key}:1"), "mutation".to_string()),
        ]
    );
    server.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn status_500_is_not_guarded_and_retry_calls_again() {
    retry_repeats_fetch(500).await;
}

#[tokio::test]
async fn status_429_is_not_guarded_and_retry_calls_again() {
    retry_repeats_fetch(429).await;
}

#[tokio::test]
async fn status_400_is_stored_and_retry_does_not_call() {
    let (url, hook) = start_seq(StatusCode::BAD_REQUEST, StatusCode::BAD_REQUEST).await;
    let (server, dir) = server_with("fetch-400", PULL_SCENE).await;
    let client = WsClient::connect(&server.url).await.unwrap();
    let key = "retry-400";
    let scheduled = client
        .mutate(
            "m1",
            "schedulePull",
            json!({
                "url": url,
                "idempotencyKey": key,
                "failOn": 400,
            }),
        )
        .await
        .unwrap();
    assert_eq!(scheduled["type"], "mutation_ok", "{scheduled}");
    due_key(&server, key).await;
    let first = server.tick_job().await.unwrap();
    assert_eq!(first, JobTick::Failed);
    assert_eq!(hook.hits.load(Ordering::SeqCst), 1);
    assert_eq!(effect_count(&server).await, 1);
    let fetch: Value = sqlx::query_scalar("SELECT result FROM effects WHERE kind = 'fetch'")
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(harness::as_i64(&fetch["status"]), 400);

    due_key(&server, key).await;
    let second = server.tick_job().await.unwrap();
    assert_eq!(second, JobTick::Failed);
    assert_eq!(hook.hits.load(Ordering::SeqCst), 1);
    assert_eq!(effect_count(&server).await, 1);
    let seen = hook.keys.lock().unwrap().clone();
    assert_eq!(seen, vec![format!("{key}:0")]);
    server.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

async fn read_http_head(sock: &mut tokio::net::TcpStream) -> String {
    let mut buf = vec![0u8; 4096];
    let mut seen = 0usize;
    loop {
        if seen >= buf.len() {
            break;
        }
        match sock.read(&mut buf[seen..]).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                seen += n;
                if buf[..seen].windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
        }
    }
    String::from_utf8_lossy(&buf[..seen]).into_owned()
}

fn response_with_length(status: &str, len: u64) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status}\r\nX-Marker: yes\r\nContent-Type: text/plain\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
    )
    .into_bytes()
}

fn response_chunked(status: &str, len: usize) -> Vec<u8> {
    let mut out = format!("HTTP/1.1 {status}\r\nX-Marker: yes\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n")
        .into_bytes();
    out.extend_from_slice(format!("{len:x}\r\n").as_bytes());
    out.extend(vec![b'a'; len]);
    out.extend_from_slice(b"\r\n0\r\n\r\n");
    out
}

async fn start_raw() -> (String, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits_task = hits.clone();
    let cap = usize::try_from(vitral::limits::MAX_FETCH_BODY_BYTES).unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let hits_task = hits_task.clone();
            tokio::spawn(async move {
                let head = read_http_head(&mut sock).await;
                if !head.contains("GET ") {
                    return;
                }
                hits_task.fetch_add(1, Ordering::SeqCst);
                let response = if head.contains("GET /chunk ") {
                    response_chunked("200 OK", cap + 1)
                } else if head.contains("GET /404 ") {
                    response_with_length(
                        "404 Not Found",
                        vitral::limits::MAX_FETCH_BODY_BYTES + 1,
                    )
                } else if head.contains("GET /503 ") {
                    response_chunked("503 Service Unavailable", cap + 1)
                } else {
                    response_with_length("200 OK", vitral::limits::MAX_FETCH_BODY_BYTES + 1)
                };
                let _ = sock.write_all(&response).await;
            });
        }
    });
    let addr = format!("127.0.0.1:{port}");
    for _ in 0..50 {
        if tokio::net::TcpStream::connect(&addr).await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    (format!("http://{addr}"), hits)
}

async fn too_large_marker(server: &TestServer, key: &str) -> Value {
    sqlx::query_scalar("SELECT result FROM effects WHERE key = $1")
        .bind(format!("{key}:0"))
        .fetch_one(server.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn success_over_limit_stays_marked_and_retry_does_not_call() {
    let (base, hits) = start_raw().await;
    let (server, dir) = server_with("fetch-body", RAW_PULL_SCENE).await;
    let client = WsClient::connect(&server.url).await.unwrap();

    let len_key = "body-length";
    let scheduled = client
        .mutate(
            "m1",
            "schedulePull",
            json!({
                "url": format!("{base}/len"),
                "idempotencyKey": len_key,
            }),
        )
        .await
        .unwrap();
    assert_eq!(scheduled["type"], "mutation_ok", "{scheduled}");
    due_key(&server, len_key).await;
    let first = server.tick_job().await.unwrap();
    assert_eq!(first, JobTick::Failed);
    let err = job_error(&server, len_key).await;
    assert!(err.contains("exceeds the limit"), "{err}");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let marker = too_large_marker(&server, len_key).await;
    assert_eq!(harness::as_i64(&marker["status"]), 200);
    assert_eq!(marker["bodyTooLarge"], true);
    assert_eq!(marker["body"], "");
    assert_eq!(marker["headers"]["x-marker"], "yes");

    // The retry repeats the error from the row: there is no second call.
    due_key(&server, len_key).await;
    let second = server.tick_job().await.unwrap();
    assert_eq!(second, JobTick::Failed);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(effect_count(&server).await, 1);
    let again = job_error(&server, len_key).await;
    assert!(again.contains("exceeds the limit"), "{again}");

    let chunk_key = "body-chunk";
    let scheduled = client
        .mutate(
            "m2",
            "schedulePull",
            json!({
                "url": format!("{base}/chunk"),
                "idempotencyKey": chunk_key,
            }),
        )
        .await
        .unwrap();
    assert_eq!(scheduled["type"], "mutation_ok", "{scheduled}");
    due_key(&server, chunk_key).await;
    let third = server.tick_job().await.unwrap();
    assert_eq!(third, JobTick::Failed);
    let err = job_error(&server, chunk_key).await;
    assert!(err.contains("exceeds the limit"), "{err}");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    let marker = too_large_marker(&server, chunk_key).await;
    assert_eq!(marker["bodyTooLarge"], true);
    due_key(&server, chunk_key).await;
    assert_eq!(server.tick_job().await.unwrap(), JobTick::Failed);
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    server.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

const HANDLE_SCENE: &str = r#"
query("noop", {
  access: { public: "test: durable action steps" },
  args: {},
  handler: async () => [],
});

mutation("schedulePull", {
  access: { public: "test: durable action steps" },
  args: { url: v.string(), idempotencyKey: v.string(), mode: v.string() },
  handler: async (ctx, args) => {
    await ctx.scheduler.runAt(
      ctx.now(),
      "pull",
      { url: args.url, mode: args.mode },
      { idempotencyKey: args.idempotencyKey },
    );
  },
});

internalAction("pull", {
  args: { url: v.string(), mode: v.string() },
  handler: async (ctx, args) => {
    const res = await ctx.fetch(args.url, { method: "GET" });
    if (args.mode === "throwOn5xx" && res.status >= 500) throw new Error("status " + res.status);
    await ctx.runMutation("note", {
      status: res.status,
      tooLarge: res.bodyTooLarge === true,
    });
    if (args.mode === "recordThenThrow" && res.status >= 500) {
      throw new Error("status " + res.status);
    }
  },
});

mutation("note", {
  access: { public: "test: durable action steps" },
  args: { status: v.number(), tooLarge: v.boolean() },
  handler: async (ctx, args) => {
    await ctx.db.insert("notes", {
      id: "note",
      tenantId: "A",
      status: args.status,
      tooLarge: args.tooLarge,
    });
  },
});
"#;

async fn schedule_mode(server: &TestServer, url: &str, key: &str, mode: &str) {
    let client = WsClient::connect(&server.url).await.unwrap();
    let scheduled = client
        .mutate(
            "m1",
            "schedulePull",
            json!({ "url": url, "idempotencyKey": key, "mode": mode }),
        )
        .await
        .unwrap();
    assert_eq!(scheduled["type"], "mutation_ok", "{scheduled}");
    due_key(server, key).await;
}

async fn note(server: &TestServer) -> Option<Value> {
    sqlx::query_scalar("SELECT data FROM documents WHERE table_name = 'notes' AND id = 'note'")
        .fetch_optional(server.pool())
        .await
        .unwrap()
}

/// Simulates the process dying after the action finished and before it was marked `done`.
async fn back_to_pending(server: &TestServer, key: &str) {
    sqlx::query(
        "UPDATE jobs SET status = 'pending', run_at = to_timestamp(0), \
         locked_at = NULL, locked_by = NULL WHERE idempotency_key = $1",
    )
    .bind(key)
    .execute(server.pool())
    .await
    .unwrap();
}

#[tokio::test]
async fn status_500_after_commit_stays_fixed_and_retry_does_not_call() {
    let (url, hook) = start_seq(StatusCode::INTERNAL_SERVER_ERROR, StatusCode::OK).await;
    let (server, dir) = server_with("fetch-500-commit", HANDLE_SCENE).await;
    let key = "500-then-commit";
    schedule_mode(&server, &url, key, "recordThenThrow").await;
    assert_eq!(server.tick_job().await.unwrap(), JobTick::Failed);
    assert_eq!(hook.hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        harness::as_i64(&note(&server).await.unwrap()["status"]),
        500
    );
    // The 500 is not the last step: it stays, along with the mutation it produced.
    let stored: Vec<(String, String, bool)> =
        sqlx::query_as("SELECT key, kind, retry FROM effects ORDER BY step")
            .fetch_all(server.pool())
            .await
            .unwrap();
    assert_eq!(
        stored,
        vec![
            (format!("{key}:0"), "fetch".to_string(), true),
            (format!("{key}:1"), "mutation".to_string(), false),
        ]
    );

    // Previously, the retry called again, got a 200, and the note from the 500 was left behind.
    // Now it repeats the 500 and the note still comes from that same response.
    due_key(&server, key).await;
    assert_eq!(server.tick_job().await.unwrap(), JobTick::Failed);
    assert_eq!(hook.hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        harness::as_i64(&note(&server).await.unwrap()["status"]),
        500
    );
    assert_eq!(effect_count(&server).await, 2);
    server.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn handled_429_is_not_repeated_if_process_dies_before_done() {
    let (url, hook) = start_seq(StatusCode::TOO_MANY_REQUESTS, StatusCode::OK).await;
    let (server, dir) = server_with("fetch-429-crash", HANDLE_SCENE).await;
    let key = "429-handled";
    schedule_mode(&server, &url, key, "handle").await;
    assert_eq!(server.tick_job().await.unwrap(), JobTick::Ran);
    assert_eq!(hook.hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        harness::as_i64(&note(&server).await.unwrap()["status"]),
        429
    );

    back_to_pending(&server, key).await;
    assert_eq!(server.tick_job().await.unwrap(), JobTick::Ran);
    assert_eq!(hook.hits.load(Ordering::SeqCst), 1);
    assert_eq!(effect_count(&server).await, 2);
    server.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn status_404_over_limit_returns_its_state_and_is_not_fetched_again() {
    let (base, hits) = start_raw().await;
    let (server, dir) = server_with("fetch-404-big", HANDLE_SCENE).await;
    let key = "404-large";
    schedule_mode(&server, &format!("{base}/404"), key, "handle").await;
    assert_eq!(server.tick_job().await.unwrap(), JobTick::Ran);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let doc = note(&server).await.unwrap();
    assert_eq!(harness::as_i64(&doc["status"]), 404);
    assert_eq!(doc["tooLarge"], true);
    let marker = too_large_marker(&server, key).await;
    assert_eq!(harness::as_i64(&marker["status"]), 404);
    assert_eq!(marker["headers"]["x-marker"], "yes");

    back_to_pending(&server, key).await;
    assert_eq!(server.tick_job().await.unwrap(), JobTick::Ran);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    server.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn status_503_over_limit_stays_retryable() {
    let (base, hits) = start_raw().await;
    let (server, dir) = server_with("fetch-503-big", HANDLE_SCENE).await;
    let key = "503-large";
    schedule_mode(&server, &format!("{base}/503"), key, "throwOn5xx").await;
    assert_eq!(server.tick_job().await.unwrap(), JobTick::Failed);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(effect_count(&server).await, 0);
    due_key(&server, key).await;
    assert_eq!(server.tick_job().await.unwrap(), JobTick::Failed);
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    let err = job_error(&server, key).await;
    assert!(err.contains("503"), "{err}");
    server.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

const TWO_FETCH_SCENE: &str = r#"
query("noop", {
  access: { public: "test: durable action steps" },
  args: {},
  handler: async () => [],
});

mutation("schedulePull", {
  access: { public: "test: durable action steps" },
  args: { a: v.string(), b: v.string(), idempotencyKey: v.string() },
  handler: async (ctx, args) => {
    await ctx.scheduler.runAt(
      ctx.now(),
      "pull",
      { a: args.a, b: args.b },
      { idempotencyKey: args.idempotencyKey },
    );
  },
});

internalAction("pull", {
  args: { a: v.string(), b: v.string() },
  handler: async (ctx, args) => {
    const ra = await ctx.fetch(args.a, { method: "GET" });
    const rb = await ctx.fetch(args.b, { method: "GET" });
    if (ra.status >= 500 || rb.status >= 500) throw new Error("status " + ra.status + "/" + rb.status);
    await ctx.runMutation("note", { status: ra.status * 1000 + rb.status, tooLarge: false });
  },
});

mutation("note", {
  access: { public: "test: durable action steps" },
  args: { status: v.number(), tooLarge: v.boolean() },
  handler: async (ctx, args) => {
    await ctx.db.insert("notes", { id: "note", tenantId: "A", status: args.status, tooLarge: args.tooLarge });
  },
});
"#;

#[tokio::test]
async fn two_trailing_5xx_are_forgotten_together() {
    let (url_a, hook_a) = start_seq(StatusCode::SERVICE_UNAVAILABLE, StatusCode::OK).await;
    let (url_b, hook_b) = start_seq(StatusCode::SERVICE_UNAVAILABLE, StatusCode::OK).await;
    let (server, dir) = server_with("fetch-two-5xx", TWO_FETCH_SCENE).await;
    let client = WsClient::connect(&server.url).await.unwrap();
    let key = "two-503";
    let scheduled = client
        .mutate(
            "m1",
            "schedulePull",
            json!({ "a": url_a, "b": url_b, "idempotencyKey": key }),
        )
        .await
        .unwrap();
    assert_eq!(scheduled["type"], "mutation_ok", "{scheduled}");
    due_key(&server, key).await;
    assert_eq!(server.tick_job().await.unwrap(), JobTick::Failed);
    assert_eq!(effect_count(&server).await, 0);

    // Previously step 0 stayed pinned at 503 and only the second one was requested again.
    due_key(&server, key).await;
    assert_eq!(server.tick_job().await.unwrap(), JobTick::Ran);
    assert_eq!(hook_a.hits.load(Ordering::SeqCst), 2);
    assert_eq!(hook_b.hits.load(Ordering::SeqCst), 2);
    assert_eq!(
        harness::as_i64(&note(&server).await.unwrap()["status"]),
        200_200
    );
    server.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[derive(Clone)]
struct GateHook {
    arrived: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

async fn gated(State(hook): State<GateHook>) -> (StatusCode, &'static str) {
    hook.arrived.notify_one();
    hook.release.notified().await;
    (StatusCode::SERVICE_UNAVAILABLE, "no")
}

#[tokio::test]
async fn run_that_lost_the_job_neither_commits_nor_touches_its_state() {
    let hook = GateHook {
        arrived: Arc::new(tokio::sync::Notify::new()),
        release: Arc::new(tokio::sync::Notify::new()),
    };
    let app = Router::new()
        .route("/hook", get(gated))
        .with_state(hook.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/hook", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let (server, dir) = server_with("fetch-owner", HANDLE_SCENE).await;
    let key = "owner";
    schedule_mode(&server, &url, key, "handle").await;

    let takeover = async {
        hook.arrived.notified().await;
        // As if `recover_stale` had released it and another run had picked it up.
        sqlx::query("UPDATE jobs SET locked_by = 'other-run' WHERE idempotency_key = $1")
            .bind(key)
            .execute(server.pool())
            .await
            .unwrap();
        hook.release.notify_one();
    };
    let (tick, ()) = tokio::join!(server.tick_job(), takeover);
    assert_eq!(tick.unwrap(), JobTick::Failed);
    assert!(note(&server).await.is_none());
    let (status, locked_by, attempts): (String, Option<String>, i32) =
        sqlx::query_as("SELECT status, locked_by, attempts FROM jobs WHERE idempotency_key = $1")
            .bind(key)
            .fetch_one(server.pool())
            .await
            .unwrap();
    assert_eq!(status, "running");
    assert_eq!(locked_by.as_deref(), Some("other-run"));
    assert_eq!(attempts, 0);
    // The 503 is not cleared by a run that no longer owns the job, and the mutation did not go in.
    let stored: Vec<(String, String)> =
        sqlx::query_as("SELECT key, kind FROM effects ORDER BY step")
            .fetch_all(server.pool())
            .await
            .unwrap();
    assert_eq!(stored, vec![(format!("{key}:0"), "fetch".to_string())]);
    server.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}
