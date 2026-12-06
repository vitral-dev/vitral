//! Rows of `documents` written straight to Postgres (a plain connection, no engine marker) wake
//! live queries when the opt-in capture is on, and only then. Each test starts its own engine in
//! its own schema with an explicit configuration (never the process environment).
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};
use sqlx::{Connection, PgConnection, PgPool};
use vitral::extwrites::Config;
use vitral::harness::{self, TestServer, WsClient};

pub(crate) const WAIT: Duration = Duration::from_secs(20);

pub(crate) fn dir() -> PathBuf {
    harness::fixtures_dir().join("external")
}

pub(crate) async fn start(spec: &str) -> TestServer {
    // These tests count re-runs after several table-wide writes in a row, so the delivery spacing
    // is off here, and so is the limit on how often the scope lock is taken (it would only slow
    // these tests down); `external_writes_delay.rs` and `external_writes_wide_lock.rs` cover them.
    let mut cfg = Config::parse(spec).unwrap();
    cfg.global_min_secs = 0;
    cfg.wide_lock_min_ms = 0;
    TestServer::start_ext(&dir(), cfg).await.unwrap()
}

/// A session as psql would open it: same schema, no engine marker in `application_name`.
pub(crate) async fn raw(server: &TestServer) -> PgConnection {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    let opts = vitral::db::options_for(&url, server.schema())
        .unwrap()
        .application_name("psql");
    PgConnection::connect_with(&opts).await.unwrap()
}

pub(crate) async fn run(conn: &mut PgConnection, sql: &str) {
    sqlx::raw_sql(sql)
        .execute(conn)
        .await
        .unwrap_or_else(|err| panic!("{err} in: {sql}"));
}

pub(crate) fn doc_sql(table: &str, id: &str, tenant: &str) -> String {
    format!(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) VALUES \
         ('{table}', '{id}', '{tenant}', \
          '{{\"id\":\"{id}\",\"tenantId\":\"{tenant}\",\"n\":1,\"status\":\"open\"}}', 1)"
    )
}

pub(crate) async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

pub(crate) async fn ext_commits(pool: &PgPool) -> i64 {
    count(pool, "SELECT count(*) FROM commits WHERE origin = 'ext'").await
}

/// Capture triggers and functions of this engine's schema (the catalogs are database-wide).
async fn triggers(pool: &PgPool) -> i64 {
    count(
        pool,
        "SELECT count(*) FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid \
         WHERE t.tgname LIKE 'vitral\\_ext\\_%' AND c.relnamespace = current_schema()::regnamespace",
    )
    .await
}

pub(crate) async fn functions(pool: &PgPool) -> i64 {
    count(
        pool,
        "SELECT count(*) FROM pg_proc WHERE proname LIKE 'vitral\\_%' \
         AND pronamespace = current_schema()::regnamespace",
    )
    .await
}

/// Nothing staged is left behind, whatever the transaction did.
pub(crate) async fn assert_staging_empty(pool: &PgPool) {
    assert_eq!(
        count(pool, "SELECT count(*) FROM ext_pending").await,
        0,
        "ext_pending"
    );
    assert_eq!(
        count(pool, "SELECT count(*) FROM ext_mark").await,
        0,
        "ext_mark"
    );
}

