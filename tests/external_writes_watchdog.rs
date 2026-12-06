//! The watchdog of the external-writes capture (`src/extwatchdog.rs`): while the engine runs it
//! finds a trigger that was disabled or dropped, reinstalls the capture and announces every
//! captured table, and reports a role that can `CREATE` in the engine's schema. Its counters and
//! the exposure gauge are process-wide, so this file is its own binary and its tests take one lock.
//! Each test starts its own engine in its own schema with an explicit configuration.
use std::time::Duration;

use serde_json::{Value, json};
use sqlx::{Connection, PgConnection, PgPool};
use vitral::extwrites::Config;
use vitral::harness::{self, TestServer, WsClient};
use vitral::metrics::{Counter, counter};

const WAIT: Duration = Duration::from_secs(20);

/// One test at a time: the counters and the gauge belong to the process.
static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn dir() -> std::path::PathBuf {
    harness::fixtures_dir().join("external")
}

/// The capture on `spec`, checked every `secs` seconds.
async fn start(spec: &str, secs: u64) -> TestServer {
    let mut cfg = Config::parse(spec).unwrap();
    cfg.watchdog_secs = secs;
    TestServer::start_ext(&dir(), cfg).await.unwrap()
}

/// A session as psql would open it: same schema, no engine marker in `application_name`.
async fn raw(server: &TestServer) -> PgConnection {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    let opts = vitral::db::options_for(&url, server.schema())
        .unwrap()
        .application_name("psql");
    PgConnection::connect_with(&opts).await.unwrap()
}

async fn run(conn: &mut PgConnection, sql: &str) {
    sqlx::raw_sql(sql)
        .execute(conn)
        .await
        .unwrap_or_else(|err| panic!("{err} in: {sql}"));
}

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

fn doc_sql(id: &str) -> String {
    format!(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) VALUES \
         ('orders', '{id}', 'A', '{{\"id\":\"{id}\",\"tenantId\":\"A\"}}', 1)"
    )
}

async fn ext_commits(pool: &PgPool) -> i64 {
    count(pool, "SELECT count(*) FROM commits WHERE origin = 'ext'").await
}

async fn hint_commits(pool: &PgPool) -> i64 {
    count(pool, "SELECT count(*) FROM commits WHERE origin = 'ext-hint'").await
}

/// Capture triggers of this schema that are `ENABLE ALWAYS`.
async fn enabled_triggers(pool: &PgPool) -> i64 {
    count(
        pool,
        "SELECT count(*) FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid \
         WHERE t.tgname LIKE 'vitral\\_ext\\_%' AND t.tgenabled = 'A' \
           AND c.relnamespace = current_schema()::regnamespace",
    )
    .await
}

