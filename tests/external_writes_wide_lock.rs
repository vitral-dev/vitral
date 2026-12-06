//! The limit on how often an external writer can take the exclusive scope lock
//! (`VITRAL_EXT_WIDE_LOCK_MIN_MS`, `src/extwrites.rs`): a COMMIT that is table-wide first takes a
//! gate of its own, waits out the rest of the interval without any scope lock, then takes the
//! scope lock as before. Engine commits never take the gate. Advisory locks span the whole
//! database and these tests hold them by hand, so this file is its own binary and its tests take
//! one lock.
use std::time::Duration;

use serde_json::json;
use sqlx::{Connection, PgConnection, PgPool};
use vitral::extwrites::{self, Config};
use vitral::harness::{self, TestServer, WsClient};
use vitral::metrics::{Counter, counter};

const WAIT: Duration = Duration::from_secs(20);

/// One test at a time: the scope lock, the gate and the gauges are shared by the process.
static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn dir() -> std::path::PathBuf {
    harness::fixtures_dir().join("external")
}

fn config(min_ms: u64) -> Config {
    let mut cfg = Config::parse("orders").unwrap();
    cfg.global_min_secs = 0;
    cfg.wide_lock_min_ms = min_ms;
    cfg
}

async fn start(min_ms: u64) -> TestServer {
    TestServer::start_ext(&dir(), config(min_ms)).await.unwrap()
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
    // `Executor::execute` on the text sends it as one simple query, and (unlike `raw_sql`) gives a
    // future that is `Send` for the spawned writers below.
    sqlx::Executor::execute(&mut *conn, sql)
        .await
        .unwrap_or_else(|err| panic!("{err} in: {sql}"));
}

async fn pid(conn: &mut PgConnection) -> i32 {
    sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(conn)
        .await
        .unwrap()
}

/// A row whose `data.tenantId` agrees with its tenant: a row-level change.
fn row_sql(id: &str, tenant: &str) -> String {
    format!(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) VALUES \
         ('orders', '{id}', '{tenant}', '{{\"id\":\"{id}\",\"tenantId\":\"{tenant}\"}}', 1)"
    )
}

/// A row whose tenant column and `data.tenantId` disagree: the commit goes table-wide.
fn wide_sql(id: &str) -> String {
    format!(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) VALUES \
         ('orders', '{id}', 'A', '{{\"id\":\"{id}\",\"tenantId\":\"B\"}}', 1)"
    )
}

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

