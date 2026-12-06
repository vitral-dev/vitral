//! Edge cases of the capture of writes made straight to Postgres: the two layers that keep engine
//! writes from being captured twice, tenant isolation under coarse changes, and the shape of a bulk
//! import. Each test starts its own engine in its own schema with an explicit configuration.
use serde_json::{Value, json};
use sqlx::Connection;
use vitral::extwrites::Config;
use vitral::harness::{TestServer, WsClient};

use super::external_writes::{
    WAIT, assert_staging_empty, count, dir, doc_sql, ext_commits, quiesce, raw, run, start,
    sub_list, wait_ids, wait_runs,
};

/// The row an engine commit writes for `id` (tenant A), with the origin the engine gives it.
fn engine_commit_sql(id: &str) -> String {
    format!(
        "INSERT INTO commits (changed, tenants, origin) VALUES \
         ('[{{\"table\":\"orders\",\"id\":\"{id}\",\"tenantId\":\"A\",\"before\":null,\
         \"after\":{{\"id\":\"{id}\",\"tenantId\":\"A\"}}}}]', '{{A}}', 'engine')"
    )
}

/// The ids a commit lists, in order.
fn listed(changed: &Value) -> Vec<String> {
    changed
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn a_session_without_the_marker_that_writes_an_engine_commit_is_not_captured() {
    let server = start("orders").await;
    let pool = server.pool();
    let c = WsClient::connect(&server.url).await.unwrap();
    sub_list(&c, "s", "orders", "A").await;
    let commits_before = count(pool, "SELECT count(*) FROM commits").await;

    // `raw` carries no `vitral-engine` application name, so the triggers stage every statement.
    // The commit row comes first here (`engine_writes_are_not_captured_twice` has it last), and
    // the transaction writes two tenants over several statements: the COMMIT-time step finds the
    // engine row for its transaction and discards everything staged.
    let mut psql = raw(&server).await;
    let mut tx = psql.begin().await.unwrap();
    for sql in [
        engine_commit_sql("g1"),
        doc_sql("orders", "g1", "A"),
        doc_sql("orders", "g2", "A"),
        doc_sql("orders", "g3", "B"),
    ] {
        sqlx::raw_sql(&sql).execute(&mut *tx).await.unwrap();
    }
    tx.commit().await.unwrap();

    assert_eq!(ext_commits(pool).await, 0);
    assert_eq!(
        count(pool, "SELECT count(*) FROM commits").await,
        commits_before + 1,
        "exactly the one commit the session wrote"
    );
    assert_staging_empty(pool).await;
    wait_ids(&c, "s", &["g1", "g2"]).await;
    server.shutdown().await;
}

#[tokio::test]
async fn an_external_transactions_own_earlier_commit_is_not_taken_for_an_engine_write() {
    let server = start("orders").await;
    let pool = server.pool();
    let c = WsClient::connect(&server.url).await.unwrap();
    sub_list(&c, "s", "orders", "A").await;

    // Pins the `origin = 'engine'` filter of the flush: every statement flushes at once and writes
    // its own `ext` row, and the second and third flush find the earlier ones under their
    // transaction's id. Only an engine row may make a flush discard what is staged.
    let mut psql = raw(&server).await;
    let mut tx = psql.begin().await.unwrap();
    sqlx::raw_sql("SET CONSTRAINTS ALL IMMEDIATE")
        .execute(&mut *tx)
        .await
        .unwrap();
    for id in ["x1", "x2", "x3"] {
        sqlx::raw_sql(&doc_sql("orders", id, "A"))
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();

    let rows: Vec<(String, Value)> = sqlx::query_as(
        "SELECT xid::text, changed FROM commits WHERE origin = 'ext' ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert!(rows.iter().all(|(xid, _)| *xid == rows[0].0), "one transaction: {rows:?}");
    let all: Vec<String> = rows.iter().flat_map(|(_, changed)| listed(changed)).collect();
    assert_eq!(all, ["x1", "x2", "x3"], "each statement's change is in its own commit");
    assert_eq!(count(pool, "SELECT count(*) FROM commits WHERE origin = 'engine'").await, 0);
    assert_staging_empty(pool).await;
    wait_ids(&c, "s", &["x1", "x2", "x3"]).await;
    server.shutdown().await;
}

/// Everything a subscriber was sent, as one string, to look for rows of another tenant in it.
fn transcript(c: &WsClient, id: &str) -> String {
    serde_json::to_string(&c.messages(id)).unwrap()
}

/// A change that collapses to a coarse one at COMMIT (a transaction over the row cap) or in the
/// statement (over the statement cap) re-runs no subscriber of another tenant that recorded its
/// tenant, whatever it read through (a list, an index, a point read). A read that recorded no
/// tenant is re-run, which is the documented over-invalidation, but is never sent a row of A.
#[tokio::test]
async fn coarse_changes_of_tenant_a_leave_tenant_b_reads_alone() {
    let mut cfg = Config::parse("orders").unwrap();
    cfg.stmt_row_cap = 3;
    cfg.txn_row_cap = 3;
    let server = TestServer::start_ext(&dir(), cfg).await.unwrap();
    vitral::harness::seed(server.pool(), "orders", "ob1", "B", json!({"status": "open"}))
        .await
        .unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();
    sub_list(&c, "a", "orders", "A").await;
    sub_list(&c, "b-list", "orders", "B").await;
    c.subscribe("b-index", "byIndex", json!({"tenantId": "B", "status": "open"}))
        .await
        .unwrap();
    c.subscribe("b-get", "get", json!({"table": "orders", "id": "ob1", "tenantId": "B"}))
        .await
        .unwrap();
    // No tenant on record: the row it asks for does not exist.
    c.subscribe("any", "getAny", json!({"table": "orders", "id": "nope"}))
        .await
        .unwrap();
    let mut psql = raw(&server).await;

    // One transaction of five single-row statements: over the transaction cap (3), so one coarse
    // change for (orders, A) is written at COMMIT.
    let mut tx = psql.begin().await.unwrap();
    for i in 1..=5 {
        sqlx::raw_sql(&doc_sql("orders", &format!("oa{i}"), "A"))
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
    wait_ids(&c, "a", &["oa1", "oa2", "oa3", "oa4", "oa5"]).await;
    quiesce(&server, &c).await;
    let (changed, tenants, wide): (Value, Vec<String>, bool) = sqlx::query_as(
        "SELECT changed, tenants, wide FROM commits WHERE origin = 'ext' ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert_eq!(listed(&changed), ["*"], "{changed}");
    assert_eq!((tenants, wide), (vec!["A".to_string()], false));
    let any_after_insert = c.results("any").len();
    assert!(any_after_insert >= 2, "re-run (coarse change or its reconcile)");

    // One statement over the statement cap (3): a coarse change again, this time for a delete.
    run(&mut psql, "DELETE FROM documents WHERE table_name = 'orders' AND tenant_id = 'A'").await;
    wait_ids(&c, "a", &[]).await;
    wait_runs(&c, "any", any_after_insert + 1).await;
    quiesce(&server, &c).await;
    let (changed, tenants): (Value, Vec<String>) = sqlx::query_as(
        "SELECT changed, tenants FROM commits WHERE origin = 'ext' ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert_eq!(listed(&changed), ["*"], "the delete was one coarse change: {changed}");
    assert_eq!(tenants, ["A"]);

    for id in ["b-list", "b-index", "b-get"] {
        assert_eq!(c.results(id).len(), 1, "{id} was re-run by tenant A: {:?}", c.messages(id));
    }
    for id in ["b-list", "b-index", "b-get", "any"] {
        assert!(!transcript(&c, id).contains("\"oa"), "{id} was sent a row of tenant A");
    }
    let last = c.results("any").pop().unwrap();
    assert!(last["result"].is_null(), "{last}");
    server.shutdown().await;
}

/// A `COPY` of a few thousand rows in one transaction is one `commits` row and a coarse change:
/// a subscriber is re-run a small, fixed number of times (the change itself and the rebuild of the
/// derived entries), not once per row or per batch.
#[tokio::test]
async fn a_bulk_copy_is_one_commit_and_a_few_reruns() {
    const ROWS: usize = 3000;
    let server = start("orders").await;
    let pool = server.pool();
    let c = WsClient::connect(&server.url).await.unwrap();
    sub_list(&c, "a-list", "orders", "A").await;
    c.subscribe("a-index", "byIndex", json!({"tenantId": "A", "status": "open"}))
        .await
        .unwrap();
    sub_list(&c, "b-list", "orders", "B").await;

    let mut psql = raw(&server).await;
    let mut tx = psql.begin().await.unwrap();
    let mut copy = tx
        .copy_in_raw("COPY documents (table_name, id, tenant_id, data, version) FROM STDIN")
        .await
        .unwrap();
    let mut rows = String::new();
    for i in 0..ROWS {
        rows.push_str(&format!(
            "orders\tb{i:05}\tA\t{{\"id\":\"b{i:05}\",\"tenantId\":\"A\",\"status\":\"open\"}}\t1\n"
        ));
    }
    copy.send(rows.as_bytes()).await.unwrap();
    copy.finish().await.unwrap();
    tx.commit().await.unwrap();

    assert_eq!(ext_commits(pool).await, 1);
    let changed: Value = sqlx::query_scalar("SELECT changed FROM commits WHERE origin = 'ext'")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(listed(&changed), ["*"], "one coarse change, not {ROWS} row changes");
    assert_staging_empty(pool).await;

    for id in ["a-list", "a-index"] {
        c.wait_result(
            id,
            |m| m["result"].as_array().is_some_and(|rows| rows.len() == ROWS),
            WAIT,
        )
        .await
        .unwrap_or_else(|err| panic!("{id} never showed {ROWS} rows: {err}"));
    }
    quiesce(&server, &c).await;
    for id in ["a-list", "a-index"] {
        let reruns = c.results(id).len() - 1;
        assert!((1..=3).contains(&reruns), "{id} was re-run {reruns} times");
    }
    assert_eq!(c.results("b-list").len(), 1, "another tenant is not re-run");
    let entries = count(pool, "SELECT count(*) FROM index_entries WHERE table_name = 'orders'").await;
    assert_eq!(entries, ROWS as i64);
    assert_eq!(
        count(pool, "SELECT count(*) FROM commits WHERE origin = 'ext-reconcile'").await,
        1,
        "the rebuild announces itself once, not once per batch"
    );
    server.shutdown().await;
}
