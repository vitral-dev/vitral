//! Function logs: `console.*` captured per call, stored with retention, with variable values
//! masked, sent back to the client (`VITRAL_CLIENT_LOG_LINES`) and exposed through the admin API.
use std::path::PathBuf;
use std::time::Duration;

use vitral::harness::{TestServer, WsClient};
use serde_json::{Value, json};

const ADMIN: &str = "admin-test-token-logs-0123456789";
const SECRET: &str = "supersecret-99";

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/logs")
}

fn init() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        std::env::set_var("VITRAL_ENV_SECRET", SECRET);
        std::env::set_var("VITRAL_CLIENT_LOG_LINES", "1");
        std::env::set_var("VITRAL_ADMIN_TOKEN", ADMIN);
    });
}

fn base(server: &TestServer) -> String {
    server.url.replacen("ws://", "http://", 1).trim_end_matches('/').to_string()
}

async fn api(server: &TestServer, key: &str, path: &str, func: &str) -> (u16, Value) {
    let res = reqwest::Client::new()
        .post(format!("{}{path}", base(server)))
        .bearer_auth(key)
        .header("content-type", "application/json")
        .body(json!({ "path": func, "args": {} }).to_string())
        .send()
        .await
        .unwrap();
    let status = res.status().as_u16();
    (status, res.text().await.unwrap().parse().unwrap())
}