/// The `at` of the table-wide external commits, oldest first, in milliseconds since the epoch.
async fn wide_times(pool: &PgPool) -> Vec<i64> {
    sqlx::query_scalar(
        "SELECT (extract(epoch FROM at) * 1000)::bigint FROM commits \
         WHERE wide AND origin IN ('ext', 'ext-hint', 'ext-notify') ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// How many flushes waited for the limit, as the database counts them.
async fn throttled(pool: &PgPool) -> i64 {
    count(
        pool,
        "SELECT CASE WHEN is_called THEN last_value ELSE 0 END FROM ext_wide_throttled",
    )
    .await
}

/// Holds the gate of this server's schema until the transaction ends.
async fn hold_gate(server: &TestServer) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = server.pool().begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(58238, hashtext($1))")
        .bind(server.schema())
        .execute(&mut *tx)
        .await
        .unwrap();
    tx
}

async fn engine_put(c: &WsClient, id: &str) {
    let done = c
        .mutate(id, "put", json!({"table": "orders", "id": id, "tenantId": "A", "n": 1}))
        .await
        .unwrap();
    assert_eq!(done["type"], "mutation_ok", "{done}");
}

/// `Type/Event` the backend `pid` waits on, or an empty string.
async fn waiting_on(pool: &PgPool, pid: i32) -> String {
    sqlx::query_scalar(
        "SELECT coalesce(wait_event_type, '') || '/' || coalesce(wait_event, '') \
         FROM pg_stat_activity WHERE pid = $1",
    )
    .bind(pid)
    .fetch_optional(pool)
    .await
    .unwrap()
    .unwrap_or_default()
}

async fn wait_for(pool: &PgPool, pid: i32, what: &str) {
    let deadline = tokio::time::Instant::now() + WAIT;
    while waiting_on(pool, pid).await != what {
        assert!(
            tokio::time::Instant::now() < deadline,
            "backend {pid} never waited on {what}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Runs `sql` on a session of its own in the background, after reading its backend pid.
async fn spawn_commit(
    server: &TestServer,
    sql: String,
) -> (i32, tokio::task::JoinHandle<PgConnection>) {
    let mut conn = raw(server).await;
    let pid = pid(&mut conn).await;
    let task = tokio::spawn(async move {
        run(&mut conn, &sql).await;
        conn
    });
    (pid, task)
}

#[tokio::test]
async fn only_table_wide_external_commits_wait_for_the_gate() {
    let _one = ONE_AT_A_TIME.lock().await;
    let server = start(60_000).await;
    let c = WsClient::connect(&server.url).await.unwrap();
    engine_put(&c, "warm").await;
    let gate = hold_gate(&server).await;

    // A row-level external commit and an engine commit never take the gate.
    let mut psql = raw(&server).await;
    tokio::time::timeout(WAIT, run(&mut psql, &row_sql("r1", "A")))
        .await
        .expect("a row-level external commit does not wait for the gate");
    tokio::time::timeout(WAIT, engine_put(&c, "e1"))
        .await
        .expect("an engine commit does not wait for the gate");

    // A table-wide one waits, and while it does it holds no scope lock: the engine goes on.
    let (wide_pid, wide) = spawn_commit(&server, wide_sql("w1")).await;
    wait_for(server.pool(), wide_pid, "Lock/advisory").await;
    assert!(!wide.is_finished());
    tokio::time::timeout(WAIT, engine_put(&c, "e2"))
        .await
        .expect("an engine commit does not wait behind a writer that waits for the gate");
    tokio::time::timeout(WAIT, run(&mut psql, &row_sql("r2", "B")))
        .await
        .expect("nor does a row-level external commit");
    assert!(!wide.is_finished());

    gate.commit().await.unwrap();
    tokio::time::timeout(WAIT, wide).await.unwrap().unwrap();
    assert_eq!(wide_times(server.pool()).await.len(), 1);
    // The first one after a quiet period is not slowed.
    assert_eq!(throttled(server.pool()).await, 0);
    server.shutdown().await;
}

#[tokio::test]
async fn the_hint_function_table_wide_goes_through_the_gate() {
    let _one = ONE_AT_A_TIME.lock().await;
    const GAP_MS: i64 = 1_500;
    let server = start(GAP_MS as u64).await;
    let gate = hold_gate(&server).await;
    let mut psql = raw(&server).await;

    // A hint for one tenant is row-level: no gate.
    tokio::time::timeout(
        WAIT,
        run(&mut psql, "BEGIN; SELECT vitral_ext_hint('orders', 'A'); COMMIT"),
    )
    .await
    .expect("a tenant hint does not wait for the gate");

    // A hint for the whole table is table-wide.
    let (hint_pid, hint) = spawn_commit(
        &server,
        "BEGIN; SELECT vitral_ext_hint('orders'); COMMIT".to_string(),
    )
    .await;
    wait_for(server.pool(), hint_pid, "Lock/advisory").await;
    assert!(!hint.is_finished());
    gate.commit().await.unwrap();
    tokio::time::timeout(WAIT, hint).await.unwrap().unwrap();
    assert_eq!(wide_times(server.pool()).await.len(), 1);

    // And the next one is spaced like any other.
    tokio::time::timeout(
        WAIT,
        run(&mut psql, "BEGIN; SELECT vitral_ext_hint('orders'); COMMIT"),
    )
    .await
    .unwrap();
    let times = wide_times(server.pool()).await;
    assert_eq!(times.len(), 2);
    assert_eq!(throttled(server.pool()).await, 1);
    assert!(times[1] - times[0] >= GAP_MS - 100, "{} ms apart", times[1] - times[0]);
    server.shutdown().await;
}

#[tokio::test]
async fn two_table_wide_commits_are_spaced_and_the_engine_is_not_blocked_meanwhile() {
    let _one = ONE_AT_A_TIME.lock().await;
    const GAP_MS: i64 = 4_000;
    let server = start(GAP_MS as u64).await;
    let c = WsClient::connect(&server.url).await.unwrap();
    engine_put(&c, "warm").await;
    let mut psql = raw(&server).await;

    run(&mut psql, &wide_sql("w1")).await;
    let (pid, second) = spawn_commit(&server, wide_sql("w2")).await;
    // The second one is in the sleep that waits out the rest of the interval...
    wait_for(server.pool(), pid, "Timeout/PgSleep").await;
    // ...which holds no scope lock: engine commits and row-level external ones complete.
    for i in 0..5 {
        let id = format!("e{i}");
        let put = engine_put(&c, &id);
        tokio::time::timeout(Duration::from_millis(GAP_MS as u64 / 2), put)
            .await
            .expect("an engine commit completed during the sleep");
    }
    tokio::time::timeout(
        Duration::from_millis(GAP_MS as u64 / 2),
        run(&mut psql, &row_sql("r1", "A")),
    )
    .await
    .expect("a row-level external commit completed during the sleep");
    assert!(!second.is_finished(), "the sleep ended before the engine commits did");

    tokio::time::timeout(WAIT, second).await.unwrap().unwrap();
    let times = wide_times(server.pool()).await;
    assert_eq!(times.len(), 2);
    // The scope lock was taken at least the interval after the previous one (a little less is
    // allowed for the time between the recorded moment and the row's own timestamp).
    assert!(
        times[1] - times[0] >= GAP_MS - 100,
        "table-wide commits {} ms apart",
        times[1] - times[0]
    );
    assert_eq!(throttled(server.pool()).await, 1);
    server.shutdown().await;
}

#[tokio::test]
async fn zero_turns_the_limit_off() {
    let _one = ONE_AT_A_TIME.lock().await;
    let server = start(0).await;
    let gate = hold_gate(&server).await;
    let mut psql = raw(&server).await;
    // The gate is not taken at all.
    for i in 0..4 {
        tokio::time::timeout(WAIT, run(&mut psql, &wide_sql(&format!("w{i}"))))
            .await
            .expect("with the limit off a table-wide commit does not wait for the gate");
    }
    gate.commit().await.unwrap();
    assert_eq!(wide_times(server.pool()).await.len(), 4);
    assert_eq!(throttled(server.pool()).await, 0);
    let called: bool = sqlx::query_scalar("SELECT is_called FROM ext_wide_last")
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert!(!called, "nothing is recorded when the limit is off");
    server.shutdown().await;
}

#[tokio::test]
async fn a_transaction_that_already_holds_the_scope_lock_does_not_ask_for_the_gate() {
    let _one = ONE_AT_A_TIME.lock().await;
    let server = start(3_000).await;
    let mut psql = raw(&server).await;
    run(&mut psql, &wide_sql("w0")).await;
    // The next table-wide commit sleeps with the gate held, a long way from the scope lock.
    let (pid, sleeper) = spawn_commit(&server, wide_sql("w1")).await;
    wait_for(server.pool(), pid, "Timeout/PgSleep").await;

    // This transaction flushes a row-level change first (shared scope lock, kept to the end), then
    // widens. Waiting for the gate here would invert the order: the sleeper, which holds the
    // gate, would then wait for the exclusive scope lock behind this one's shared lock, and the
    // two would deadlock. It goes straight on to the scope lock.
    let mut other = raw(&server).await;
    tokio::time::timeout(
        WAIT,
        run(
            &mut other,
            &format!(
                "BEGIN; SET CONSTRAINTS ALL IMMEDIATE; {}; {}; COMMIT",
                row_sql("i1", "A"),
                wide_sql("i2")
            ),
        ),
    )
    .await
    .expect("a transaction that widens after a flush is not held up by the gate");
    tokio::time::timeout(WAIT, sleeper).await.unwrap().unwrap();
    assert_eq!(wide_times(server.pool()).await.len(), 3);
    server.shutdown().await;
}

#[tokio::test]
async fn writers_of_every_kind_do_not_deadlock() {
    let _one = ONE_AT_A_TIME.lock().await;
    let server = start(25).await;
    let mut tasks = Vec::new();
    for w in 0..3 {
        let mut conn = raw(&server).await;
        tasks.push(tokio::spawn(async move {
            for round in 0..6 {
                run(&mut conn, &wide_sql(&format!("w{w}-{round}"))).await;
            }
        }));
    }
    for (t, tenant) in ["A", "B", "C", "A"].into_iter().enumerate() {
        let mut conn = raw(&server).await;
        tasks.push(tokio::spawn(async move {
            for round in 0..15 {
                // Two rows of one transaction: the tenant locks of the flush, in key order.
                run(
                    &mut conn,
                    &format!(
                        "BEGIN; {}; {}; COMMIT",
                        row_sql(&format!("t{t}-{round}"), tenant),
                        row_sql(&format!("u{t}-{round}"), "C")
                    ),
                )
                .await;
            }
        }));
    }
    let c = WsClient::connect(&server.url).await.unwrap();
    for i in 0..15 {
        engine_put(&c, &format!("e{i}")).await;
    }
    for task in tasks {
        tokio::time::timeout(Duration::from_secs(60), task)
            .await
            .expect("a writer is stuck")
            .expect("a writer failed");
    }
    assert_eq!(wide_times(server.pool()).await.len(), 18);
    server.shutdown().await;
}

#[tokio::test]
async fn an_install_without_the_state_is_upgraded_and_watched() {
    let _one = ONE_AT_A_TIME.lock().await;
    let cfg = config(1_000);
    let mut server = TestServer::start_ext(&dir(), cfg.clone()).await.unwrap();
    let healthy = extwrites::capture_state(server.pool(), &cfg).await.unwrap();
    assert!(healthy.problems.is_empty() && healthy.missing_functions.is_empty(), "{healthy:?}");

    // An install made before the limit existed: no sequences, and a fingerprint that is not ours.
    sqlx::raw_sql(
        "DROP SEQUENCE ext_wide_last, ext_wide_throttled; \
         UPDATE schema_state SET hash = 'before-the-limit' WHERE name = 'ext_capture'",
    )
    .execute(server.pool())
    .await
    .unwrap();
    let broken = extwrites::capture_state(server.pool(), &cfg).await.unwrap();
    assert!(
        broken.missing_functions.iter().any(|l| l.contains("ext_wide_last")),
        "the watchdog sees the missing state: {broken:?}"
    );
    server.restart_ext(&dir(), cfg.clone()).await.unwrap();
    let fixed = extwrites::capture_state(server.pool(), &cfg).await.unwrap();
    assert!(fixed.problems.is_empty() && fixed.missing_functions.is_empty(), "{fixed:?}");

    // The same fingerprint with the sequences gone is repaired too (the watchdog's reinstall).
    sqlx::raw_sql("DROP SEQUENCE ext_wide_last, ext_wide_throttled")
        .execute(server.pool())
        .await
        .unwrap();
    assert!(extwrites::repair(server.pool(), &cfg).await.unwrap());
    let mut psql = raw(&server).await;
    run(&mut psql, &wide_sql("after-upgrade")).await;
    assert_eq!(wide_times(server.pool()).await.len(), 1);
    server.shutdown().await;
}

#[tokio::test]
async fn the_watchdog_reports_the_flushes_that_waited_and_who_holds_the_lock() {
    let _one = ONE_AT_A_TIME.lock().await;
    let mut cfg = config(300);
    cfg.watchdog_secs = 1;
    let server = TestServer::start_ext(&dir(), cfg).await.unwrap();
    let mut psql = raw(&server).await;
    run(&mut psql, &wide_sql("w1")).await;
    run(&mut psql, &wide_sql("w2")).await;
    assert_eq!(throttled(server.pool()).await, 1);
    // A round copies the database's count into the gauge.
    let deadline = tokio::time::Instant::now() + WAIT;
    while counter(Counter::ExtWideThrottled) != 1 {
        assert!(tokio::time::Instant::now() < deadline, "the gauge was never set");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // A writer that keeps the scope lock after its flush (`SET CONSTRAINTS ALL IMMEDIATE`, then
    // stays in the transaction) is found; the engine's own sessions are not. Nothing is cancelled.
    let mut holder = raw(&server).await;
    let holder_pid = pid(&mut holder).await;
    run(&mut holder, &format!("BEGIN; SET CONSTRAINTS ALL IMMEDIATE; {}", wide_sql("held"))).await;
    let found = extwrites::wide_lock_holders(server.pool(), 0).await.unwrap();
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].pid, holder_pid);
    assert_eq!(found[0].application_name, "psql");
    assert!(
        extwrites::wide_lock_holders(server.pool(), 3_600).await.unwrap().is_empty(),
        "a transaction younger than the threshold is not reported"
    );
    run(&mut holder, "COMMIT").await;
    assert!(extwrites::wide_lock_holders(server.pool(), 0).await.unwrap().is_empty());

    // The engine's own exclusive holders (a table-wide mutation, the hint route) are left out.
    let mut engine = {
        let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
        let opts = vitral::db::options_for(&url, server.schema())
            .unwrap()
            .application_name("vitral-engine-test");
        PgConnection::connect_with(&opts).await.unwrap()
    };
    run(&mut engine, "BEGIN; SELECT pg_advisory_xact_lock(58234, 0)").await;
    assert!(extwrites::wide_lock_holders(server.pool(), 0).await.unwrap().is_empty());
    run(&mut engine, "COMMIT").await;
    server.shutdown().await;
}
