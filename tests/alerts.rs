//! End-to-end alerts: a slow mutation (with threshold 0) fires `ack_p99`, the webhook receives it
//! signed, and `/metrics` shows it alongside the tenant's usage.
use std::sync::Arc;
use std::time::Duration;

use vitral::clock::ManualClock;
use vitral::harness::{self, TestServer, WsClient};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Receives an HTTP/1.1 POST and replies 200. Returns (lowercased headers, body).
async fn receive(listener: &tokio::net::TcpListener) -> (String, String) {
    let (mut sock, _) = listener.accept().await.unwrap();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = sock.read(&mut chunk).await.unwrap();
        buf.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&buf).to_string();
        if let Some(end) = text.find("\r\n\r\n") {
            let head = text[..end].to_ascii_lowercase();
            let len: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .map(|v| v.trim().parse().unwrap())
                .unwrap_or(0);
            if buf.len() >= end + 4 + len {
                let body = String::from_utf8_lossy(&buf[end + 4..end + 4 + len]).to_string();
                sock.write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                )
                .await
                .unwrap();
                return (head, body);
            }
        }
        if n == 0 {
            panic!("connection closed before the body");
        }
    }
}

// A single test in this binary: environment variables and metrics are process-wide.
#[tokio::test]
async fn slow_ack_fires_signed_webhook_and_shows_in_metrics() {
    let hook = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = hook.local_addr().unwrap().port();
    let mut rules = serde_json::Map::new();
    for r in vitral::alerts::default_rules() {
        rules.insert(r.id.into(), json!({"enabled": false}));
    }
    rules.insert(
        "ack_p99".into(),
        json!({"threshold": 0, "forSecs": 0, "minSamples": 1}),
    );
    // SAFETY: the only test in this binary; set before the server starts.
    unsafe {
        std::env::set_var("VITRAL_METRICS_TOKEN", "t0k3n-test-long-value");
        std::env::set_var("VITRAL_ALERTS", "1");
        std::env::set_var("VITRAL_ALERTS_INTERVAL_SECS", "1");
        std::env::set_var("VITRAL_ALERT_RULES", Value::Object(rules).to_string());
        std::env::set_var(
            "VITRAL_ALERT_WEBHOOK_URL",
            format!("http://127.0.0.1:{port}/hook"),
        );
        std::env::set_var("VITRAL_ALERT_WEBHOOK_SECRET", "secret");
        std::env::set_var("VITRAL_ALERT_DEPLOYMENT", "test-agency");
    }
    let clock = Arc::new(ManualClock::new());
    let server = TestServer::start_clock(&harness::scenes_dir(), None, clock.clone())
        .await
        .unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    // The loop sleeps after its baseline snapshot: the mutation falls in the first window.
    tokio::time::timeout(Duration::from_secs(20), clock.sleeping())
        .await
        .expect("no baseline snapshot");
    let done = client
        .mutate("m0", "addTask", json!({"tenantId": "A", "title": "alert"}))
        .await
        .unwrap();
    assert_eq!(done["type"], "mutation_ok", "{done}");

    // The round ends once the webhook is answered.
    let (hooked, ()) = tokio::join!(
        tokio::time::timeout(Duration::from_secs(20), receive(&hook)),
        harness::turn(&clock, Duration::from_secs(1)),
    );
    let (head, body) = hooked.expect("no webhook");
    let sig = head
        .lines()
        .find_map(|l| l.strip_prefix("x-vitral-signature:"))
        .expect("no signature")
        .trim()
        .to_string();
    let want: String = vitral::alerts::hmac_sha256(b"secret", body.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(sig, format!("sha256={want}"));
    let payload: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(payload["type"], "vitral.alerts");
    assert_eq!(payload["deployment"], "test-agency");
    let alert = &payload["alerts"][0];
    assert_eq!(alert["rule"], "ack_p99", "{payload}");
    assert_eq!(alert["status"], "firing");
    assert_eq!(alert["severity"], "critical");
    assert!(alert["value"].as_f64().unwrap() > 0.0);

    let base = server
        .url
        .replacen("ws://", "http://", 1)
        .trim_end_matches('/')
        .to_string();
    let text = reqwest::Client::new()
        .get(format!("{base}/metrics"))
        .bearer_auth("t0k3n-test-long-value")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let metrics: Value = serde_json::from_str(&text).unwrap();
    let alerts = &metrics["alerts"];
    assert_eq!(alerts["enabled"], true, "{alerts}");
    assert_eq!(alerts["notifiers"], json!(["log", "webhook"]));
    assert_eq!(alerts["firing"][0]["rule"], "ack_p99", "{alerts}");
    let a = &metrics["tenants"]["top"]["A"];
    assert!(
        a["by_class"]["mutation"].as_u64().unwrap() >= 1,
        "{}",
        metrics["tenants"]
    );
    assert_eq!(a["errors"], 0);
    assert!(metrics["counters"]["client_calls"].as_u64().unwrap() >= 1);
}
