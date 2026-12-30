//! A tenant-scoped query's commit tag and a table-wide external commit. The sequencer is held by
//! hand (its advisory lock spans the whole database), so this file is its own binary with one
//! test: nothing else may run a sequencer step while it holds the lock.
//!
//! Phase 1 (`wide OR` in the tag query): a visible, still unnumbered table-wide commit makes the
//! query number it before answering. Phase 2 (`wide OR` in the "no lower in-scope commit" guard):
//! a table-wide commit that the snapshot did not see, numbered below a visible in-scope commit,
//! makes the first tag invalid; the query reads again.
use std::time::Duration;

use serde_json::json;
use sqlx::{Connection, PgConnection, PgPool};
use vitral::extwrites::Config;
use vitral::harness::{self, TestServer, WsClient};
use vitral::limits::ADVISORY_LOCK_KEY;
use vitral::metrics::{Counter, counter};

mod common;

async fn raw(server: &TestServer) -> PgConnection {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    let opts = vitral::db::options_for(&url, server.schema())
        .unwrap()
        .application_name("psql");
    PgConnection::connect_with(&opts).await.unwrap()
}

/// A tenant `A` row whose document says tenant `B`: a table-wide external commit.
fn mismatched(id: &str) -> String {
    format!(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) VALUES \
         ('orders', '{id}', 'A', '{{\"id\":\"{id}\",\"tenantId\":\"B\"}}', 1)"
    )
}

/// Holds the sequencer: every step (the one-second tick, a query's own step) waits for it.
async fn hold_sequencer(pool: &PgPool) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(ADVISORY_LOCK_KEY)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx
}

async fn unnumbered(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM commits WHERE num IS NULL")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Sequencer steps of this engine that wait for the held lock.
async fn blocked_steps(server: &TestServer) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid \
         WHERE l.locktype = 'advisory' AND NOT l.granted AND l.objsubid = 1 \
           AND (l.classid::bigint << 32) | l.objid::bigint = $1 \
           AND position($2 IN a.application_name) > 0",
    )
    .bind(ADVISORY_LOCK_KEY)
    .bind(server.schema())
    .fetch_one(server.pool())
    .await
    .unwrap()
}

/// Waits until the query has seen an unnumbered commit and its own step is blocked on the held
/// sequencer, or until it has answered (the caller asserts that it has not). The background loop
/// runs one step at a time, so a second blocked step is the query's.
async fn wait_blocked(
    server: &TestServer,
    saw_before: u64,
    query: &tokio::task::JoinHandle<serde_json::Value>,
) {
    common::wait_until("the query waits for the sequencer", || async {
        query.is_finished()
            || (counter(Counter::QuerySawUnnumbered) > saw_before
                && blocked_steps(server).await >= 2)
    })
    .await;
}

async fn subscribe_a(url: &str, id: &str) -> tokio::task::JoinHandle<serde_json::Value> {
    let url = url.to_string();
    let id = id.to_string();
    tokio::spawn(async move {
        let c = WsClient::connect(&url).await.unwrap();
        let first = c
            .subscribe(&id, "list", json!({"table": "orders", "tenantId": "A"}))
            .await
            .unwrap();
        assert_eq!(first["type"], "result", "{first}");
        first
    })
}

