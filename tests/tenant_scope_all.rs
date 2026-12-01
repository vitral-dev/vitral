//! A read without a tenantId takes the exclusive scope. Alone in its binary: while it waits for the
//! exclusive lock, every other commit in the database waits behind it.
use std::path::PathBuf;
use std::time::Duration;

use vitral::anno::Scope;
use vitral::harness::{self, TestServer, WsClient};
use serde_json::{json, Value};
use sqlx::PgPool;

fn scope_dir() -> PathBuf {
    harness::fixtures_dir().join("scope")
}

async fn call(url: &str, id: &str, func: &str, args: Value) -> Value {
    let client = WsClient::connect(url).await.unwrap();
    client.mutate(id, func, args).await.unwrap()
}

/// Waits until some session is blocked on the lock (class, key).
async fn wait_blocked(pool: &PgPool, class: i32, key: i32) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND NOT granted \
             AND classid = $1::bigint::oid AND objid = $2::bigint::oid AND objsubid = 2",
        )
        .bind(class as i64)
        .bind(key as u32 as i64)
        .fetch_one(pool)
        .await
        .unwrap();
        if waiting > 0 {
            return;
        }
        assert!(tokio::time::Instant::now() < deadline, "nobody ended up waiting ({class}, {key})");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

const SCOPE_CLASS: i32 = 58_234;

#[tokio::test]
async fn read_without_tenant_waits_for_everyone() {
    let server = TestServer::start(&scope_dir(), false).await.unwrap();
    let mut held = server.pool().begin().await.unwrap();
    vitral::mutate::lock_scope(&mut held, &Scope::Tenants(vec!["lk3-any".into()])).await.unwrap();
    let url = server.url.clone();
    let all = tokio::spawn(async move { call(&url, "s", "snapshotAll", json!({"title": "x", "to": "lk3-to"})).await });
    wait_blocked(server.pool(), SCOPE_CLASS, 0).await;
    assert!(!all.is_finished());
    held.rollback().await.unwrap();
    let msg = tokio::time::timeout(Duration::from_secs(30), all)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(msg["type"], "mutation_ok", "{msg}");
    server.shutdown().await;
}

