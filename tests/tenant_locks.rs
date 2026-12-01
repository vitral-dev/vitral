//! Per-tenant locks: two tenants validate and commit in parallel; the same tenant, a read from
//! another tenant, and a read without a tenant stay serialized; `commits` stores tenants and
//! truncated changes without losing updates.
//!
//! Advisory locks are database-wide and the tests in this binary run in parallel (each in its
//! own schema): every test uses its own tenants. The exclusive scope blocks everyone, so its test
//! lives alone in `tenant_scope_all.rs` (cargo runs test binaries one at a time).
//! For the same reason this file is not part of `tests/it`: another module there takes the exclusive
//! scope (a file upload, a read without a tenant), and if that request queues behind `held`, the
//! other tenant's commit that the test is waiting for ends up queued behind it.
use std::path::PathBuf;
use std::time::Duration;

use vitral::anno::{Change, Scope};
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

const TENANT_CLASS: i32 = 58_235;

#[tokio::test]
async fn other_tenant_does_not_wait_and_same_tenant_does() {
    let server = TestServer::start(&scope_dir(), false).await.unwrap();
    let mut held = server.pool().begin().await.unwrap();
    vitral::mutate::lock_scope(&mut held, &Scope::Tenants(vec!["lk1-A".into()])).await.unwrap();

    // B finishes while A's lock is still held. The timeout only cuts the test short
    // if B really got queued (the lock is not released when it expires).
    let other = tokio::time::timeout(
        Duration::from_secs(20),
        call(
            &server.url,
            "b",
            "bump",
            json!({"tenantId": "lk1-B", "title": "x"}),
        ),
    )
    .await;
    assert_eq!(other.expect("B must not wait for A's lock")["type"], "mutation_ok");

    let url = server.url.clone();
    let same = tokio::spawn(async move { call(&url, "a", "bump", json!({"tenantId": "lk1-A", "title": "y"})).await });
    wait_blocked(server.pool(), TENANT_CLASS, vitral::mutate::tenant_key("lk1-A")).await;
    assert!(!same.is_finished());
    held.commit().await.unwrap();
    let msg = tokio::time::timeout(Duration::from_secs(30), same)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(msg["type"], "mutation_ok", "{msg}");
    server.shutdown().await;
}

/// The mutation reads `lk2-from` and writes to `lk2-to`. A commit to `from` that lands after its
/// read and before its validation must be seen: conflict, retry, and the retry counts 1.
#[tokio::test]
async fn read_of_other_tenant_conflicts_with_its_commit() {
    let server = TestServer::start(&scope_dir(), false).await.unwrap();
    let mut held = server.pool().begin().await.unwrap();
    vitral::mutate::lock_scope(&mut held, &Scope::Tenants(vec!["lk2-from".into()])).await.unwrap();

    let url = server.url.clone();
    let snap = tokio::spawn(async move { call(&url, "s", "snapshot", json!({"from": "lk2-from", "to": "lk2-to"})).await });
    wait_blocked(server.pool(), TENANT_CLASS, vitral::mutate::tenant_key("lk2-from")).await;

    // It already read (0 items) and is waiting for the `from` lock: now an item lands in `from`.
    let doc = json!({"id": "i1", "tenantId": "lk2-from", "title": "new"});
    sqlx::query("INSERT INTO documents (table_name, id, tenant_id, data, version) VALUES ('items', 'i1', 'lk2-from', $1, 1)")
        .bind(&doc)
        .execute(&mut *held)
        .await
        .unwrap();
    let change = Change { table: "items".into(), id: "i1".into(), tenant_id: "lk2-from".into(), before: None, after: Some(doc) };
    vitral::mutate::write_commit(&mut held, &[change]).await.unwrap();
    held.commit().await.unwrap();

    let msg = tokio::time::timeout(Duration::from_secs(10), snap).await.unwrap().unwrap();
    assert_eq!(msg["type"], "mutation_ok", "{msg}");
    assert_eq!(msg["result"], 1, "validation did not see the commit of the tenant it read: {msg}");
    server.shutdown().await;
}

/// Crossed reads at the same time (a reads b and writes a; b reads a and writes b): locks are taken
/// in order, so there is no deadlock; they all finish.
#[tokio::test]
async fn crossed_reads_do_not_deadlock() {
    let server = TestServer::start(&scope_dir(), false).await.unwrap();
    let mut joins = Vec::new();
    for i in 0..16 {
        let url = server.url.clone();
        let (from, to) = if i % 2 == 0 { ("lk4-a", "lk4-b") } else { ("lk4-b", "lk4-a") };
        joins.push(tokio::spawn(async move {
            call(&url, &format!("m{i}"), "snapshot", json!({"from": from, "to": to})).await
        }));
    }
    for join in joins {
        let msg = tokio::time::timeout(Duration::from_secs(20), join).await.unwrap().unwrap();
        assert_eq!(msg["type"], "mutation_ok", "{msg}");
    }
    server.shutdown().await;
}

