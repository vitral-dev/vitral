//! `ctx.crypto` (G1): HMAC-SHA256 and constant-time comparison in every kind of function.

use std::path::PathBuf;

use serde_json::json;
use vitral::harness::{TestServer, WsClient};

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/crypto")
}

#[tokio::test]
async fn hmac_and_comparison_in_queries_mutations_and_http() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();

    // RFC 4231, test case 2.
    let r = c.subscribe("h", "hmac", json!({ "key": "Jefe", "text": "what do ya want for nothing?" })).await.unwrap();
    assert_eq!(r["result"], "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843", "{r}");
    // UTF-8, same as the engine's HMAC.
    let r = c.subscribe("u", "hmac", json!({ "key": "key", "text": "año ñ 🙂" })).await.unwrap();
    let mac = vitral::alerts::hmac_sha256(b"key", "año ñ 🙂".as_bytes());
    assert_eq!(r["result"], mac.iter().map(|b| format!("{b:02x}")).collect::<String>());

    for (a, b, want) in [("abc", "abc", true), ("abc", "abd", false), ("abc", "abcd", false), ("", "", true)] {
        let r = c.subscribe(&format!("s{a}{b}"), "same", json!({ "a": a, "b": b })).await.unwrap();
        assert_eq!(r["result"], want, "{a} {b}");
    }
    let r = c.subscribe("bad", "badArgs", json!({})).await.unwrap();
    assert!(r["result"].as_str().unwrap().contains("string"), "{r}");
    let r = c.subscribe("g", "globalCrypto", json!({})).await.unwrap();
    assert_eq!(r["result"], "crypto is forbidden");

    let r = c.mutate("m", "signInMutation", json!({ "key": "Jefe", "text": "what do ya want for nothing?" })).await.unwrap();
    assert_eq!(r["result"]["sig"], "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843", "{r}");

    let base = server.url.replacen("ws://", "http://", 1).trim_end_matches('/').to_string();
    let mac = vitral::alerts::hmac_sha256(b"secret", b"{\"a\":1}");
    let sig: String = mac.iter().map(|b| format!("{b:02x}")).collect();
    let http = reqwest::Client::new();
    let ok = http.post(format!("{base}/http/verify")).header("x-sig", &sig).body("{\"a\":1}").send().await.unwrap();
    assert_eq!(ok.status().as_u16(), 200);
    let bad = http.post(format!("{base}/http/verify")).header("x-sig", &sig).body("{\"a\":2}").send().await.unwrap();
    assert_eq!(bad.status().as_u16(), 401);
    server.shutdown().await;
}
