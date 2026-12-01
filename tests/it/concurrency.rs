#![allow(non_snake_case)]
use std::time::Duration;

use serde_json::{Value, json};
use sqlx::PgPool;
use vitral::client::LiveState;
use vitral::harness::{self, TestServer, WsClient};

/// A's mutation is inside `patch`: it requested `FOR UPDATE` and is waiting on `hold_pid`.
/// A session waiting on a row does not show up as an ungranted lock on `documents`
/// (Postgres grants it the tuple lock and leaves it waiting on `transactionid`, with
/// `relation` NULL). Instead, check whether that session is among `pg_blocking_pids`.
async fn wait_row_blocked(pool: &PgPool, hold_pid: i32) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))",
        )
        .bind(hold_pid)
        .fetch_one(pool)
        .await
        .unwrap();
        if waiting > 0 {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "A's mutation never ended up waiting on the row"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn two_concurrent_stock_adjustments_do_not_clobber() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    harness::seed(server.pool(), "products", "p1", "A", json!({"stock": 0}))
        .await
        .unwrap();
    let url = server.url.clone();
    let mut joins = Vec::new();
    for index in 0..20 {
        let url = url.clone();
        joins.push(tokio::spawn(async move {
            let client = WsClient::connect(&url).await.unwrap();
            client
                .mutate(
                    &format!("m{index}"),
                    "adjustStock",
                    json!({"tenantId": "A", "productId": "p1", "delta": 1}),
                )
                .await
                .unwrap()
        }));
    }
    for join in joins {
        let msg = join.await.unwrap();
        assert_eq!(msg["type"], "mutation_ok", "{msg}");
        assert_ne!(msg["message"], "conflict");
    }
    let data: Value = sqlx::query_scalar(
        "SELECT data FROM documents WHERE table_name = 'products' AND id = 'p1'",
    )
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert_eq!(harness::as_i64(&data["stock"]), 20);
    server.shutdown().await;
}

#[tokio::test]
async fn screen_commits_only_move_forward() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let first = client
        .subscribe("c1", "listTasks", json!({"tenantId": "A"}))
        .await
        .unwrap();
    let mut state = LiveState::new();
    let mut last = harness::as_i64(&first["commit"]);
    assert!(state.apply("c1", last, first["result"].clone()));
    let url = server.url.clone();
    let mut joins = Vec::new();
    for index in 0..10 {
        let url = url.clone();
        joins.push(tokio::spawn(async move {
            let writer = WsClient::connect(&url).await.unwrap();
            writer
                .mutate(
                    &format!("m{index}"),
                    "addTask",
                    json!({"tenantId": "A", "title": format!("t{index}")}),
                )
                .await
                .unwrap()
        }));
    }
    for join in joins {
        let msg = join.await.unwrap();
        assert_eq!(msg["type"], "mutation_ok", "{msg}");
    }
    let mut length = first["result"]
        .as_array()
        .map(|items| items.len())
        .unwrap_or(0);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while length < 10 {
        if tokio::time::Instant::now() > deadline {
            panic!(
                "the list never reached 10: {}",
                state.get("c1").unwrap().result
            );
        }
        let msg = client
            .wait_match(
                |msg| msg["type"] == "result" && msg["id"] == "c1",
                Duration::from_secs(10),
            )
            .await
            .unwrap();
        let commit = harness::as_i64(&msg["commit"]);
        assert!(commit > last, "commit {commit} does not advance past {last}");
        assert!(state.apply("c1", commit, msg["result"].clone()));
        last = commit;
        length = msg["result"]
            .as_array()
            .map(|items| items.len())
            .unwrap_or(0);
    }
    assert_eq!(length, 10);
    server.shutdown().await;
}