#[tokio::test]
async fn a_tenant_scoped_query_tag_never_skips_a_table_wide_external_commit() {
    // The limit on how often table-wide commits take the scope lock has its own tests.
    let mut cfg = Config::parse("orders").unwrap();
    cfg.wide_lock_min_ms = 0;
    let server = TestServer::start_ext(&harness::fixtures_dir().join("external"), cfg)
        .await
        .unwrap();
    let pool = server.pool().clone();
    harness::seed(&pool, "orders", "o1", "A", json!({"n": 1}))
        .await
        .unwrap();

    // Phase 1. The table-wide commit is visible and unnumbered when the query takes its snapshot.
    let held = hold_sequencer(&pool).await;
    let mut psql = raw(&server).await;
    sqlx::raw_sql(&mismatched("wide1"))
        .execute(&mut psql)
        .await
        .unwrap();
    assert_eq!(unnumbered(&pool).await, 1, "held: nothing numbers it");
    let saw_before = counter(Counter::QuerySawUnnumbered);
    let query = subscribe_a(&server.url, "p1").await;
    wait_blocked(&server, saw_before, &query).await;
    assert!(
        !query.is_finished(),
        "the query must wait for the number of a table-wide commit it can see; without the \
         `wide` predicate in the tag query it would answer at once"
    );
    held.commit().await.unwrap();
    let first = tokio::time::timeout(Duration::from_secs(20), query)
        .await
        .expect("the query finishes once the sequencer is free")
        .unwrap();
    let num: i64 = sqlx::query_scalar("SELECT num FROM commits WHERE origin = 'ext' AND wide")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(
        harness::as_i64(&first["commit"]) >= num,
        "{first} vs {num}"
    );
    assert_eq!(counter(Counter::QuerySawUnnumbered), saw_before + 1);
    assert_eq!(counter(Counter::QueryRereadUnnumbered), 0, "phase 1 settles at once");

    // Phase 2. A table-wide commit W (lower id) is still in flight when the query takes its
    // snapshot; an in-scope commit V (higher id) is visible and unnumbered. The query's own step
    // numbers W below V. The first tag would sit above W's number, and a subscription continuing
    // from it would skip W: the guard (`wide OR tenants && ...`) must refuse it.
    let held = hold_sequencer(&pool).await;
    let mut writer = raw(&server).await;
    let mut in_flight = writer.begin().await.unwrap();
    sqlx::raw_sql("SET CONSTRAINTS ALL IMMEDIATE")
        .execute(&mut *in_flight)
        .await
        .unwrap();
    // The commit row exists now (flush at the end of the statement), and so does the exclusive
    // scope lock; the data and the row become visible at COMMIT.
    sqlx::raw_sql(&mismatched("wide2"))
        .execute(&mut *in_flight)
        .await
        .unwrap();
    // V takes no lock: a row written the way a plain connection without the capture would.
    sqlx::query(
        "INSERT INTO commits (changed, tenants) VALUES \
         ('[{\"table\":\"orders\",\"id\":\"v\",\"tenantId\":\"A\",\"before\":null,\
            \"after\":{\"id\":\"v\",\"tenantId\":\"A\"}}]', '{A}')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let rereads = counter(Counter::QueryRereadUnnumbered);
    let saw_before = counter(Counter::QuerySawUnnumbered);
    let query = subscribe_a(&server.url, "p2").await;
    wait_blocked(&server, saw_before, &query).await;
    assert!(!query.is_finished(), "the query waits for V's number");
    // W commits while the query waits for the sequencer; then the step numbers W and V together,
    // W first (lower id).
    in_flight.commit().await.unwrap();
    held.commit().await.unwrap();
    let first = tokio::time::timeout(Duration::from_secs(20), query)
        .await
        .expect("the query finishes")
        .unwrap();
    assert_eq!(
        counter(Counter::QueryRereadUnnumbered),
        rereads + 1,
        "the first tag was refused and the query read again"
    );
    let (w, v): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT num FROM commits WHERE origin = 'ext' AND wide AND id = \
                  (SELECT max(id) FROM commits WHERE origin = 'ext')), \
                (SELECT num FROM commits WHERE changed -> 0 ->> 'id' = 'v')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(w < v, "the table-wide commit is numbered below V ({w} vs {v})");
    let tag = harness::as_i64(&first["commit"]);
    assert!(tag >= v, "the retried query is tagged at or above both ({tag})");
    let seen: Vec<&str> = first["result"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["id"].as_str())
        .collect();
    assert!(
        seen.contains(&"wide2"),
        "the retry's snapshot includes the table-wide commit's row: {seen:?}"
    );
    server.shutdown().await;
}