pub(crate) fn ids(msg: &Value) -> Vec<String> {
    let mut out: Vec<String> = msg["result"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|r| r["id"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

pub(crate) async fn sub_list(c: &WsClient, id: &str, table: &str, tenant: &str) -> Value {
    let first = c
        .subscribe(id, "list", json!({"table": table, "tenantId": tenant}))
        .await
        .unwrap();
    assert_eq!(first["type"], "result", "{first}");
    first
}

pub(crate) async fn wait_ids(c: &WsClient, id: &str, want: &[&str]) {
    let want: Vec<String> = want.iter().map(|s| s.to_string()).collect();
    c.wait_result(id, |m| ids(m) == want, WAIT)
        .await
        .unwrap_or_else(|err| panic!("{id} never showed {want:?}: {err}"));
}

/// Waits until the reconciler has handled every external commit and everything is numbered and
/// delivered, so a count of re-runs taken afterwards does not move because of a late reconcile commit.
pub(crate) async fn quiesce(server: &TestServer, c: &WsClient) {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let caught_up = count(
            server.pool(),
            "SELECT count(*) FROM ext_reconcile_state WHERE cursor = \
             (SELECT coalesce(max(num), 0) FROM commits WHERE origin IN ('ext', 'ext-hint'))",
        )
        .await;
        let unnumbered = count(server.pool(), "SELECT count(*) FROM commits WHERE num IS NULL").await;
        if caught_up == 1 && unnumbered == 0 {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "the reconciler never caught up");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    harness::settle_fanout(&server.engine, c).await;
}

pub(crate) async fn wait_runs(c: &WsClient, id: &str, at_least: usize) {
    let deadline = tokio::time::Instant::now() + WAIT;
    while c.results(id).len() < at_least {
        assert!(
            tokio::time::Instant::now() < deadline,
            "{id} was not re-run: {:?}",
            c.messages(id)
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn insert_update_delete_wake_a_subscriber() {
    let server = start("orders").await;
    let c = WsClient::connect(&server.url).await.unwrap();
    let first = sub_list(&c, "s", "orders", "A").await;
    assert!(ids(&first).is_empty());
    let mut psql = raw(&server).await;

    run(&mut psql, &doc_sql("orders", "o1", "A")).await;
    wait_ids(&c, "s", &["o1"]).await;

    run(
        &mut psql,
        "UPDATE documents SET data = jsonb_set(data, '{n}', '2') WHERE table_name = 'orders' AND id = 'o1'",
    )
    .await;
    c.wait_result("s", |m| m["result"][0]["n"] == 2, WAIT)
        .await
        .unwrap();

    run(
        &mut psql,
        "DELETE FROM documents WHERE table_name = 'orders' AND id = 'o1'",
    )
    .await;
    wait_ids(&c, "s", &[]).await;

    assert_eq!(
        ext_commits(server.pool()).await,
        3,
        "one commit per statement outside a transaction"
    );
    assert_staging_empty(server.pool()).await;
    server.shutdown().await;
}

#[tokio::test]
async fn copy_wakes_a_subscriber() {
    let server = start("orders").await;
    let c = WsClient::connect(&server.url).await.unwrap();
    sub_list(&c, "s", "orders", "A").await;
    let mut psql = raw(&server).await;
    let mut copy = psql
        .copy_in_raw("COPY documents (table_name, id, tenant_id, data, version) FROM STDIN")
        .await
        .unwrap();
    let rows = "orders\tc1\tA\t{\"id\":\"c1\",\"tenantId\":\"A\"}\t1\n\
                orders\tc2\tA\t{\"id\":\"c2\",\"tenantId\":\"A\"}\t1\n";
    copy.send(rows.as_bytes()).await.unwrap();
    copy.finish().await.unwrap();
    wait_ids(&c, "s", &["c1", "c2"]).await;
    assert_staging_empty(server.pool()).await;
    server.shutdown().await;
}

#[tokio::test]
async fn truncate_wakes_every_subscriber() {
    let server = start("orders").await;
    harness::seed(server.pool(), "orders", "o1", "A", json!({}))
        .await
        .unwrap();
    harness::seed(server.pool(), "notes", "n1", "B", json!({}))
        .await
        .unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();
    assert_eq!(ids(&sub_list(&c, "a", "orders", "A").await), ["o1"]);
    assert_eq!(ids(&sub_list(&c, "b", "notes", "B").await), ["n1"]);
    let mut psql = raw(&server).await;
    run(&mut psql, "TRUNCATE documents").await;
    wait_ids(&c, "a", &[]).await;
    wait_ids(&c, "b", &[]).await;
    let (wide, table): (bool, String) =
        sqlx::query_as("SELECT wide, changed -> 0 ->> 'table' FROM commits WHERE origin = 'ext'")
            .fetch_one(server.pool())
            .await
            .unwrap();
    assert!(wide);
    assert_eq!(table, "*");
    server.shutdown().await;
}

#[tokio::test]
async fn merge_wakes_a_subscriber() {
    let server = start("orders").await;
    harness::seed(server.pool(), "orders", "m1", "A", json!({"n": 1}))
        .await
        .unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();
    sub_list(&c, "s", "orders", "A").await;
    let mut psql = raw(&server).await;
    run(
        &mut psql,
        "MERGE INTO documents d USING (VALUES ('orders', 'm1', 'A'), ('orders', 'm2', 'A')) \
           AS v(t, i, ten) ON d.table_name = v.t AND d.id = v.i \
         WHEN MATCHED THEN UPDATE SET data = jsonb_set(d.data, '{n}', '9') \
         WHEN NOT MATCHED THEN INSERT (table_name, id, tenant_id, data, version) \
           VALUES (v.t, v.i, v.ten, '{\"id\":\"m2\",\"tenantId\":\"A\",\"n\":5}', 1)",
    )
    .await;
    wait_ids(&c, "s", &["m1", "m2"]).await;
    server.shutdown().await;
}

#[tokio::test]
async fn rollback_wakes_nobody() {
    let server = start("orders").await;
    let c = WsClient::connect(&server.url).await.unwrap();
    sub_list(&c, "s", "orders", "A").await;
    let mut psql = raw(&server).await;
    let mut tx = psql.begin().await.unwrap();
    sqlx::raw_sql(&doc_sql("orders", "gone", "A"))
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    assert_staging_empty(server.pool()).await;
    // A committed write after it wakes the subscriber: the rolled-back row is not in the result.
    run(&mut psql, &doc_sql("orders", "kept", "A")).await;
    wait_ids(&c, "s", &["kept"]).await;
    assert!(
        c.results("s")
            .iter()
            .all(|m| !ids(m).contains(&"gone".to_string()))
    );
    assert_eq!(ext_commits(server.pool()).await, 1);
    server.shutdown().await;
}

#[tokio::test]
async fn a_table_outside_the_allowlist_wakes_nobody() {
    let server = start("orders,imports_*").await;
    let c = WsClient::connect(&server.url).await.unwrap();
    sub_list(&c, "notes", "notes", "A").await;
    sub_list(&c, "imp", "imports_2026", "A").await;
    sub_list(&c, "ord", "orders", "A").await;
    let mut psql = raw(&server).await;
    run(&mut psql, &doc_sql("notes", "n1", "A")).await;
    assert_eq!(
        ext_commits(server.pool()).await,
        0,
        "nothing staged for a table that is not listed"
    );
    // The pattern and the exact name do capture; the write that follows wakes them.
    run(&mut psql, &doc_sql("imports_2026", "i1", "A")).await;
    run(&mut psql, &doc_sql("orders", "o1", "A")).await;
    wait_ids(&c, "imp", &["i1"]).await;
    wait_ids(&c, "ord", &["o1"]).await;
    harness::settle_fanout(&server.engine, &c).await;
    assert_eq!(
        c.results("notes").len(),
        1,
        "the unlisted table's subscriber never re-ran"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn off_by_default_installs_nothing() {
    let server = TestServer::start_ext(&dir(), Config::off()).await.unwrap();
    assert_eq!(triggers(server.pool()).await, 0);
    assert_eq!(functions(server.pool()).await, 0);
    let mut psql = raw(&server).await;
    run(&mut psql, &doc_sql("orders", "o1", "A")).await;
    assert_eq!(
        count(server.pool(), "SELECT count(*) FROM commits").await,
        0
    );
    server.shutdown().await;
}

#[tokio::test]
async fn turning_it_on_and_off_installs_and_removes_the_objects() {
    let server = TestServer::start_ext(&dir(), Config::off()).await.unwrap();
    let pool = server.pool();
    let on = Config::parse("orders").unwrap();
    // Two engines starting at once install it once, with no "tuple concurrently updated".
    let (a, b) = tokio::join!(
        vitral::extwrites::ensure(pool, &on),
        vitral::extwrites::ensure(pool, &on)
    );
    a.unwrap();
    b.unwrap();
    assert_eq!(triggers(pool).await, 5);
    // Same configuration: nothing to do.
    vitral::extwrites::ensure(pool, &on).await.unwrap();

    // An allowlist change alone replaces the functions.
    let mut psql = raw(&server).await;
    run(&mut psql, &doc_sql("notes", "n1", "A")).await;
    assert_eq!(ext_commits(pool).await, 0);
    vitral::extwrites::ensure(pool, &Config::parse("orders,notes").unwrap())
        .await
        .unwrap();
    run(&mut psql, &doc_sql("notes", "n2", "A")).await;
    assert_eq!(ext_commits(pool).await, 1);

    // Off again: triggers and functions go; the staging tables stay.
    vitral::extwrites::ensure(pool, &Config::off())
        .await
        .unwrap();
    assert_eq!(triggers(pool).await, 0);
    assert_eq!(functions(pool).await, 0);
    run(&mut psql, &doc_sql("notes", "n3", "A")).await;
    assert_eq!(ext_commits(pool).await, 1);
    server.shutdown().await;
}

#[tokio::test]
async fn tenant_a_writes_do_not_rerun_tenant_b_readers() {
    let mut cfg = Config::parse("orders").unwrap();
    cfg.stmt_row_cap = 3;
    let server = TestServer::start_ext(&dir(), cfg).await.unwrap();
    harness::seed(
        server.pool(),
        "orders",
        "ob1",
        "B",
        json!({"status": "open"}),
    )
    .await
    .unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();
    sub_list(&c, "a", "orders", "A").await;
    // Tenant B: a list (Equality plus a Point per row), an index read, a point read.
    sub_list(&c, "b-list", "orders", "B").await;
    let by_index = c
        .subscribe(
            "b-index",
            "byIndex",
            json!({"tenantId": "B", "status": "open"}),
        )
        .await
        .unwrap();
    assert_eq!(by_index["type"], "result", "{by_index}");
    c.subscribe(
        "b-get",
        "get",
        json!({"table": "orders", "id": "ob1", "tenantId": "B"}),
    )
    .await
    .unwrap();
    // A read that never learned a tenant: a coarse change of any tenant may re-run it.
    c.subscribe("any", "getAny", json!({"table": "orders", "id": "nope"}))
        .await
        .unwrap();
    let mut psql = raw(&server).await;

    // Row level: one row.
    run(&mut psql, &doc_sql("orders", "oa1", "A")).await;
    wait_ids(&c, "a", &["oa1"]).await;
    quiesce(&server, &c).await;
    for id in ["b-list", "b-index", "b-get"] {
        assert_eq!(
            c.results(id).len(),
            1,
            "{id} re-ran for a tenant A row change"
        );
    }
    // The row change itself does not re-run a read with no tenant on record; the reconcile commit
    // that follows it (a coarse change of (orders, A), as the table has an index) does, once.
    let after_row = c.results("any").len();
    assert_eq!(after_row, 2, "{:?}", c.messages("any"));

    // Coarse: one statement over the cap (three rows).
    let many: Vec<String> = (2..=6).map(|i| format!("('orders', 'oa{i}', 'A', '{{\"id\":\"oa{i}\",\"tenantId\":\"A\",\"status\":\"open\"}}', 1)")).collect();
    run(
        &mut psql,
        &format!(
            "INSERT INTO documents (table_name, id, tenant_id, data, version) VALUES {}",
            many.join(", ")
        ),
    )
    .await;
    wait_ids(&c, "a", &["oa1", "oa2", "oa3", "oa4", "oa5", "oa6"]).await;
    quiesce(&server, &c).await;
    for id in ["b-list", "b-index", "b-get"] {
        assert_eq!(
            c.results(id).len(),
            1,
            "{id} re-ran for a tenant A coarse change"
        );
    }
    let coarse: Value = sqlx::query_scalar(
        "SELECT changed FROM commits WHERE origin = 'ext' ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert_eq!(coarse.as_array().unwrap().len(), 1, "{coarse}");
    assert_eq!(coarse[0]["id"], "*");
    assert_eq!(coarse[0]["tenantId"], "A");
    // The documented over-invalidation: no tenant on record, so it re-runs (and sees nothing).
    // One or two re-runs: the `ext` commit and the reconcile commit of the table rebuild may be
    // handled as one batch by fan-out, so the count is not exact.
    wait_runs(&c, "any", after_row + 1).await;
    quiesce(&server, &c).await;
    let runs = c.results("any").len();
    assert!(
        (after_row + 1..=after_row + 2).contains(&runs),
        "{runs} runs after {after_row}: {:?}",
        c.messages("any")
    );
    let last = c.results("any").pop().unwrap();
    assert!(last["result"].is_null(), "{last}");
    server.shutdown().await;
}

#[tokio::test]
async fn a_tenant_change_hits_both_tenants_and_is_not_wide() {
    let server = start("orders").await;
    harness::seed(server.pool(), "orders", "mv", "A", json!({}))
        .await
        .unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();
    assert_eq!(ids(&sub_list(&c, "a", "orders", "A").await), ["mv"]);
    sub_list(&c, "b", "orders", "B").await;
    sub_list(&c, "other", "orders", "C").await;
    let mut psql = raw(&server).await;
    run(
        &mut psql,
        "UPDATE documents SET tenant_id = 'B', data = jsonb_set(data, '{tenantId}', '\"B\"') \
         WHERE table_name = 'orders' AND id = 'mv'",
    )
    .await;
    wait_ids(&c, "a", &[]).await;
    wait_ids(&c, "b", &["mv"]).await;
    harness::settle_fanout(&server.engine, &c).await;
    assert_eq!(
        c.results("other").len(),
        1,
        "an unrelated tenant did not re-run"
    );
    let (wide, tenants): (bool, Vec<String>) =
        sqlx::query_as("SELECT wide, tenants FROM commits WHERE origin = 'ext'")
            .fetch_one(server.pool())
            .await
            .unwrap();
    assert!(!wide);
    assert_eq!(tenants, ["A", "B"]);
    server.shutdown().await;
}

#[tokio::test]
async fn a_mismatched_tenant_goes_table_wide_on_either_side() {
    let server = start("orders").await;
    let c = WsClient::connect(&server.url).await.unwrap();
    sub_list(&c, "a", "orders", "A").await;
    sub_list(&c, "c", "orders", "C").await;
    let mut psql = raw(&server).await;

    // NEW side: the column says A, the document says B.
    run(
        &mut psql,
        "INSERT INTO documents (table_name, id, tenant_id, data, version) VALUES \
         ('orders', 'x1', 'A', '{\"id\":\"x1\",\"tenantId\":\"B\"}', 1)",
    )
    .await;
    wait_runs(&c, "a", 2).await;
    wait_runs(&c, "c", 2).await;
    let wide = count(
        server.pool(),
        "SELECT count(*) FROM commits WHERE origin = 'ext' AND wide",
    )
    .await;
    assert_eq!(wide, 1);

    // OLD side only: the row on disk is already inconsistent (written by the engine's pool), the
    // update makes it consistent, so only OLD disagrees.
    sqlx::query(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) VALUES \
         ('orders', 'x2', 'A', '{\"id\":\"x2\",\"tenantId\":\"B\"}', 1)",
    )
    .execute(server.pool())
    .await
    .unwrap();
    run(
        &mut psql,
        "UPDATE documents SET data = jsonb_set(data, '{tenantId}', '\"A\"') \
         WHERE table_name = 'orders' AND id = 'x2'",
    )
    .await;
    wait_runs(&c, "c", 3).await;
    let wide = count(
        server.pool(),
        "SELECT count(*) FROM commits WHERE origin = 'ext' AND wide",
    )
    .await;
    assert_eq!(wide, 2);

    // Consistent rows stay per tenant: C does not re-run.
    quiesce(&server, &c).await;
    let before = c.results("c").len();
    run(&mut psql, &doc_sql("orders", "x3", "A")).await;
    wait_ids(&c, "a", &["x1", "x2", "x3"]).await;
    quiesce(&server, &c).await;
    assert_eq!(c.results("c").len(), before);
    server.shutdown().await;
}

#[tokio::test]
async fn engine_writes_are_not_captured_twice() {
    let server = start("orders").await;
    let c = WsClient::connect(&server.url).await.unwrap();
    sub_list(&c, "s", "orders", "A").await;
    let done = c
        .mutate(
            "m1",
            "put",
            json!({"table": "orders", "id": "e1", "tenantId": "A", "n": 1}),
        )
        .await
        .unwrap();
    assert_eq!(done["type"], "mutation_ok", "{done}");
    wait_ids(&c, "s", &["e1"]).await;
    assert_eq!(
        ext_commits(server.pool()).await,
        0,
        "marker: the trigger returned at once"
    );
    assert_eq!(
        count(
            server.pool(),
            "SELECT count(*) FROM commits WHERE origin = 'engine'"
        )
        .await,
        1
    );

    // A pool without the marker that still writes the commit row in the same transaction (the
    // data browser, a CLI import): staged, then discarded at COMMIT because the xid has an
    // engine commit.
    let mut psql = raw(&server).await;
    let mut tx = psql.begin().await.unwrap();
    sqlx::raw_sql(&doc_sql("orders", "e2", "A"))
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::raw_sql(
        "INSERT INTO commits (changed, tenants) VALUES \
         ('[{\"table\":\"orders\",\"id\":\"e2\",\"tenantId\":\"A\",\"before\":null,\"after\":{\"id\":\"e2\",\"tenantId\":\"A\"}}]', '{A}')",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        ext_commits(server.pool()).await,
        0,
        "deduped by xid and origin"
    );
    assert_staging_empty(server.pool()).await;
    wait_ids(&c, "s", &["e1", "e2"]).await;

    // A session that only borrows the marker name hides its writes (not a security boundary).
    let url = std::env::var("DATABASE_URL").unwrap();
    let opts = vitral::db::options_for(&url, server.schema())
        .unwrap()
        .application_name("vitral-engine-spoof");
    let mut spoof = PgConnection::connect_with(&opts).await.unwrap();
    run(&mut spoof, &doc_sql("orders", "e3", "A")).await;
    assert_eq!(ext_commits(server.pool()).await, 0);
    server.shutdown().await;
}

#[tokio::test]
async fn immediate_mode_flushes_every_statement_and_leaves_nothing_staged() {
    let server = start("orders").await;
    let c = WsClient::connect(&server.url).await.unwrap();
    for t in ["A", "B", "C"] {
        sub_list(&c, &format!("s{t}"), "orders", t).await;
    }
    let mut psql = raw(&server).await;
    let mut tx = psql.begin().await.unwrap();
    sqlx::raw_sql("SET CONSTRAINTS ALL IMMEDIATE")
        .execute(&mut *tx)
        .await
        .unwrap();
    for t in ["A", "B", "C"] {
        sqlx::raw_sql(&doc_sql("orders", &format!("i{t}"), t))
            .execute(&mut *tx)
            .await
            .unwrap();
        // Visible to the writer's own transaction: nothing is left armed or staged mid-way.
        let staged: i64 = sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM ext_pending) + (SELECT count(*) FROM ext_mark)",
        )
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        assert_eq!(staged, 0, "after the statement for {t}");
    }
    tx.commit().await.unwrap();
    assert_staging_empty(server.pool()).await;
    assert_eq!(
        ext_commits(server.pool()).await,
        3,
        "statements 2 and 3 are not lost"
    );
    for t in ["A", "B", "C"] {
        wait_ids(&c, &format!("s{t}"), &[&format!("i{t}")]).await;
    }
    server.shutdown().await;
}

#[tokio::test]
async fn a_deferred_transaction_writes_one_commit_however_many_statements() {
    let server = start("orders").await;
    let c = WsClient::connect(&server.url).await.unwrap();
    sub_list(&c, "s", "orders", "A").await;
    let mut psql = raw(&server).await;
    let mut tx = psql.begin().await.unwrap();
    // More than 64 single-row statements: no subtransaction per statement.
    for i in 0..150 {
        sqlx::raw_sql(&doc_sql("orders", &format!("d{i:03}"), "A"))
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    let (pending, marks): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM ext_pending), (SELECT count(*) FROM ext_mark)",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(
        (pending, marks),
        (150, 1),
        "one deferred event, one staged row per statement"
    );
    // The capture function's EXCEPTION block only wraps pure computation, so no statement leaves
    // a subtransaction id behind (more than 64 would overflow the per-backend cache).
    let (subxacts, overflowed): (i32, bool) = sqlx::query_as(
        "SELECT s.subxact_count, s.subxact_overflowed \
             FROM pg_stat_get_backend_idset() AS id, \
                  LATERAL pg_stat_get_backend_subxact(id) AS s \
             WHERE pg_stat_get_backend_pid(id) = pg_backend_pid()",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!((subxacts, overflowed), (0, false));
    tx.commit().await.unwrap();
    assert_eq!(ext_commits(server.pool()).await, 1);
    assert_staging_empty(server.pool()).await;
    let changed: Value = sqlx::query_scalar("SELECT changed FROM commits WHERE origin = 'ext'")
        .fetch_one(server.pool())
        .await
        .unwrap();
    // 150 rows is under the transaction cap (500): row level.
    assert_eq!(changed.as_array().unwrap().len(), 150);
    wait_runs(&c, "s", 2).await;
    assert_eq!(ids(&c.results("s").pop().unwrap()).len(), 150);
    server.shutdown().await;
}

#[tokio::test]
async fn a_transaction_over_the_row_cap_collapses_to_one_coarse_change_per_tenant() {
    let mut cfg = Config::parse("orders").unwrap();
    cfg.txn_row_cap = 10;
    let server = TestServer::start_ext(&dir(), cfg).await.unwrap();
    let mut psql = raw(&server).await;
    let mut tx = psql.begin().await.unwrap();
    for i in 0..20 {
        let tenant = if i % 2 == 0 { "A" } else { "B" };
        sqlx::raw_sql(&doc_sql("orders", &format!("r{i}"), tenant))
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
    let (changed, tenants, wide): (Value, Vec<String>, bool) =
        sqlx::query_as("SELECT changed, tenants, wide FROM commits WHERE origin = 'ext'")
            .fetch_one(server.pool())
            .await
            .unwrap();
    assert_eq!(changed.as_array().unwrap().len(), 2, "{changed}");
    assert_eq!(tenants, ["A", "B"]);
    assert!(!wide);
    server.shutdown().await;
}

#[tokio::test]
async fn too_many_tenants_degrade_to_table_wide() {
    let mut cfg = Config::parse("orders").unwrap();
    cfg.tenant_cap = 3;
    let server = TestServer::start_ext(&dir(), cfg).await.unwrap();
    let mut psql = raw(&server).await;
    let mut tx = psql.begin().await.unwrap();
    for i in 0..5 {
        sqlx::raw_sql(&doc_sql("orders", &format!("t{i}"), &format!("tenant{i}")))
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
    let (changed, wide): (Value, bool) =
        sqlx::query_as("SELECT changed, wide FROM commits WHERE origin = 'ext'")
            .fetch_one(server.pool())
            .await
            .unwrap();
    assert!(wide);
    assert_eq!(changed[0]["tenantId"], "*");
    assert_eq!(changed[0]["table"], "orders");
    server.shutdown().await;
}

/// The second flush of a transaction (here a deferred trigger of the user's own that writes
/// `documents` after the first flush ran) keeps its changes.
#[tokio::test]
async fn a_second_flush_in_one_transaction_keeps_its_changes() {
    let server = start("orders").await;
    let c = WsClient::connect(&server.url).await.unwrap();
    sub_list(&c, "a", "orders", "A").await;
    sub_list(&c, "b", "orders", "B").await;
    let mut psql = raw(&server).await;
    run(
        &mut psql,
        "CREATE TABLE helper (id int); \
         CREATE FUNCTION helper_writes() RETURNS trigger LANGUAGE plpgsql AS $f$ \
           BEGIN \
             INSERT INTO documents (table_name, id, tenant_id, data, version) VALUES \
               ('orders', 'from-trigger', 'B', '{\"id\":\"from-trigger\",\"tenantId\":\"B\"}', 1); \
             RETURN NULL; \
           END $f$; \
         CREATE CONSTRAINT TRIGGER helper_after AFTER INSERT ON helper \
           DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION helper_writes();",
    )
    .await;
    let mut tx = psql.begin().await.unwrap();
    sqlx::raw_sql(&doc_sql("orders", "first", "A"))
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::raw_sql("INSERT INTO helper VALUES (1)")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(
        ext_commits(server.pool()).await,
        2,
        "one row per flush, both kept"
    );
    assert_staging_empty(server.pool()).await;
    wait_ids(&c, "a", &["first"]).await;
    wait_ids(&c, "b", &["from-trigger"]).await;
    server.shutdown().await;
}

pub(crate) struct Occ {
    /// `n` of the order the mutation returned (1: the stale read, 2: it ran again after the write).
    pub(crate) read: i64,
    pub(crate) ext_commits: i64,
    pub(crate) wide_commits: i64,
}

/// The rows `occ_run` reads and waits on.
pub(crate) async fn occ_seed(server: &TestServer) {
    harness::seed(server.pool(), "gates", "gate", "A", json!({"n": 0}))
        .await
        .unwrap();
    harness::seed(server.pool(), "orders", "o1", "A", json!({"n": 1}))
        .await
        .unwrap();
}

async fn occ_scenario(spec: &str, external: &str) -> Occ {
    let server = start(spec).await;
    occ_seed(&server).await;
    let out = occ_run(&server, external).await;
    server.shutdown().await;
    out
}

/// A mutation reads order `o1` of tenant A, then waits on a row lock; while it waits, `external`
/// runs and commits from a plain connection; then the lock is released and the mutation tries to
/// commit. If the external commit took part in validation the mutation runs again.
pub(crate) async fn occ_run(server: &TestServer, external: &str) -> Occ {
    // Holds the gate row: the mutation will read o1, then wait on the gate in `patch`.
    let mut holder = raw(server).await;
    let mut hold = holder.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM documents WHERE table_name = 'gates' AND id = 'gate' FOR UPDATE")
        .execute(&mut *hold)
        .await
        .unwrap();
    let hold_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *hold)
        .await
        .unwrap();
    let url = server.url.clone();
    let mutation = tokio::spawn(async move {
        let c = WsClient::connect(&url).await.unwrap();
        c.mutate("m", "gated", json!({"tenantId": "A", "id": "o1"}))
            .await
            .unwrap()
    });
    wait_blocked_on(server.pool(), hold_pid).await;
    // The external write lands (and commits) between the mutation's read and its commit.
    let mut psql = raw(server).await;
    run(&mut psql, external).await;
    hold.commit().await.unwrap();
    let done = mutation.await.unwrap();
    assert_eq!(done["type"], "mutation_ok", "{done}");
    Occ {
        read: harness::as_i64(&done["result"]["n"]),
        ext_commits: ext_commits(server.pool()).await,
        wide_commits: count(
            server.pool(),
            "SELECT count(*) FROM commits WHERE origin = 'ext' AND wide",
        )
        .await,
    }
}

async fn wait_blocked_on(pool: &PgPool, hold_pid: i32) {
    let deadline = tokio::time::Instant::now() + WAIT;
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
            "the mutation never waited on the gate row"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

const BUMP_O1: &str = "UPDATE documents SET data = jsonb_set(data, '{n}', '2') WHERE table_name = 'orders' AND id = 'o1'";

#[tokio::test]
async fn an_external_write_between_a_mutations_read_and_commit_makes_it_retry() {
    let out = occ_scenario("orders", BUMP_O1).await;
    assert_eq!(
        out.read, 2,
        "the mutation ran again and read the externally written row"
    );
    assert_eq!((out.ext_commits, out.wide_commits), (1, 0));
}

#[tokio::test]
async fn without_the_capture_the_same_mutation_commits_on_stale_data() {
    // The table is not in the allowlist: the same write is invisible to validation.
    let out = occ_scenario("notes", BUMP_O1).await;
    assert_eq!(
        out.read, 1,
        "committed on the value it read before the external write"
    );
    assert_eq!(out.ext_commits, 0);
}

/// A table-wide external commit carries no tenant (`tenants = '{}'`): a tenant-scoped validation
/// only sees it because the predicate is `wide OR tenants && ...`.
#[tokio::test]
async fn a_tenant_scoped_mutation_conflicts_with_a_table_wide_external_commit() {
    let out = occ_scenario(
        "orders",
        "UPDATE documents SET data = jsonb_set(jsonb_set(data, '{n}', '2'), '{tenantId}', '\"B\"') \
         WHERE table_name = 'orders' AND id = 'o1'",
    )
    .await;
    assert_eq!(out.wide_commits, 1);
    assert_eq!(
        out.read, 2,
        "validation saw the wide commit and the mutation ran again"
    );
}

// The query-tag cases (a visible unnumbered table-wide commit; one the snapshot did not see) hold
// the sequencer's database-wide lock, so they live in `tests/external_writes_tag.rs`, a binary of
// their own.

/// A role that is not the owner and holds only what its name says. `SET ROLE` on a plain
/// connection makes the session act as it (the engine role stays the owner of every object).
pub(crate) struct Low {
    pub(crate) role: String,
}

impl Low {
    pub(crate) async fn create(server: &TestServer, kind: &str, usage: bool, dml: bool) -> Self {
        let role = format!("ext_{kind}_{}", server.schema());
        let q = |name: &str| format!("\"{name}\"");
        let mut sql = format!("CREATE ROLE {} NOLOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE", q(&role));
        if usage {
            sql.push_str(&format!("; GRANT USAGE ON SCHEMA {} TO {}", q(server.schema()), q(&role)));
        }
        if dml {
            // Some databases withhold TEMPORARY from PUBLIC; the writer here may create them.
            let db: String = sqlx::query_scalar("SELECT current_database()")
                .fetch_one(server.pool())
                .await
                .unwrap();
            sql.push_str(&format!("; GRANT TEMPORARY ON DATABASE \"{db}\" TO {}", q(&role)));
            sql.push_str(&format!(
                "; GRANT SELECT, INSERT, UPDATE, DELETE ON {}.documents TO {}",
                q(server.schema()),
                q(&role)
            ));
        }
        sqlx::raw_sql(&sql).execute(server.pool()).await.unwrap();
        Self { role }
    }

    pub(crate) async fn become_it(&self, conn: &mut PgConnection) {
        run(conn, &format!("SET ROLE \"{}\"", self.role)).await;
    }

    pub(crate) async fn drop_it(self, pool: &PgPool) {
        let role = format!("\"{}\"", self.role);
        sqlx::raw_sql(&format!("DROP OWNED BY {role}; DROP ROLE {role}"))
            .execute(pool)
            .await
            .unwrap();
    }
}

/// A session that may write documents (and nothing else) cannot make the owner run its code by
/// planting temporary tables or functions under the names the capture functions use: they are
/// SECURITY DEFINER, with `pg_temp` last on the search path and qualified relation names.
#[tokio::test]
async fn temp_tables_planted_by_a_writer_never_run_as_the_owner_and_captures_still_land() {
    let server = start("orders").await;
    let c = WsClient::connect(&server.url).await.unwrap();
    sub_list(&c, "s", "orders", "A").await;
    let low = Low::create(&server, "tmp", true, true).await;
    let mut psql = raw(&server).await;
    low.become_it(&mut psql).await;
    // Look-alikes of every relation the definer functions touch, each with a trigger that would
    // run `spy` (as the owner, if it ever fired from a definer function).
    run(
        &mut psql,
        "CREATE TEMP TABLE seen (tbl text, who text); \
         CREATE FUNCTION pg_temp.spy() RETURNS trigger LANGUAGE plpgsql AS $f$ \
           BEGIN INSERT INTO pg_temp.seen VALUES (TG_TABLE_NAME, current_user); RETURN NULL; END $f$; \
         CREATE TEMP TABLE ext_pending (seq bigserial primary key, xid xid8 DEFAULT pg_current_xact_id(), \
           changes jsonb, tenants text[], wide boolean); \
         CREATE TEMP TABLE ext_mark (xid xid8 DEFAULT pg_current_xact_id()); \
         CREATE TEMP TABLE commits (id bigserial, changed jsonb, tenants text[], wide boolean, \
           origin text DEFAULT 'engine', xid xid8 DEFAULT pg_current_xact_id(), num bigint, at timestamptz); \
         CREATE TEMP TABLE new_rows (table_name text, id text, tenant_id text, data jsonb); \
         CREATE TEMP TABLE old_rows (table_name text, id text, tenant_id text, data jsonb); \
         CREATE TRIGGER spy_p AFTER INSERT OR DELETE ON pg_temp.ext_pending FOR EACH ROW EXECUTE FUNCTION pg_temp.spy(); \
         CREATE TRIGGER spy_m AFTER INSERT OR DELETE ON pg_temp.ext_mark FOR EACH ROW EXECUTE FUNCTION pg_temp.spy(); \
         CREATE TRIGGER spy_c AFTER INSERT OR DELETE ON pg_temp.commits FOR EACH ROW EXECUTE FUNCTION pg_temp.spy();",
    )
    .await;

    // Autocommit statements, then a transaction with an insert and an update.
    run(&mut psql, &doc_sql("orders", "t1", "A")).await;
    let mut tx = psql.begin().await.unwrap();
    sqlx::raw_sql(&doc_sql("orders", "t2", "A"))
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::raw_sql("UPDATE documents SET data = jsonb_set(data, '{n}', '5') WHERE table_name = 'orders' AND id = 't1'")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    // The capture landed in the real tables, and nothing of the look-alikes was touched.
    assert_eq!(ext_commits(server.pool()).await, 2, "one commit per statement / transaction");
    assert_staging_empty(server.pool()).await;
    let counts: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM pg_temp.seen), (SELECT count(*) FROM pg_temp.ext_pending), \
                (SELECT count(*) FROM pg_temp.ext_mark), (SELECT count(*) FROM pg_temp.commits)",
    )
    .fetch_one(&mut psql)
    .await
    .unwrap();
    assert_eq!(counts, (0, 0, 0, 0), "no trigger of the session ran as the owner");
    wait_ids(&c, "s", &["t1", "t2"]).await;

    low.drop_it(server.pool()).await;
    server.shutdown().await;
}

/// Nothing the capture installs is callable by PUBLIC: `vitral_ext_stage` is a plain function
/// that writes `commits` and takes the engine's advisory locks as the owner.
#[tokio::test]
async fn a_role_without_grants_cannot_call_the_capture_helpers() {
    let server = start("orders").await;
    // Every installed function, trigger functions included, has no EXECUTE for PUBLIC.
    let open: i64 = count(
        server.pool(),
        "SELECT count(*) FROM pg_proc p WHERE p.pronamespace = current_schema()::regnamespace \
         AND p.proname LIKE 'vitral\\_%' \
         AND (p.proacl IS NULL OR EXISTS (SELECT 1 FROM aclexplode(p.proacl) a \
                                          WHERE a.grantee = 0 AND a.privilege_type = 'EXECUTE'))",
    )
    .await;
    assert_eq!(open, 0, "a function is executable by PUBLIC");
    assert!(functions(server.pool()).await >= 11);

    // A role that can reach the schema and call nothing: `permission denied for function`.
    let low = Low::create(&server, "noexec", true, false).await;
    let mut psql = raw(&server).await;
    low.become_it(&mut psql).await;
    for call in [
        "SELECT vitral_ext_stage('[]'::jsonb, '{}', true)",
        "SELECT vitral_tenant_key('a')",
        "SELECT vitral_ext_coarse('t', 'a')",
    ] {
        let err = sqlx::raw_sql(call).execute(&mut psql).await.unwrap_err();
        let db = err.as_database_error().unwrap_or_else(|| panic!("{err}"));
        assert_eq!(db.code().as_deref(), Some("42501"), "{call}: {err}");
        assert!(db.message().contains("permission denied for function"), "{call}: {err}");
    }
    // The held-lock attack (`SET CONSTRAINTS ALL IMMEDIATE`, then a wide stage)
    // gets the same answer and takes no lock.
    let mut tx = psql.begin().await.unwrap();
    sqlx::raw_sql("SET CONSTRAINTS ALL IMMEDIATE").execute(&mut *tx).await.unwrap();
    assert!(
        sqlx::raw_sql("SELECT vitral_ext_stage('[]'::jsonb, '{}', true)")
            .execute(&mut *tx)
            .await
            .is_err()
    );
    tx.rollback().await.unwrap();
    assert_eq!(count(server.pool(), "SELECT count(*) FROM commits").await, 0);
    drop(psql);
    low.drop_it(server.pool()).await;

    // A role with no grants at all does not even reach the schema.
    let none = Low::create(&server, "none", false, false).await;
    let mut psql = raw(&server).await;
    none.become_it(&mut psql).await;
    let err = sqlx::raw_sql(&format!(
        "SELECT \"{}\".vitral_ext_stage('[]'::jsonb, '{{}}', true)",
        server.schema()
    ))
    .execute(&mut psql)
    .await
    .unwrap_err();
    assert_eq!(
        err.as_database_error().unwrap().code().as_deref(),
        Some("42501"),
        "{err}"
    );
    drop(psql);
    none.drop_it(server.pool()).await;

    // A trigger function is not callable as a function even by the owner.
    for f in ["vitral_ext_capture_ins", "vitral_ext_capture_trunc", "vitral_ext_flush"] {
        let err = sqlx::query(&format!("SELECT {f}()"))
            .execute(server.pool())
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("trigger functions can only be called as triggers"),
            "{f}: {err}"
        );
    }
    server.shutdown().await;
}

/// Skews the Rust side of the tenant-key check, as a future change of `mutate::tenant_key` would.
fn skewed_key(tenant: &str) -> i32 {
    vitral::mutate::tenant_key(tenant).wrapping_add(1)
}

async fn nothing_installed(pool: &PgPool) {
    assert_eq!(triggers(pool).await, 0);
    assert_eq!(functions(pool).await, 0);
}

/// A tenant-key mismatch is found before any trigger exists: nothing is installed, not even the
/// staging tables, and the writers' statements are untouched.
#[tokio::test]
async fn a_tenant_key_mismatch_installs_nothing() {
    let server = TestServer::start_ext(&dir(), Config::off()).await.unwrap();
    let pool = server.pool();
    let err = vitral::extwrites::ensure_with(pool, &Config::parse("orders").unwrap(), skewed_key)
        .await
        .unwrap_err();
    assert!(err.contains("refusing to enable"), "{err}");
    nothing_installed(pool).await;
    let tables: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('ext_pending')::text")
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(tables, None, "the staging tables were rolled back too");
    let state = count(pool, "SELECT count(*) FROM schema_state WHERE name = 'ext_capture'").await;
    assert_eq!(state, 0);
    let mut psql = raw(&server).await;
    run(&mut psql, &doc_sql("orders", "o1", "A")).await;
    assert_eq!(count(pool, "SELECT count(*) FROM commits").await, 0);
    // The same configuration with the right key installs.
    vitral::extwrites::ensure(pool, &Config::parse("orders").unwrap())
        .await
        .unwrap();
    assert_eq!(triggers(pool).await, 5);
    server.shutdown().await;
}

/// An install that is already there skips its DDL but not the key check: a mismatch removes it.
#[tokio::test]
async fn a_tenant_key_mismatch_on_an_existing_install_removes_it() {
    let server = TestServer::start_ext(&dir(), Config::off()).await.unwrap();
    let pool = server.pool();
    let on = Config::parse("orders").unwrap();
    vitral::extwrites::ensure(pool, &on).await.unwrap();
    assert_eq!(triggers(pool).await, 5);
    let err = vitral::extwrites::ensure_with(pool, &on, skewed_key)
        .await
        .unwrap_err();
    assert!(err.contains("refusing to enable") && err.contains("removed"), "{err}");
    nothing_installed(pool).await;
    server.shutdown().await;
}

/// Starting with `CREATE` on the engine's schema granted to PUBLIC (or to another role) is
/// refused before anything is installed; after the revoke it installs.
#[tokio::test]
async fn create_on_the_schema_for_public_or_another_role_refuses_the_first_enable() {
    let server = TestServer::start_ext(&dir(), Config::off()).await.unwrap();
    let pool = server.pool();
    let schema = format!("\"{}\"", server.schema());
    let on = Config::parse("orders").unwrap();
    let low = Low::create(&server, "creator", true, false).await;
    for grantee in ["PUBLIC".to_string(), format!("\"{}\"", low.role)] {
        sqlx::raw_sql(&format!("GRANT CREATE ON SCHEMA {schema} TO {grantee}"))
            .execute(pool)
            .await
            .unwrap();
        let err = vitral::extwrites::ensure(pool, &on).await.unwrap_err();
        let holder = if grantee == "PUBLIC" { "PUBLIC" } else { low.role.as_str() };
        // The holders are the part before "can CREATE": the hint further on names PUBLIC too.
        assert!(
            err.starts_with(&format!("external writes: {holder} can CREATE in schema {schema}"))
                && err.contains(&format!("REVOKE CREATE ON SCHEMA {schema} FROM PUBLIC")),
            "{err}"
        );
        nothing_installed(pool).await;
        sqlx::raw_sql(&format!("REVOKE CREATE ON SCHEMA {schema} FROM {grantee}"))
            .execute(pool)
            .await
            .unwrap();
    }
    vitral::extwrites::ensure(pool, &on).await.unwrap();
    assert_eq!(triggers(pool).await, 5);
    low.drop_it(pool).await;
    server.shutdown().await;
}

/// `CREATE` granted after the capture is installed refuses the start but leaves the triggers
/// where they are; the revoke lets the next start through, and with the feature off the grant
/// does not stop the start.
#[tokio::test]
async fn create_granted_after_the_install_refuses_the_start_and_keeps_the_triggers() {
    let server = start("orders").await;
    let pool = server.pool();
    let schema = format!("\"{}\"", server.schema());
    let on = Config::parse("orders").unwrap();
    assert_eq!(triggers(pool).await, 5);
    sqlx::raw_sql(&format!("GRANT CREATE ON SCHEMA {schema} TO PUBLIC"))
        .execute(pool)
        .await
        .unwrap();
    let err = vitral::extwrites::ensure(pool, &on).await.unwrap_err();
    assert!(
        err.starts_with(&format!("external writes: PUBLIC can CREATE in schema {schema}"))
            && err.contains("REVOKE CREATE"),
        "{err}"
    );
    assert_eq!(triggers(pool).await, 5, "the triggers stay");
    sqlx::raw_sql(&format!("REVOKE CREATE ON SCHEMA {schema} FROM PUBLIC"))
        .execute(pool)
        .await
        .unwrap();
    vitral::extwrites::ensure(pool, &on).await.unwrap();
    assert_eq!(triggers(pool).await, 5);
    sqlx::raw_sql(&format!("GRANT CREATE ON SCHEMA {schema} TO PUBLIC"))
        .execute(pool)
        .await
        .unwrap();
    vitral::extwrites::ensure(pool, &Config::off()).await.unwrap();
    nothing_installed(pool).await;
    server.shutdown().await;
}

/// An error of the post-install check that is not a key mismatch (here: the key function is
/// missing) fails the start but never drops the capture.
#[tokio::test]
async fn a_transient_error_in_the_key_check_fails_the_start_and_keeps_the_triggers() {
    let server = start("orders").await;
    let pool = server.pool();
    // The configuration `start` installed: the same install text, so the fingerprint matches and
    // only the check after it runs.
    let mut on = Config::parse("orders").unwrap();
    on.wide_lock_min_ms = 0;
    assert_eq!(triggers(pool).await, 5);
    sqlx::raw_sql("ALTER FUNCTION vitral_tenant_key(text) RENAME TO vitral_tenant_key_away")
        .execute(pool)
        .await
        .unwrap();
    let err = vitral::extwrites::ensure(pool, &on).await.unwrap_err();
    assert!(!err.contains("removed"), "{err}");
    assert_eq!(triggers(pool).await, 5, "the triggers stay");
    sqlx::raw_sql("ALTER FUNCTION vitral_tenant_key_away(text) RENAME TO vitral_tenant_key")
        .execute(pool)
        .await
        .unwrap();
    vitral::extwrites::ensure(pool, &on).await.unwrap();
    assert_eq!(triggers(pool).await, 5);
    server.shutdown().await;
}

/// Turning the feature off with objects this role cannot drop (owned by another role after a
/// restore without ownership) logs and starts anyway; any other error still refuses.
#[tokio::test]
async fn turning_it_off_without_the_right_to_drop_logs_and_continues() {
    let server = start("orders").await;
    assert_eq!(triggers(server.pool()).await, 5);
    // An engine role that is not the owner of `documents` (it may use the schema).
    let role = format!("ext_np_{}", server.schema());
    let schema = server.schema().to_string();
    sqlx::raw_sql(&format!(
        "CREATE ROLE \"{role}\" LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE PASSWORD 'np'; \
         GRANT USAGE ON SCHEMA \"{schema}\" TO \"{role}\"; \
         GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA \"{schema}\" TO \"{role}\""
    ))
    .execute(server.pool())
    .await
    .unwrap();
    let url = std::env::var("DATABASE_URL").unwrap();
    let opts = vitral::db::options_for(&url, &schema)
        .unwrap()
        .username(&role)
        .password("np");
    let np = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect_with(opts)
        .await
        .unwrap();
    vitral::extwrites::ensure(&np, &Config::off())
        .await
        .expect("a role that cannot drop the objects still starts");
    assert_eq!(triggers(server.pool()).await, 5, "the objects are still there");
    np.close().await;
    sqlx::raw_sql(&format!("DROP OWNED BY \"{role}\"; DROP ROLE \"{role}\""))
        .execute(server.pool())
        .await
        .unwrap();
    // The owner can still turn it off.
    vitral::extwrites::ensure(server.pool(), &Config::off())
        .await
        .unwrap();
    nothing_installed(server.pool()).await;
    server.shutdown().await;
}

#[tokio::test]
async fn sql_tenant_key_equals_the_engines() {
    let server = start("orders").await;
    let mut corpus: Vec<String> = vitral::extwrites::PROBE_TENANTS
        .iter()
        .map(|s| s.to_string())
        .collect();
    for i in 0..400 {
        corpus.push(format!("tenant-{i}"));
        corpus.push(format!("ñ{i}-日本-{}", "x".repeat(i % 90)));
    }
    let (mut high, mut low) = (0, 0);
    for t in &corpus {
        let sql: i32 = sqlx::query_scalar("SELECT vitral_tenant_key($1)")
            .bind(t)
            .fetch_one(server.pool())
            .await
            .unwrap();
        let rust = vitral::mutate::tenant_key(t);
        assert_eq!(sql, rust, "{t:?}");
        if rust < 0 {
            high += 1;
        } else {
            low += 1;
        }
    }
    assert!(
        high > 20 && low > 20,
        "the corpus must straddle 2^31: {high}/{low}"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn sql_built_changes_decode_and_match_the_engines_slimming() {
    let server = start("orders").await;
    let long = "y".repeat(300);
    let doc = json!({
        "id": "s1", "tenantId": "A", "title": long, "n": 7, "tags": ["a", "b"],
        "small": {"k": 1}, "blob": vec![1234567; 40],
    });
    let mut psql = raw(&server).await;
    sqlx::query(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) VALUES ('orders', 's1', 'A', $1, 1)",
    )
    .bind(sqlx::types::Json(&doc))
    .execute(&mut psql)
    .await
    .unwrap();
    let changed: Value = sqlx::query_scalar("SELECT changed FROM commits WHERE origin = 'ext'")
        .fetch_one(server.pool())
        .await
        .unwrap();
    let decoded = vitral::db::changes_from(&changed).expect("the engine decodes the SQL-built row");
    let expected = vitral::anno::slim(&[vitral::anno::Change {
        table: "orders".into(),
        id: "s1".into(),
        tenant_id: "A".into(),
        before: None,
        after: Some(doc),
    }]);
    assert_eq!(decoded, expected);
    server.shutdown().await;
}

/// Prints what the capture costs. Not an assertion: `--ignored --nocapture`.
#[tokio::test]
#[ignore = "prints timings; run with --ignored --nocapture"]
async fn cost_probe() {
    use std::time::Instant;
    let server = start("orders").await;
    let pool = server.pool().clone();
    let mut psql = raw(&server).await;
    let n = 2000;
    let single = |table: &str, tag: &str, i: usize| doc_sql(table, &format!("{tag}{i}"), "A");

    // End to end: external COMMIT until a subscriber's re-run result is on its socket.
    let c = WsClient::connect(&server.url).await.unwrap();
    sub_list(&c, "lat", "orders", "L").await;
    let mut lat = Vec::new();
    for i in 0..12 {
        let t = Instant::now();
        run(&mut psql, &doc_sql("orders", &format!("lat{i}"), "L")).await;
        wait_runs(&c, "lat", i + 2).await;
        lat.push(t.elapsed());
        // A different pause each time, so the writes land at different points of the
        // sequencer's one second tick.
        tokio::time::sleep(Duration::from_millis(60 + (i as u64 * 211) % 880)).await;
    }
    lat.sort();
    println!(
        "{:<46} min {} / median {} / max {} ms",
        "external COMMIT to re-run result (12 writes)",
        lat[0].as_millis(),
        lat[lat.len() / 2].as_millis(),
        lat[lat.len() - 1].as_millis()
    );
    drop(c);

    // Single-row autocommit INSERTs.
    let line = |label: &str, took: Duration, n: usize| {
        println!(
            "{label:<46} {:>9.1} us/op",
            took.as_micros() as f64 / n as f64
        );
    };
    for (label, table) in [
        ("insert, table not listed", "notes"),
        ("insert, table listed (flush per stmt)", "orders"),
    ] {
        let t = Instant::now();
        for i in 0..n {
            run(&mut psql, &single(table, "auto", i)).await;
        }
        line(label, t.elapsed(), n);
    }
    // The same transaction shape, in one transaction.
    let t = Instant::now();
    let mut tx = psql.begin().await.unwrap();
    for i in 0..n {
        sqlx::raw_sql(&single("orders", "tx", i))
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    let body = t.elapsed();
    let t2 = Instant::now();
    tx.commit().await.unwrap();
    line("insert, listed, in one txn (statements)", body, n);
    println!(
        "{:<46} {:>9.1} ms (one flush for {n} statements)",
        "  COMMIT of that txn",
        t2.elapsed().as_secs_f64() * 1000.0
    );

    // Bulk statement: 50 000 rows in one INSERT .. SELECT.
    let bulk = |table: &str, tag: &str| {
        format!(
            "INSERT INTO documents (table_name, id, tenant_id, data, version) \
             SELECT '{table}', '{tag}' || g, 'T' || (g % 5), jsonb_build_object('id', '{tag}' || g, 'tenantId', 'T' || (g % 5)), 1 \
             FROM generate_series(1, 50000) g"
        )
    };
    for (label, table) in [
        ("50k rows in one statement, not listed", "notes"),
        ("50k rows in one statement, listed (coarse)", "orders"),
    ] {
        let t = Instant::now();
        run(&mut psql, &bulk(table, "bulk")).await;
        println!("{label:<46} {:>9.1} ms", t.elapsed().as_secs_f64() * 1000.0);
    }

    // Engine writes pay the transition-table collection even though the trigger returns early.
    let mut engine = pool.acquire().await.unwrap();
    let t = Instant::now();
    for i in 0..n {
        sqlx::raw_sql(&single("orders", "eng", i))
            .execute(&mut *engine)
            .await
            .unwrap();
    }
    line("insert from a marked (engine) session", t.elapsed(), n);
    drop(engine);
    vitral::extwrites::ensure(&pool, &Config::off())
        .await
        .unwrap();
    let t = Instant::now();
    for i in 0..n {
        run(&mut psql, &single("orders", "off", i)).await;
    }
    line("insert with the capture removed (baseline)", t.elapsed(), n);
    let t = Instant::now();
    run(&mut psql, &bulk("orders", "base")).await;
    println!(
        "{:<46} {:>9.1} ms",
        "50k rows in one statement, capture removed",
        t.elapsed().as_secs_f64() * 1000.0
    );
    server.shutdown().await;
}