#[tokio::test]
async fn lost_notification_recovers() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let first = client
        .subscribe("c1", "listTasks", json!({"tenantId": "A"}))
        .await
        .unwrap();
    assert_eq!(first["result"].as_array().unwrap().len(), 0);
    let silent = json!({
        "id": "silent",
        "tenantId": "A",
        "title": "silent",
        "createdAt": 1
    });
    harness::seed(server.pool(), "tasks", "silent", "A", silent.clone())
        .await
        .unwrap();
    sqlx::query("INSERT INTO commits (changed) VALUES ($1)")
        .bind(sqlx::types::Json(json!([{
            "table": "tasks",
            "id": "silent",
            "tenantId": "A",
            "before": null,
            "after": silent
        }])))
        .execute(server.pool())
        .await
        .unwrap();
    let created = client
        .mutate("m1", "addTask", json!({"tenantId": "A", "title": "normal"}))
        .await
        .unwrap();
    assert_eq!(created["type"], "mutation_ok", "{created}");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if tokio::time::Instant::now() > deadline {
            panic!("the two changes never arrived: {:?}", client.results("c1"));
        }
        let msg = client
            .wait_match(
                |msg| msg["type"] == "result" && msg["id"] == "c1",
                Duration::from_secs(10),
            )
            .await
            .unwrap();
        let titles: Vec<&str> = msg["result"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|doc| doc.get("title").and_then(Value::as_str))
            .collect();
        if titles.contains(&"silent") && titles.contains(&"normal") {
            break;
        }
    }
    server.shutdown().await;
}

#[tokio::test]
async fn long_mutation_from_A_does_not_block_one_from_B() {
    let server = TestServer::start(&harness::fixtures_dir(), false)
        .await
        .unwrap();
    harness::seed(server.pool(), "gates", "gate", "A", json!({"n": 0}))
        .await
        .unwrap();
    let mut hold = server.pool().begin().await.unwrap();
    sqlx::query("SELECT id FROM documents WHERE table_name = 'gates' AND id = 'gate' FOR UPDATE")
        .execute(&mut *hold)
        .await
        .unwrap();
    let hold_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *hold)
        .await
        .unwrap();

    let url_slow = server.url.clone();
    let slow = tokio::spawn(async move {
        let client = WsClient::connect(&url_slow).await.unwrap();
        client
            .mutate("slow", "slow", json!({"tenantId": "A"}))
            .await
            .unwrap()
    });
    // A is halfway through (its `patch` is waiting on this session's row). Only then
    // does B run, and the row is released only after B has finished: B did not wait on A's lock.
    wait_row_blocked(server.pool(), hold_pid).await;
    assert!(
        !slow.is_finished(),
        "A's mutation finished before getting stuck on the lock"
    );
    let url_fast = server.url.clone();
    let fast = tokio::spawn(async move {
        let client = WsClient::connect(&url_fast).await.unwrap();
        client
            .mutate("fast", "fast", json!({"tenantId": "B"}))
            .await
            .unwrap()
    });
    // Timeout below A's `statement_timeout` (30 s), which is already ticking
    // while it waits on the row. If B really were queued, this timeout fires
    // with the lock still held.
    let fast_msg = tokio::time::timeout(Duration::from_secs(20), fast)
        .await
        .expect("B's mutation did not finish while A was still on the row lock")
        .unwrap();
    assert_eq!(fast_msg["type"], "mutation_ok", "{fast_msg}");
    assert!(
        !slow.is_finished(),
        "A's mutation finished before the row was released"
    );
    hold.commit().await.unwrap();
    let slow_msg = tokio::time::timeout(Duration::from_secs(30), slow)
        .await
        .expect("A's mutation did not finish after the row was released")
        .unwrap();
    assert_eq!(slow_msg["type"], "mutation_ok", "{slow_msg}");
    server.shutdown().await;
}

#[tokio::test]
async fn insert_matching_a_read_where_retries_the_mutation() {
    let server = TestServer::start(&harness::fixtures_dir(), false)
        .await
        .unwrap();
    harness::seed(server.pool(), "counts", "count:A", "A", json!({"n": 0}))
        .await
        .unwrap();
    let url = server.url.clone();
    let mut joins = Vec::new();
    for index in 0..10 {
        let url = url.clone();
        joins.push(tokio::spawn(async move {
            let client = WsClient::connect(&url).await.unwrap();
            client
                .mutate(
                    &format!("m{index}"),
                    "addCounted",
                    json!({"tenantId": "A", "title": format!("t{index}")}),
                )
                .await
                .unwrap()
        }));
    }
    for join in joins {
        let msg = join.await.unwrap();
        assert_eq!(msg["type"], "mutation_ok", "{msg}");
    }
    let data: Value = sqlx::query_scalar(
        "SELECT data FROM documents WHERE table_name = 'counts' AND id = 'count:A'",
    )
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert_eq!(harness::as_i64(&data["n"]), 10, "{data}");
    server.shutdown().await;
}
