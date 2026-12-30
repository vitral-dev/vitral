//! End-to-end per-tenant limits: mutation rate (WS and HTTP with 429 + Retry-After),
//! concurrent subscriptions and connections, document size, scheduled jobs, `/metrics`, and
//! reloading `limits.json`.
use std::time::Duration;

use vitral::harness::{self, TestServer, WsClient};
use serde_json::{Value, json};

mod common;

fn write_limits(dir: &std::path::Path, per_sec: f64, burst: u32) {
    let limits = json!({
        "default": { "mutationsPerSec": 1000, "mutationsBurst": 1000 },
        "tenants": {
            "m": { "mutationsPerSec": per_sec, "mutationsBurst": burst },
            "s": { "subscriptions": 2 },
            "c": { "connections": 1 },
            "d": { "documentBytes": 200 },
            "j": { "jobsPerSec": 0.01, "jobsBurst": 1 }
        }
    });
    std::fs::write(dir.join("limits.json"), limits.to_string()).unwrap();
}

fn http_base(ws: &str) -> String {
    ws.replacen("ws://", "http://", 1)
        .trim_end_matches('/')
        .to_string()
}

// A single test in this binary: the limits configuration is process-wide.
#[tokio::test]
async fn per_tenant_limits() {
    // SAFETY: the only test in this binary; set before the server starts.
    unsafe {
        std::env::set_var("VITRAL_METRICS_TOKEN", "t0k3n-test-long-value");
        std::env::set_var("VITRAL_LIMITS_QUEUE_SECS", "1");
    }
    let dir = std::env::temp_dir().join(format!("vitral-quota-{}", ulid::Ulid::new()));
    std::fs::create_dir_all(&dir).unwrap();
    for entry in std::fs::read_dir(harness::scenes_dir()).unwrap() {
        let path = entry.unwrap().path();
        // Only top-level files, like `load_dir` (`scenes/orgs/` is a separate library).
        if !path.is_file() {
            continue;
        }
        std::fs::copy(&path, dir.join(path.file_name().unwrap())).unwrap();
    }
    // 0.01/s: no token refills during the test, however slow the machine is.
    write_limits(&dir, 0.01, 2);
    let server = TestServer::start(&dir, false).await.unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let key = vitral::apikeys::create(server.pool(), "quota")
        .await
        .unwrap()
        .plaintext;

    // Mutation rate: a burst of 2, then 429 with details; another tenant is unaffected.
    for i in 0..2 {
        let ok = client
            .mutate(
                &format!("m{i}"),
                "addTask",
                json!({"tenantId": "m", "title": "x"}),
            )
            .await
            .unwrap();
        assert_eq!(ok["type"], "mutation_ok", "{ok}");
    }
    let limited = client
        .mutate("m2", "addTask", json!({"tenantId": "m", "title": "x"}))
        .await
        .unwrap();
    assert_eq!(limited["type"], "error", "{limited}");
    assert_eq!(limited["code"], "TooManyRequests", "{limited}");
    assert_eq!(limited["limit"], "mutations");
    assert_eq!(limited["tenantId"], "m");
    let retry = limited["retryAfterMs"].as_u64().unwrap();
    // A whole token is missing at 0.01/s: about 100 s.
    assert!(retry > 90_000 && retry <= 100_000, "{limited}");
    assert!(
        limited["message"]
            .as_str()
            .unwrap()
            .starts_with("tenant limit: mutations per second")
    );
    let other = client
        .mutate("o1", "addTask", json!({"tenantId": "other", "title": "x"}))
        .await
        .unwrap();
    assert_eq!(other["type"], "mutation_ok", "{other}");

    // HTTP: 429 with Retry-After and errorData.
    let http = reqwest::Client::new();
    let base = http_base(&server.url);
    let resp = http
        .post(format!("{base}/api/mutation"))
        .bearer_auth(&key)
        .header("content-type", "application/json")
        .body(json!({"path": "addTask", "args": {"tenantId": "m", "title": "x"}}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 429);
    let after: u64 = resp.headers()["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((91..=100).contains(&after), "Retry-After {after}");
    let body: Value = serde_json::from_str(&resp.text().await.unwrap()).unwrap();
    assert_eq!(body["status"], "error");
    assert_eq!(body["errorData"]["code"], "TooManyRequests", "{body}");
    assert_eq!(body["errorData"]["limit"], "mutations");

    // Concurrent subscriptions: two are allowed, the third is not; releasing one lets it in.
    for id in ["s1", "s2"] {
        let r = client
            .subscribe(id, "listTasks", json!({"tenantId": "s"}))
            .await
            .unwrap();
        assert_eq!(r["type"], "result", "{r}");
    }
    let r = client
        .subscribe("s3", "listTasks", json!({"tenantId": "s"}))
        .await
        .unwrap();
    assert_eq!(r["code"], "TooManyConcurrent", "{r}");
    assert_eq!(r["limit"], "subscriptions");
    // Re-subscribing with the same id does not take another slot.
    let r = client
        .subscribe("s2", "listTasks", json!({"tenantId": "s"}))
        .await
        .unwrap();
    assert_eq!(r["type"], "result", "{r}");
    client
        .send(&json!({"type": "unsubscribe", "id": "s1"}))
        .await
        .unwrap();
    let mut ok = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while tokio::time::Instant::now() < deadline {
        let r = client
            .subscribe("s4", "listTasks", json!({"tenantId": "s"}))
            .await
            .unwrap();
        if r["type"] == "result" {
            ok = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(ok, "releasing a subscription frees a slot again");

    // Connections: one for tenant "c"; the second connection that touches it is rejected until the first one closes.
    let first = WsClient::connect(&server.url).await.unwrap();
    let r = first
        .mutate("c1", "addTask", json!({"tenantId": "c", "title": "x"}))
        .await
        .unwrap();
    assert_eq!(r["type"], "mutation_ok", "{r}");
    let second = WsClient::connect(&server.url).await.unwrap();
    let r = second
        .mutate("c2", "addTask", json!({"tenantId": "c", "title": "x"}))
        .await
        .unwrap();
    assert_eq!(r["code"], "TooManyConcurrent", "{r}");
    assert_eq!(r["limit"], "connections");
    drop(first);
    let mut ok = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut i = 0u32;
    while tokio::time::Instant::now() < deadline {
        let r = second
            .mutate(
                &format!("c3-{i}"),
                "addTask",
                json!({"tenantId": "c", "title": "x"}),
            )
            .await
            .unwrap();
        i += 1;
        if r["type"] == "mutation_ok" {
            ok = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(ok, "closing the first connection frees a slot");

    // Document too large: a caller error, not a 429, and nothing is written.
    let big = "x".repeat(500);
    let r = client
        .mutate("d1", "addTask", json!({"tenantId": "d", "title": big}))
        .await
        .unwrap();
    assert_eq!(r["type"], "error", "{r}");
    assert!(
        r["message"]
            .as_str()
            .unwrap()
            .contains("document too large"),
        "{r}"
    );
    assert!(r.get("code").is_none(), "{r}");
    let big_rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM documents WHERE tenant_id = 'd' AND length(data->>'title') > 200",
    )
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert_eq!(big_rows, 0, "the large document was not written");
    let r = client
        .mutate("d2", "addTask", json!({"tenantId": "d", "title": "small"}))
        .await
        .unwrap();
    assert_eq!(r["type"], "mutation_ok", "{r}");

    // Scheduled jobs: a burst of 1; the second one fails the whole mutation (no reminder written).
    let at = chrono::Utc::now().timestamp_millis() + 3_600_000;
    let args = json!({"tenantId": "j", "title": "r", "runAt": at, "fail": false});
    let r = client
        .mutate("j1", "scheduleReminder", args.clone())
        .await
        .unwrap();
    assert_eq!(r["type"], "mutation_ok", "{r}");
    let r = client
        .mutate("j2", "scheduleReminder", args.clone())
        .await
        .unwrap();
    assert_eq!(r["code"], "TooManyRequests", "{r}");
    assert_eq!(r["limit"], "jobs");
    let reminders: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM documents WHERE table_name = 'reminders' AND tenant_id = 'j'",
    )
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert_eq!(reminders, 1, "the rejected mutation wrote nothing");

    // /metrics: per-tenant rejections and the active configuration.
    let text = http
        .get(format!("{base}/metrics"))
        .bearer_auth("t0k3n-test-long-value")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let metrics: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(metrics["limits"]["enabled"], true, "{}", metrics["limits"]);
    assert_eq!(metrics["limits"]["overrides"], 5);
    let top = &metrics["tenants"]["top"];
    assert!(
        top["m"]["quota"]["limited"]["mutations"].as_u64().unwrap() >= 2,
        "{top}"
    );
    assert_eq!(top["s"]["quota"]["subscriptions"], 2, "{top}");
    assert!(metrics["counters"]["limit_rejected"].as_u64().unwrap() >= 5);

    // limits.json is reloaded: with the old rate (0.01/s, burst 2, already spent) not a single one would pass;
    // with the new one, 5 in a row pass without a restart.
    // The reload looks at the modification time, so the new file needs a different one (on a file
    // system with coarse timestamps the first write may not get it).
    let file = dir.join("limits.json");
    let modified = || std::fs::metadata(&file).unwrap().modified().unwrap();
    let before = modified();
    common::wait_until("limits.json has a new modification time", || async {
        write_limits(&dir, 1000.0, 50);
        modified() != before
    })
    .await;
    let mut ok = false;
    'wait: for i in 0..60 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        for k in 0..5 {
            let r = client
                .mutate(
                    &format!("r{i}-{k}"),
                    "addTask",
                    json!({"tenantId": "m", "title": "x"}),
                )
                .await
                .unwrap();
            if r["type"] != "mutation_ok" {
                continue 'wait;
            }
        }
        ok = true;
        break;
    }
    assert!(ok, "the new rate took effect");
    let _ = std::fs::remove_dir_all(&dir);
}
