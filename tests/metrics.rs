use std::time::Duration;

use vitral::harness::{self, TestServer, WsClient};
use serde_json::json;

fn http_base(ws: &str) -> String {
    ws.replacen("ws://", "http://", 1).trim_end_matches('/').to_string()
}

// A single test in this binary: metrics are process-wide.
#[tokio::test]
async fn metrics_count_mutation_and_delivery_and_require_token() {
    // SAFETY: the only test in this binary; set before the server starts.
    unsafe { std::env::set_var("VITRAL_METRICS_TOKEN", "t0k3n-test-long-value") };
    let server = TestServer::start(&harness::scenes_dir(), false).await.unwrap();
    let base = http_base(&server.url);
    let http = reqwest::Client::new();

    let none = http.get(format!("{base}/metrics")).send().await.unwrap();
    assert_eq!(none.status(), 401);
    let bad = http
        .get(format!("{base}/metrics"))
        .bearer_auth("t0k3n-test-long-valuX")
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 401);
    let reset = http
        .post(format!("{base}/metrics"))
        .bearer_auth("t0k3n-test-long-value")
        .send()
        .await
        .unwrap();
    assert_eq!(reset.status(), 204);

    let client = WsClient::connect(&server.url).await.unwrap();
    let first = client.subscribe("c1", "listTasks", json!({"tenantId": "A"})).await.unwrap();
    let before = harness::as_i64(&first["commit"]);
    let created = client
        .mutate("m1", "addTask", json!({"tenantId": "A", "title": "measure"}))
        .await
        .unwrap();
    assert_eq!(created["type"], "mutation_ok", "{created}");
    client
        .wait_match(
            |msg| msg["type"] == "result" && msg["id"] == "c1" && harness::as_i64(&msg["commit"]) > before,
            Duration::from_secs(10),
        )
        .await
        .unwrap();

    let text = http
        .get(format!("{base}/metrics"))
        .bearer_auth("t0k3n-test-long-value")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(body["mutation_total"]["client"]["count"], 1, "{body}");
    assert_eq!(body["commit_lock_wait"]["client"]["count"], 1, "{body}");
    assert_eq!(body["commit_lock_hold"]["client"]["count"], 1, "{body}");
    assert!(body["db_acquire"]["client"]["count"].as_u64().unwrap() >= 2, "{body}");
    assert!(body["isolate_wait"]["client"]["count"].as_u64().unwrap() >= 2, "{body}");
    assert!(body["isolate_wait"]["fanout"]["count"].as_u64().unwrap() >= 1, "{body}");
    assert_eq!(body["delivery"]["count"], 1, "{body}");
    assert!(body["counters"]["drains"].as_u64().unwrap() >= 1, "{body}");
    assert_eq!(body["extra"]["jobs_pending"], 0, "{body}");
    // CPU time (thread time, not wall-clock) per area, and per process thread type.
    let cpu = &body["cpu"];
    for area in [
        "iso_client", "iso_fanout", "iso_job", "iso_reset", "iso_new", "fanout_send", "ws_send", "ws_recv",
        "task_ws", "task_mutation", "task_ws_writer", "task_drain", "task_jobs", "task_cron", "task_seq", "task_listener",
        "task_group", "drain_parse", "drain_match", "task_http",
    ] {
        assert!(cpu["areas"][area]["ns"].is_u64(), "missing {area}: {cpu}");
    }
    assert!(cpu["areas"]["iso_client"]["ns"].as_u64().unwrap() > 0, "{cpu}");
    assert!(cpu["areas"]["iso_client"]["count"].as_u64().unwrap() >= 2, "{cpu}");
    assert!(cpu["areas"]["iso_fanout"]["count"].as_u64().unwrap() >= 1, "{cpu}");
    assert!(cpu["areas"]["fanout_send"]["count"].as_u64().unwrap() >= 1, "{cpu}");
    assert!(cpu["areas"]["ws_send"]["count"].as_u64().unwrap() >= 3, "{cpu}");
    assert!(cpu["areas"]["ws_recv"]["count"].as_u64().unwrap() >= 2, "{cpu}");
    for task in ["task_ws", "task_mutation", "task_ws_writer", "task_drain", "task_group", "task_http"] {
        assert!(cpu["areas"][task]["ns"].as_u64().unwrap() > 0, "{task}: {cpu}");
    }
    assert!(cpu["threads"]["rf-isolate"].as_u64().is_some(), "{cpu}");
    assert!(cpu["process_ns"].as_u64().unwrap() > 0, "{cpu}");
    server.shutdown().await;
}