/// The stored rows for `function`. The writer confirms with a flush whatever was already
/// queued; if the line arrives a moment later, it waits again.
async fn stored(
    server: &TestServer,
    function: &str,
    at_least: usize,
) -> Vec<(String, String, String, bool, String)> {
    assert!(
        server.engine.flush_logs(Duration::from_secs(30)).await,
        "logs for {function} did not settle"
    );
    let mut rows: Vec<(String, String, String, bool, String)> = sqlx::query_as(
        "SELECT level, message, kind, ok, exec_id FROM function_logs WHERE function = $1 ORDER BY id",
    )
    .bind(function)
    .fetch_all(server.pool())
    .await
    .unwrap();
    if rows.len() >= at_least {
        return rows;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        assert!(
            server.engine.flush_logs(Duration::from_secs(30)).await,
            "logs for {function} did not settle"
        );
        rows = sqlx::query_as(
            "SELECT level, message, kind, ok, exec_id FROM function_logs WHERE function = $1 ORDER BY id",
        )
        .bind(function)
        .fetch_all(server.pool())
        .await
        .unwrap();
        if rows.len() >= at_least {
            return rows;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{at_least} lines from {function} did not arrive"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn console_reaches_client_table_and_api() {
    init();
    let server = TestServer::start(&dir(), false).await.unwrap();
    let key = vitral::apikeys::create(server.pool(), "logs").await.unwrap().plaintext;

    // Client-facing log line format.
    let (status, body) = api(&server, &key, "/api/query", "hello").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["logLines"], json!(["[LOG] hello {\"a\":1}", "[WARN] careful"]));

    // An error leaves its line; the variable's value reaches neither the client nor the table.
    let (status, body) = api(&server, &key, "/api/query", "boom").await;
    assert_eq!(status, 400, "{body}");
    let lines = body["logLines"].as_array().unwrap();
    assert_eq!(lines[0], "[INFO] before");
    assert!(lines[1].as_str().unwrap().starts_with("[ERROR] Uncaught Error: exploded [redacted]"), "{body}");
    // The error message is the function's own: the scene decides it.
    assert!(!body["logLines"].to_string().contains(SECRET), "{body}");

    // A secret that straddles the line cut does not leave even its prefix: it is masked, then cut.
    let (_, body) = api(&server, &key, "/api/query", "straddle").await;
    let line = body["logLines"][0].as_str().unwrap();
    assert!(!line.contains(&SECRET[..6]) && line.ends_with('…'), "{}", &line[line.len().saturating_sub(40)..]);
    let straddle = stored(&server, "straddle", 1).await;
    assert!(!straddle[0].1.contains(&SECRET[..6]) && straddle[0].1.ends_with('…'));

    // No console output, no rows (and no write cost).
    let (_, body) = api(&server, &key, "/api/query", "quiet").await;
    assert_eq!(body["logLines"], json!([]));

    // Per-call cap: 256 lines plus one saying how many were omitted.
    let (_, body) = api(&server, &key, "/api/query", "spam").await;
    let lines = body["logLines"].as_array().unwrap();
    assert_eq!(lines.len(), vitral::logs::MAX_LINES + 1);
    assert!(lines.last().unwrap().as_str().unwrap().contains("44 log lines omitted"), "{:?}", lines.last());

    let hello = stored(&server, "hello", 2).await;
    assert_eq!((hello[0].0.as_str(), hello[0].1.as_str(), hello[0].2.as_str(), hello[0].3), ("log", "hello {\"a\":1}", "query", true));
    assert_eq!(hello[0].4, hello[1].4, "same call, same exec_id");
    let boom = stored(&server, "boom", 2).await;
    assert!(!boom[1].3 && boom[1].0 == "error" && boom[1].1.contains("[redacted]"), "{boom:?}");

    // Mutation over WebSocket: `logLines` in `mutation_ok`. The scheduled action and its nested
    // `runMutation` end up in a single execution.
    let ws = WsClient::connect(&server.url).await.unwrap();
    let m = ws.mutate("m", "write", json!({})).await.unwrap();
    assert_eq!(m["logLines"], json!(["[ERROR] from mutation [redacted]"]), "{m}");
    for _ in 0..10 {
        server.tick_job().await.unwrap();
    }
    let act = stored(&server, "act", 2).await;
    assert_eq!(act[0].1, "in action");
    assert_eq!((act[1].0.as_str(), act[1].1.as_str()), ("debug", "in a nested mutation"));
    assert_eq!((act[0].2.as_str(), act[0].4.as_str()), ("action", act[1].4.as_str()));
    assert!(stored(&server, "nested", 0).await.is_empty(), "the nested one is not a separate execution");

    let http: Value = reqwest::get(format!("{}/http/hello", base(&server))).await.unwrap().text().await.unwrap().parse().unwrap();
    assert_eq!(http["ok"], true);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let h: Vec<(String,)> = loop {
        assert!(
            server.engine.flush_logs(Duration::from_secs(30)).await,
            "the http logs did not settle"
        );
        let rows: Vec<(String,)> =
            sqlx::query_as("SELECT message FROM function_logs WHERE kind = 'httpAction'")
                .fetch_all(server.pool())
                .await
                .unwrap();
        if !rows.is_empty() {
            break rows;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the http log did not arrive"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(h, vec![("from http".to_string(),)]);

    // Nothing in the table contains the variable's value.
    let leaked: i64 = sqlx::query_scalar("SELECT count(*) FROM function_logs WHERE message LIKE '%' || $1 || '%'")
        .bind(SECRET)
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(leaked, 0);

    // Admin API: filters and follow.
    let http = reqwest::Client::new();
    let url = format!("{}/admin/logs", base(&server));
    assert_eq!(http.get(&url).send().await.unwrap().status(), 401);
    let warn: Value = http
        .get(format!("{url}?function=hello&level=warn"))
        .bearer_auth(ADMIN)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap()
        .parse()
        .unwrap();
    let warn = warn["logs"].as_array().unwrap();
    assert_eq!(warn.len(), 1, "{warn:?}");
    assert_eq!(warn[0]["message"], "careful");
    // Follow mode only shows settled rows (`logs::SETTLE`). We have to wait until no fresh
    // `hello` row is left: if we follow while one is still settling, the first line of the
    // stream may be that one instead of the new call.
    let settle = vitral::logs::SETTLE;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let ready: bool = sqlx::query_scalar(&format!(
            "SELECT EXISTS (SELECT 1 FROM function_logs WHERE function = 'hello') \
             AND NOT EXISTS (SELECT 1 FROM function_logs WHERE function = 'hello' \
             AND inserted_at >= now() - interval '{settle}')"
        ))
        .fetch_one(server.pool())
        .await
        .unwrap();
        if ready {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the hello rows never settled"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let mut follow = http
        .get(format!("{url}?function=hello&follow=1&limit=1"))
        .bearer_auth(ADMIN)
        .send()
        .await
        .unwrap();
    assert_eq!(follow.headers()["content-type"], "application/x-ndjson");
    let first = String::from_utf8(follow.chunk().await.unwrap().unwrap().to_vec()).unwrap();
    assert_eq!(first.lines().count(), 1, "{first}");
    api(&server, &key, "/api/query", "hello").await;
    let mut got = String::new();
    while got.lines().count() < 2 {
        let chunk = tokio::time::timeout(Duration::from_secs(10), follow.chunk()).await.unwrap().unwrap().unwrap();
        got.push_str(std::str::from_utf8(&chunk).unwrap());
    }
    let lines: Vec<Value> = got.lines().map(|l| l.parse().unwrap()).collect();
    assert_eq!(lines[0]["message"], "hello {\"a\":1}");
    assert_eq!(lines[1]["message"], "careful");
    drop(follow);

    // Retention: expired rows are pruned.
    sqlx::query("UPDATE function_logs SET ts = now() - interval '200 hours' WHERE function = 'spam'")
        .execute(server.pool())
        .await
        .unwrap();
    let removed = vitral::logs::prune(server.pool()).await.unwrap();
    assert_eq!(removed, (vitral::logs::MAX_LINES + 1) as u64);

    // Row cap: counts rows, not ids (a gap in the sequence does not delete live rows).
    sqlx::query("SELECT setval(pg_get_serial_sequence('function_logs', 'id'), (SELECT max(id) FROM function_logs) + 1000)")
        .execute(server.pool())
        .await
        .unwrap();
    api(&server, &key, "/api/query", "hello").await;
    stored(&server, "hello", 6).await;
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM function_logs").fetch_one(server.pool()).await.unwrap();
    unsafe { std::env::set_var("VITRAL_LOG_MAX_ROWS", (before - 1).to_string()) };
    vitral::logs::prune(server.pool()).await.unwrap();
    unsafe { std::env::remove_var("VITRAL_LOG_MAX_ROWS") };
    let after: i64 = sqlx::query_scalar("SELECT count(*) FROM function_logs").fetch_one(server.pool()).await.unwrap();
    assert_eq!(after, before - 1, "only the oldest one");
    server.shutdown().await;
}

#[tokio::test]
async fn scene_that_throws_retry_text_runs_once() {
    init();
    let server = TestServer::start(&dir(), false).await.unwrap();
    let key = vitral::apikeys::create(server.pool(), "retry").await.unwrap().plaintext;
    let texts = ["retry read", "visible commit without a number"];
    for text in texts {
        let res = reqwest::Client::new()
            .post(format!("{}/api/query", base(&server)))
            .bearer_auth(&key)
            .header("content-type", "application/json")
            .body(json!({ "path": "faultThen", "args": { "message": text } }).to_string())
            .send()
            .await
            .unwrap();
        let status = res.status().as_u16();
        let body: Value = res.text().await.unwrap().parse().unwrap();
        // The scene saw an engine fault: its error is internal and is not exposed.
        assert_eq!((status, body["errorMessage"].as_str()), (500, Some("internal error")), "{body}");
    }
    // Previously the text alone was enough: "retry read" ran 5 times and "visible commit without a number" 51.
    let rows = stored(&server, "faultThen", texts.len()).await;
    let runs: Vec<&str> = rows
        .iter()
        .filter_map(|row| row.1.strip_prefix("run "))
        .collect();
    assert_eq!(runs, texts, "{rows:?}");
    server.shutdown().await;
}
