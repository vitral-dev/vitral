//! 429 `busy`. Separate binary: it writes `VITRAL_DATA_BROWSER_CONCURRENCY`, which each engine reads
//! when it starts.
use std::time::Duration;

use serde_json::Value;
use vitral::harness::{self, TestServer};

const ADMIN: &str = "admin-test-token-0123456789";

#[tokio::test]
async fn single_held_permit_returns_429() {
    unsafe {
        std::env::set_var("VITRAL_ADMIN_TOKEN", ADMIN);
        std::env::set_var("VITRAL_DATA_BROWSER_CONCURRENCY", "1");
    }
    let server = TestServer::start(&harness::scenes_dir(), false).await.unwrap();
    let base = server
        .url
        .replacen("ws://", "http://", 1)
        .trim_end_matches('/')
        .to_string();
    let permit = vitral::databrowse::test_hold_permit(&server.engine).await;
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap();
    let started = std::time::Instant::now();
    let res = http
        .post(format!("{base}/admin/data/tables/deals/rows"))
        .bearer_auth(ADMIN)
        .body("{}")
        .send()
        .await
        .unwrap();
    assert!(started.elapsed() >= Duration::from_secs(2), "did not wait for the lock");
    assert_eq!(res.status(), 429);
    assert_eq!(res.headers()["cache-control"], "no-store");
    assert_eq!(res.headers()["retry-after"], "1");
    let body: Value = res.text().await.unwrap().parse().unwrap();
    assert_eq!(body["error"]["code"], "busy");
    assert_eq!(body["error"]["retryAfter"], 1);
    drop(permit);
    let again = http
        .post(format!("{base}/admin/data/tables/does-not-exist/rows"))
        .bearer_auth(ADMIN)
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(again.status(), 404, "releasing the permit did not leave the route hanging");
    let again: Value = again.text().await.unwrap().parse().unwrap();
    assert_eq!(again["error"]["code"], "unknown_table");
    server.shutdown().await;
}