fn ids(msg: &Value) -> Vec<String> {
    let mut out: Vec<String> = msg["result"]
        .as_array()
        .map(|rows| rows.iter().filter_map(|r| r["id"].as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    out.sort();
    out
}

async fn subscribe_orders(c: &WsClient, id: &str) {
    let first = c
        .subscribe(id, "list", json!({"table": "orders", "tenantId": "A"}))
        .await
        .unwrap();
    assert_eq!(first["type"], "result", "{first}");
}

async fn wait_ids(c: &WsClient, id: &str, want: &[&str]) {
    let want: Vec<String> = want.iter().map(|s| s.to_string()).collect();
    c.wait_result(id, |m| ids(m) == want, WAIT)
        .await
        .unwrap_or_else(|err| panic!("{id} never showed {want:?}: {err}"));
}

/// Waits until `check` holds for the counter (a macro: `Counter` is not `Copy`).
macro_rules! wait_counter {
    ($which:ident, $name:expr, $check:expr) => {{
        let check = $check;
        let deadline = tokio::time::Instant::now() + WAIT;
        while !check(counter(Counter::$which)) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "{} never got there (is {})",
                $name,
                counter(Counter::$which)
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }};
}

/// Waits until every external commit is numbered, delivered and rebuilt, so counts taken after it
/// do not move.
async fn quiesce(server: &TestServer, c: &WsClient) {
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

#[tokio::test]
async fn a_disabled_trigger_is_enabled_again_and_subscribers_re_run() {
    let _one = ONE_AT_A_TIME.lock().await;
    let server = start("orders", 1).await;
    let pool = server.pool();
    let c = WsClient::connect(&server.url).await.unwrap();
    subscribe_orders(&c, "s").await;
    let mut psql = raw(&server).await;
    let (checks, repairs, failures, seen) = (
        counter(Counter::ExtWatchdogChecks),
        counter(Counter::ExtWatchdogRepairs),
        counter(Counter::ExtWatchdogFailures),
        counter(Counter::ExtCommits),
    );

    // A write made while the insert trigger is off is not recorded.
    run(&mut psql, "ALTER TABLE documents DISABLE TRIGGER vitral_ext_ins").await;
    run(&mut psql, &doc_sql("o1")).await;
    assert_eq!(ext_commits(pool).await, 0);

    // The next round enables it again and announces the table, so the subscriber re-runs and
    // shows the row nobody recorded.
    wait_counter!(ExtWatchdogRepairs, "ext_watchdog_repairs", |n| n > repairs);
    assert_eq!(enabled_triggers(pool).await, 5);
    wait_ids(&c, "s", &["o1"]).await;
    assert_eq!(hint_commits(pool).await, 1, "one table-wide announcement for the one table");
    assert_eq!(counter(Counter::ExtWatchdogRepairs), repairs + 1);
    assert_eq!(counter(Counter::ExtWatchdogFailures), failures);
    assert!(counter(Counter::ExtWatchdogChecks) > checks);
    assert_eq!(counter(Counter::ExtSchemaCreateExposed), 0);

    // And the capture works again.
    run(&mut psql, &doc_sql("o2")).await;
    wait_ids(&c, "s", &["o1", "o2"]).await;
    assert_eq!(ext_commits(pool).await, 1);
    quiesce(&server, &c).await;
    assert_eq!(
        counter(Counter::ExtCommits),
        seen + 2,
        "the announcement and the raw write, counted once each"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn a_dropped_trigger_is_created_again() {
    let _one = ONE_AT_A_TIME.lock().await;
    let server = start("orders", 1).await;
    let pool = server.pool();
    let c = WsClient::connect(&server.url).await.unwrap();
    subscribe_orders(&c, "s").await;
    let mut psql = raw(&server).await;
    let repairs = counter(Counter::ExtWatchdogRepairs);

    run(&mut psql, "DROP TRIGGER vitral_ext_upd ON documents").await;
    assert_eq!(enabled_triggers(pool).await, 4);
    wait_counter!(ExtWatchdogRepairs, "ext_watchdog_repairs", |n| n > repairs);
    assert_eq!(enabled_triggers(pool).await, 5);
    run(&mut psql, &doc_sql("o1")).await;
    run(
        &mut psql,
        "UPDATE documents SET data = jsonb_set(data, '{n}', '2') WHERE table_name = 'orders' AND id = 'o1'",
    )
    .await;
    c.wait_result("s", |m| m["result"][0]["n"] == 2, WAIT).await.unwrap();
    assert_eq!(ext_commits(pool).await, 2, "the insert and the update were both recorded");

    // The trigger that runs at COMMIT sits on another table.
    run(&mut psql, "DROP TRIGGER vitral_ext_flush ON ext_mark").await;
    assert_eq!(enabled_triggers(pool).await, 4);
    wait_counter!(ExtWatchdogRepairs, "ext_watchdog_repairs", |n| n > repairs + 1);
    assert_eq!(enabled_triggers(pool).await, 5);
    run(&mut psql, &doc_sql("o2")).await;
    wait_ids(&c, "s", &["o1", "o2"]).await;
    assert_eq!(ext_commits(pool).await, 3);
    assert_eq!(counter(Counter::ExtWatchdogRepairs), repairs + 2);
    server.shutdown().await;
}

#[tokio::test]
async fn a_repair_that_fails_is_counted_and_the_engine_keeps_running() {
    let _one = ONE_AT_A_TIME.lock().await;
    let server = start("orders", 1).await;
    let pool = server.pool();
    let c = WsClient::connect(&server.url).await.unwrap();
    subscribe_orders(&c, "s").await;
    let mut psql = raw(&server).await;
    let (repairs, failures) = (
        counter(Counter::ExtWatchdogRepairs),
        counter(Counter::ExtWatchdogFailures),
    );

    // A function of the install replaced by one with another return type: the install cannot
    // `CREATE OR REPLACE` it. With a trigger off, the capture is broken and cannot be repaired.
    run(
        &mut psql,
        "DROP FUNCTION vitral_ext_coarse(text, text); \
         CREATE FUNCTION vitral_ext_coarse(text, text) RETURNS text LANGUAGE sql AS $f$ SELECT ''::text $f$; \
         ALTER TABLE documents DISABLE TRIGGER vitral_ext_del",
    )
    .await;
    wait_counter!(ExtWatchdogFailures, "ext_watchdog_failures", |n| n >= failures + 2);
    assert_eq!(counter(Counter::ExtWatchdogRepairs), repairs);
    assert_eq!(enabled_triggers(pool).await, 4, "nothing was half installed");

    // The engine still serves: a subscriber sees a write that a trigger still captures.
    run(&mut psql, &doc_sql("o1")).await;
    wait_ids(&c, "s", &["o1"]).await;

    // Once the obstacle is gone, the next round repairs it.
    run(&mut psql, "DROP FUNCTION vitral_ext_coarse(text, text)").await;
    wait_counter!(ExtWatchdogRepairs, "ext_watchdog_repairs", |n| n > repairs);
    assert_eq!(enabled_triggers(pool).await, 5);
    server.shutdown().await;
}

#[tokio::test]
async fn a_role_that_can_create_in_the_schema_is_reported_and_nothing_stops() {
    let _one = ONE_AT_A_TIME.lock().await;
    let server = start("orders", 1).await;
    let pool = server.pool();
    let c = WsClient::connect(&server.url).await.unwrap();
    subscribe_orders(&c, "s").await;
    let mut psql = raw(&server).await;
    let schema = format!("\"{}\"", server.schema());
    let role = format!("\"ext_wd_{}\"", server.schema());
    let (repairs, failures) = (
        counter(Counter::ExtWatchdogRepairs),
        counter(Counter::ExtWatchdogFailures),
    );
    assert_eq!(counter(Counter::ExtSchemaCreateExposed), 0);

    run(
        &mut psql,
        &format!(
            "CREATE ROLE {role} NOLOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE; \
             GRANT CREATE ON SCHEMA {schema} TO {role}"
        ),
    )
    .await;
    wait_counter!(ExtSchemaCreateExposed, "ext_schema_create_exposed", |n| n == 1);

    // Reported only: the engine neither stops nor takes the privilege back, and the capture works.
    run(&mut psql, &doc_sql("o1")).await;
    wait_ids(&c, "s", &["o1"]).await;
    let held: bool = sqlx::query_scalar(&format!(
        "SELECT has_schema_privilege('ext_wd_{}', '{}', 'CREATE')",
        server.schema(),
        server.schema()
    ))
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(held, "the engine does not revoke");
    assert_eq!(counter(Counter::ExtWatchdogRepairs), repairs);
    assert_eq!(counter(Counter::ExtWatchdogFailures), failures);
    assert_eq!(enabled_triggers(pool).await, 5);

    run(
        &mut psql,
        &format!("REVOKE CREATE ON SCHEMA {schema} FROM {role}; DROP ROLE {role}"),
    )
    .await;
    wait_counter!(ExtSchemaCreateExposed, "ext_schema_create_exposed", |n| n == 0);
    server.shutdown().await;
}

#[tokio::test]
async fn interval_zero_starts_no_watchdog() {
    let _one = ONE_AT_A_TIME.lock().await;
    let server = start("orders", 0).await;
    let pool = server.pool();
    let mut psql = raw(&server).await;
    let (checks, repairs) = (
        counter(Counter::ExtWatchdogChecks),
        counter(Counter::ExtWatchdogRepairs),
    );
    run(&mut psql, "ALTER TABLE documents DISABLE TRIGGER vitral_ext_ins").await;
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(enabled_triggers(pool).await, 4, "nobody put it back");
    assert_eq!(counter(Counter::ExtWatchdogChecks), checks);
    assert_eq!(counter(Counter::ExtWatchdogRepairs), repairs);
    server.shutdown().await;
}
