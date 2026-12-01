#![allow(non_snake_case)]
use std::time::Duration;

use vitral::harness::{self, TestServer, WsClient};
use serde_json::{json, Value};

fn titles(result: &Value) -> Vec<String> {
    result
        .as_array()
        .unwrap_or(&Vec::new())
        .iter()
        .filter_map(|doc| doc.get("title").and_then(Value::as_str).map(str::to_string))
        .collect()
}

#[tokio::test]
async fn list_of_tasks_of_A_moves_when_A_creates() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let first = client
        .subscribe("c1", "listTasks", json!({"tenantId": "A"}))
        .await
        .unwrap();
    assert_eq!(first["type"], "result");
    assert!(titles(&first["result"]).is_empty());
    let before = harness::as_i64(&first["commit"]);
    let created = client
        .mutate(
            "m1",
            "addTask",
            json!({"tenantId": "A", "title": "Pay the supplier"}),
        )
        .await
        .unwrap();
    assert_eq!(created["type"], "mutation_ok", "{created}");
    let next = client
        .wait_match(
            |msg| {
                msg["type"] == "result"
                    && msg["id"] == "c1"
                    && harness::as_i64(&msg["commit"]) > before
            },
            Duration::from_secs(10),
        )
        .await
        .unwrap();
    assert!(titles(&next["result"]).contains(&"Pay the supplier".to_string()));
    assert!(harness::as_i64(&next["commit"]) > before);
    server.shutdown().await;
}

#[tokio::test]
async fn task_of_B_does_not_wake_list_of_A() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let list_a = client
        .subscribe("a", "listTasks", json!({"tenantId": "A"}))
        .await
        .unwrap();
    let list_b = client
        .subscribe("b", "listTasks", json!({"tenantId": "B"}))
        .await
        .unwrap();
    assert_eq!(list_a["type"], "result");
    assert_eq!(list_b["type"], "result");
    let before_b = harness::as_i64(&list_b["commit"]);
    let created = client
        .mutate("m1", "addTask", json!({"tenantId": "B", "title": "Only B"}))
        .await
        .unwrap();
    assert_eq!(created["type"], "mutation_ok", "{created}");
    let woken = client
        .wait_match(
            |msg| {
                msg["type"] == "result"
                    && msg["id"] == "b"
                    && harness::as_i64(&msg["commit"]) > before_b
            },
            Duration::from_secs(10),
        )
        .await
        .unwrap();
    assert!(titles(&woken["result"]).contains(&"Only B".to_string()));
    harness::settle_fanout(&server.engine, &client).await;
    assert_eq!(client.results("a").len(), 1);
    server.shutdown().await;
}

#[tokio::test]
async fn new_task_does_not_wake_detail_of_other_task() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    harness::seed(
        server.pool(),
        "tasks",
        "task-1",
        "A",
        json!({"title": "Old", "createdAt": 1}),
    )
    .await
    .unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let detail = client
        .subscribe(
            "detail",
            "getTask",
            json!({"tenantId": "A", "id": "task-1"}),
        )
        .await
        .unwrap();
    assert_eq!(detail["result"]["title"], "Old");
    let list = client
        .subscribe("list", "listTasks", json!({"tenantId": "A"}))
        .await
        .unwrap();
    let before = harness::as_i64(&list["commit"]);
    let created = client
        .mutate("m1", "addTask", json!({"tenantId": "A", "title": "New"}))
        .await
        .unwrap();
    assert_eq!(created["type"], "mutation_ok", "{created}");
    let _ = client
        .wait_match(
            |msg| {
                msg["type"] == "result"
                    && msg["id"] == "list"
                    && harness::as_i64(&msg["commit"]) > before
            },
            Duration::from_secs(10),
        )
        .await
        .unwrap();
    harness::settle_fanout(&server.engine, &client).await;
    assert_eq!(client.results("detail").len(), 1);
    server.shutdown().await;
}

#[tokio::test]
async fn subscribing_returns_current_snapshot_before_any_change() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    harness::seed(
        server.pool(),
        "tasks",
        "task-already",
        "A",
        json!({"title": "Already there", "createdAt": 1}),
    )
    .await
    .unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let photo = client
        .subscribe("c1", "listTasks", json!({"tenantId": "A"}))
        .await
        .unwrap();
    assert_eq!(photo["type"], "result");
    assert!(titles(&photo["result"]).contains(&"Already there".to_string()));
    assert_eq!(server.fanout_count("listTasks"), 0);
    assert_eq!(client.results("c1").len(), 1);
    server.shutdown().await;
}

#[tokio::test]
async fn fifty_subscribers_with_same_query_and_args_run_query_once_per_commit() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let mut clients = Vec::new();
    for index in 0..50 {
        let client = WsClient::connect(&server.url).await.unwrap();
        let photo = client
            .subscribe(
                &format!("c{index}"),
                "listTasks",
                json!({"tenantId": "A"}),
            )
            .await
            .unwrap();
        assert_eq!(photo["type"], "result", "{photo}");
        clients.push(client);
    }
    assert_eq!(server.fanout_count("listTasks"), 0);
    let created = clients[0]
        .mutate("m1", "addTask", json!({"tenantId": "A", "title": "One"}))
        .await
        .unwrap();
    assert_eq!(created["type"], "mutation_ok", "{created}");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while server.fanout_count("listTasks") < 1 {
        if tokio::time::Instant::now() > deadline {
            panic!("fan-out did not run the query");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    harness::wait_fanout(&server.engine).await;
    assert_eq!(server.fanout_count("listTasks"), 1);
    server.shutdown().await;
}

#[tokio::test]
async fn query_without_where_is_rejected() {
    let dir = std::env::temp_dir().join(format!(
        "vitral-where-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("bare.ts"),
        r#"
query("bare", {
  access: { public: "test: query without where is rejected" },
  args: { tenantId: v.string() },
  handler: async (ctx, _args) => {
    return await ctx.db.query("tasks").list();
  },
});
"#,
    )
    .unwrap();
    let server = TestServer::start(&dir, false).await.unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let msg = client
        .subscribe("c1", "bare", json!({"tenantId": "A"}))
        .await
        .unwrap();
    assert_eq!(msg["type"], "error", "{msg}");
    let message = msg["message"].as_str().unwrap_or("");
    assert!(
        message.contains("where") || message.contains("forbidden"),
        "{message}"
    );
    server.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn query_cannot_write() {
    let dir = std::env::temp_dir().join(format!("vitral-ctx-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("probe.ts"),
        r#"
query("probe", {
  access: { public: "test: a query's ctx has no write methods" },
  args: {},
  handler: async (ctx) => {
    return {
      insert: typeof ctx.db.insert,
      patch: typeof ctx.db.patch,
      delete: typeof ctx.db.delete,
      scheduler: typeof ctx.scheduler,
      now: typeof ctx.now,
      newId: typeof ctx.newId,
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
    for key in ["insert", "patch", "delete", "scheduler", "now", "newId"] {
        assert_eq!(msg["result"][key], "undefined", "{key}: {msg}");
    }
    server.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}
