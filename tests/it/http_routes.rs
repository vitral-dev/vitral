//! `httpAction`: scene routes under `/http/*`.

use std::path::PathBuf;
use std::time::Duration;

use vitral::harness::{TestServer, WsClient};
use serde_json::{Value, json};

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/http")
}

fn base(ws: &str) -> String {
    ws.replacen("ws://", "http://", 1).trim_end_matches('/').to_string()
}

#[tokio::test]
async fn webhook_routes_404_405_and_500_without_leaking() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let http = reqwest::Client::builder().timeout(Duration::from_secs(30)).build().unwrap();
    let b = base(&server.url);

    let ok = http
        .post(format!("{b}/http/hooks/pay"))
        .header("x-signature", "s3cret")
        .body(json!({"id": "evt_1", "amount": 42}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status().as_u16(), 200);
    assert_eq!(ok.headers()["x-hook"], "1");
    assert_eq!(ok.headers()["content-type"], "application/json");
    let body: Value = serde_json::from_str(&ok.text().await.unwrap()).unwrap();
    assert_eq!(body["ok"], true);

    let c = WsClient::connect(&server.url).await.unwrap();
    let r = c.subscribe("e", "events", json!({})).await.unwrap();
    assert_eq!(r["result"][0]["event"], "evt_1", "{r}");
    assert_eq!(r["result"][0]["amount"], 42);

    let bad = http.post(format!("{b}/http/hooks/pay")).header("x-signature", "no").body("{}").send().await.unwrap();
    assert_eq!(bad.status().as_u16(), 401);

    let wrong = http.get(format!("{b}/http/hooks/pay")).send().await.unwrap();
    assert_eq!(wrong.status().as_u16(), 405);
    let missing = http.post(format!("{b}/http/nothing")).send().await.unwrap();
    assert_eq!(missing.status().as_u16(), 404);

    let boom = http.post(format!("{b}/http/boom")).send().await.unwrap();
    assert_eq!(boom.status().as_u16(), 500);
    assert!(!boom.text().await.unwrap().contains("secret"));

    let pre: Value = serde_json::from_str(&http.get(format!("{b}/http/files/a/b?q=x")).send().await.unwrap().text().await.unwrap()).unwrap();
    assert_eq!(pre["path"], "/files/a/b");
    assert_eq!(pre["q"], "x");
    assert_eq!(pre["who"], Value::Null);

    // The handler is internal: the client cannot call it as a function.
    let direct = c.mutate("d", "http:POST /boom", json!({})).await.unwrap();
    assert_eq!(direct["type"], "error");
    server.shutdown().await;
}

#[tokio::test]
async fn fake_credential_and_odd_routes() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let http = reqwest::Client::builder().timeout(Duration::from_secs(30)).build().unwrap();
    let b = base(&server.url);
    let fake = format!("{}nope", vitral::apikeys::KEY_PREFIX);
    let r = http.get(format!("{b}/http/files/x")).header("authorization", format!("Bearer {fake}")).send().await.unwrap();
    assert_eq!(r.status().as_u16(), 401);
    let r = http.get(format!("{b}/httpfiles/x")).send().await.unwrap();
    assert_eq!(r.status().as_u16(), 404);
    let r = http.get(format!("{b}/http/files/x?q=1&q=2")).send().await.unwrap();
    assert_eq!(r.status().as_u16(), 400);
    server.shutdown().await;
}

#[tokio::test]
async fn dot_segments_do_not_match_prefix() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let http = reqwest::Client::builder().timeout(Duration::from_secs(30)).build().unwrap();
    let b = base(&server.url);
    for p in ["/http/files/%2e%2e/x", "/http/files//x"] {
        let r = http.get(format!("{b}{p}")).send().await.unwrap();
        assert_eq!(r.status().as_u16(), 404, "{p}");
    }
    assert_eq!(http.get(format!("{b}/http/files/a/")).send().await.unwrap().status().as_u16(), 200);
    server.shutdown().await;
}