#[tokio::test]
async fn commit_stores_tenants_and_truncated_values_still_notify() {
    let server = TestServer::start(&scope_dir(), false).await.unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let long = "z".repeat(500);
    // The subscription filters on the long field: if a truncated value did not count as a
    // match, this change would not invalidate it and it would never see the item.
    let first = client.subscribe("s", "byTitle", json!({"tenantId": "lk5-A", "title": long})).await.unwrap();
    assert_eq!(first["result"], json!([]));
    let msg = call(&server.url, "m", "bump", json!({"tenantId": "lk5-A", "title": long})).await;
    assert_eq!(msg["type"], "mutation_ok", "{msg}");
    let num = harness::as_i64(&msg["commit"]);
    let (tenants, changed): (Vec<String>, Value) = sqlx::query_as("SELECT tenants, changed FROM commits WHERE num = $1")
        .bind(num)
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(tenants, vec!["lk5-A".to_string()]);
    assert_eq!(changed[0]["after"]["title"], json!({"$omitted": true}));
    assert_eq!(changed[0]["after"]["tenantId"], "lk5-A");
    let got = client
        .wait_match(
            |m| m["id"] == "s" && m["result"].as_array().is_some_and(|r| r.len() == 1 && r[0]["title"] == json!(long)),
            Duration::from_secs(10),
        )
        .await;
    assert!(got.is_ok(), "{got:?}");
    server.shutdown().await;
}

#[tokio::test]
async fn mixed_tenants_converge_and_num_follows_visibility() {
    let server = TestServer::start(&scope_dir(), false).await.unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    client.subscribe("a", "items", json!({"tenantId": "lk6-A"})).await.unwrap();
    client.subscribe("b", "items", json!({"tenantId": "lk6-B"})).await.unwrap();
    let mut joins = Vec::new();
    for i in 0..20 {
        let url = server.url.clone();
        let tenant = if i % 2 == 0 { "lk6-A" } else { "lk6-B" };
        joins.push(tokio::spawn(async move {
            (tenant, call(&url, &format!("m{i}"), "bump", json!({"tenantId": tenant, "title": format!("t{i}")})).await)
        }));
    }
    let mut by_tenant: std::collections::HashMap<&str, Vec<i64>> = Default::default();
    for join in joins {
        let (tenant, msg) = join.await.unwrap();
        assert_eq!(msg["type"], "mutation_ok", "{msg}");
        by_tenant.entry(tenant).or_default().push(harness::as_i64(&msg["commit"]));
    }
    for (sub, tenant, parity) in [("a", "lk6-A", 0), ("b", "lk6-B", 1)] {
        let want: std::collections::BTreeSet<String> = (0..20).filter(|i| i % 2 == parity).map(|i| format!("t{i}")).collect();
        let last_commit = *by_tenant[tenant].iter().max().unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let results = client.results(sub);
            let last = results.last().cloned().unwrap_or(Value::Null);
            let got: std::collections::BTreeSet<String> = last["result"]
                .as_array()
                .map(|r| r.iter().map(|d| d["title"].as_str().unwrap_or("").to_string()).collect())
                .unwrap_or_default();
            if got == want {
                assert!(harness::as_i64(&last["commit"]) >= last_commit, "{sub}: {last}");
                assert!(last["result"].as_array().unwrap().iter().all(|d| d["tenantId"] == tenant));
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "{sub}: {results:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let commits: Vec<i64> = client.results(sub).iter().map(|m| harness::as_i64(&m["commit"])).collect();
        assert!(commits.windows(2).all(|w| w[0] <= w[1]), "{sub}: {commits:?}");
    }
    // `num` has no gaps: the sequence lock assigns and commits in order.
    let nums: Vec<i64> = sqlx::query_scalar("SELECT num FROM commits ORDER BY num").fetch_all(server.pool()).await.unwrap();
    assert_eq!(nums.len(), 20);
    assert!(nums.windows(2).all(|w| w[1] == w[0] + 1), "{nums:?}");
    let mut all: Vec<i64> = by_tenant.values().flatten().copied().collect();
    all.sort_unstable();
    assert_eq!(all, nums, "each mutation returned its commit's num");
    server.shutdown().await;
}
