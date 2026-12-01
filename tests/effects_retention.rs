//! G7: what `effects` stores for a `fetch` (no body with `sensitive`, no credentials with
//! `VITRAL_EFFECTS_REDACT_SECRETS`) and retention of steps from finished jobs.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::extract::State;
use axum::routing::post;
use serde_json::{Value, json};
use vitral::harness::{TestServer, WsClient};
use vitral::jobs::JobTick;

const TOKEN_BODY: &str = r#"{"access_token":"EAAGsecret123","token_type":"bearer","expires_in":5183944}"#;

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/retention")
}

/// Every test in this binary runs with the flag set (they all share the process).
fn init() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        std::env::set_var("VITRAL_EFFECTS_REDACT_SECRETS", "1");
        std::env::remove_var("VITRAL_EFFECTS_RETENTION_DAYS");
    });
}

/// An "OAuth provider": replies with the token and a cookie.
async fn start_oauth() -> (String, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    async fn token(State(hits): State<Arc<AtomicUsize>>) -> ([(&'static str, &'static str); 2], &'static str) {
        hits.fetch_add(1, Ordering::SeqCst);
        ([("content-type", "application/json"), ("set-cookie", "sid=abc; HttpOnly")], TOKEN_BODY)
    }
    let app = Router::new().route("/oauth/access_token", post(token)).with_state(hits.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://127.0.0.1:{port}/oauth/access_token"), hits)
}

async fn run(server: &TestServer, c: &WsClient, tenant: &str, url: &str, sensitive: bool, fail_first: bool) -> String {
    let r = c
        .mutate("s", "startExchange", json!({ "tenantId": tenant, "url": url, "sensitive": sensitive, "failFirst": fail_first }))
        .await
        .unwrap();
    assert_eq!(r["type"], "mutation_ok", "{r}");
    let first = server.tick_job().await.unwrap();
    if fail_first {
        assert!(matches!(first, JobTick::Failed));
        sqlx::query("UPDATE jobs SET run_at = to_timestamp(0) WHERE status = 'pending'")
            .execute(server.pool())
            .await
            .unwrap();
        assert!(matches!(server.tick_job().await.unwrap(), JobTick::Ran));
    } else {
        assert!(matches!(first, JobTick::Ran));
    }
    r["result"]["id"].as_str().unwrap().to_string()
}

async fn stored_fetch(server: &TestServer, job: &str) -> Value {
    sqlx::query_scalar("SELECT result FROM effects WHERE job_key = $1 AND kind = 'fetch'")
        .bind(job)
        .fetch_one(server.pool())
        .await
        .unwrap()
}

async fn record(c: &WsClient, tenant: &str) -> Value {
    let r = c.subscribe(tenant, "records", json!({ "tenantId": tenant })).await.unwrap();
    r["result"][0].clone()
}

#[tokio::test]
async fn sensitive_does_not_store_body_or_headers() {
    init();
    let (url, hits) = start_oauth().await;
    let server = TestServer::start(&dir(), false).await.unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();

    // No retry: the action gets the whole response; `effects` keeps only the status.
    let job = run(&server, &c, "t1", &url, true, false).await;
    let rec = record(&c, "t1").await;
    assert_eq!(rec["body"], TOKEN_BODY, "{rec}");
    assert_eq!(rec["redacted"], false);
    assert_eq!(stored_fetch(&server, &job).await, json!({ "status": 200, "headers": {}, "body": "", "redacted": true }));

    // Retry after the step: the endpoint is not called again and the action sees the copy without a body.
    let job = run(&server, &c, "t2", &url, true, true).await;
    let rec = record(&c, "t2").await;
    assert_eq!(rec["body"], "", "{rec}");
    assert_eq!(rec["redacted"], true);
    assert_eq!(rec["cookie"], Value::Null);
    assert_eq!(hits.load(Ordering::SeqCst), 2, "one fetch per job: the retry replays the step");
    assert_eq!(stored_fetch(&server, &job).await["body"], "");

    let leaked: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM effects WHERE result::text LIKE '%EAAG%'")
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(leaked, 0);
    server.shutdown().await;
}

#[tokio::test]
async fn flag_redacts_credentials_and_cookies() {
    init();
    let (url, _hits) = start_oauth().await;
    let server = TestServer::start(&dir(), false).await.unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();

    let job = run(&server, &c, "t1", &url, false, false).await;
    assert_eq!(record(&c, "t1").await["body"], TOKEN_BODY, "the run that made the call sees the token");
    let stored = stored_fetch(&server, &job).await;
    assert_eq!(stored["redacted"], true, "{stored}");
    assert!(stored["headers"].get("set-cookie").is_none());
    let body: Value = serde_json::from_str(stored["body"].as_str().unwrap()).unwrap();
    assert_eq!(body, json!({ "access_token": "[redacted]", "token_type": "bearer", "expires_in": 5183944 }));

    // The retry gets the copy, marked as redacted.
    run(&server, &c, "t2", &url, false, true).await;
    let rec = record(&c, "t2").await;
    assert_eq!(rec["redacted"], true, "{rec}");
    assert!(rec["body"].as_str().unwrap().contains("[redacted]"));
    assert!(!rec["body"].as_str().unwrap().contains("EAAG"));
    server.shutdown().await;
}

#[tokio::test]
async fn retention_deletes_steps_of_jobs_that_no_longer_run() {
    init();
    assert_eq!(vitral::limits::effects_retention_days(), None, "off by default");
    let (url, _hits) = start_oauth().await;
    let server = TestServer::start(&dir(), false).await.unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();
    let done = run(&server, &c, "t1", &url, false, false).await;
    let pool = server.pool();

    // A live job with an old step, rows from before `job_key` existed (one from a live job and one
    // from a job that no longer exists), and a recent step from a job that no longer exists.
    sqlx::query(
        "INSERT INTO jobs (id, name, args, idempotency_key, run_at, status) \
         VALUES (gen_random_uuid(), 'exchange', '{}', 'live', now() + interval '1 hour', 'pending')",
    )
    .execute(pool)
    .await
    .unwrap();
    for (key, job_key) in [("live:0", Some("live")), ("live:1", None), ("old:0", None), ("fresh:0", Some("fresh"))] {
        sqlx::query("INSERT INTO effects (key, kind, result, job_key, step) VALUES ($1, 'fetch', '{\"status\":200}', $2, 0)")
            .bind(key)
            .bind(job_key)
            .execute(pool)
            .await
            .unwrap();
    }
    sqlx::query("UPDATE effects SET at = now() - interval '10 days' WHERE key <> 'fresh:0'")
        .execute(pool)
        .await
        .unwrap();

    let removed = vitral::actions::expire_effects(pool, 7).await.unwrap();
    assert_eq!(removed, 3, "the two steps of the finished job (fetch and mutation) and the old row with no job");
    let mut left: Vec<String> = sqlx::query_scalar("SELECT key FROM effects ORDER BY key").fetch_all(pool).await.unwrap();
    left.sort();
    assert_eq!(left, ["fresh:0", "live:0", "live:1"]);
    let of_done: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM effects WHERE job_key = $1")
        .bind(&done)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(of_done, 0);
    // Again: nothing left to delete.
    assert_eq!(vitral::actions::expire_effects(pool, 7).await.unwrap(), 0);
    server.shutdown().await;
}
