//! The limit on how often an external writer can take the exclusive scope lock
//! (`VITRAL_EXT_WIDE_LOCK_MIN_MS`, `src/extwrites.rs`): a COMMIT that is table-wide first takes a
//! gate of its own, waits out the rest of the interval without any scope lock, then takes the
//! scope lock as before. Engine commits never take the gate. Advisory locks span the whole
//! database and these tests hold them by hand, so this file is its own binary and its tests take
//! one lock.
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use sqlx::{Connection, PgConnection, PgPool};
use vitral::clock::ManualClock;
use vitral::extwrites::{self, Config};
use vitral::harness::{self, TestServer, WsClient};
use vitral::metrics::{self, Counter, counter};

const WAIT: Duration = Duration::from_secs(20);

/// The interval of the watchdog, on the test's clock.
const EVERY: Duration = Duration::from_secs(1);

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

/// With the watchdog on, checking every [`EVERY`] of the clock returned with the server.
async fn start_watched(mut cfg: Config) -> (TestServer, Arc<ManualClock>) {
    cfg.watchdog_secs = EVERY.as_secs();
    let clock = Arc::new(ManualClock::new());
    let server = TestServer::start_clock(&dir(), Some(cfg), clock.clone()).await.unwrap();
    (server, clock)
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

type Outcome = Result<sqlx::postgres::PgQueryResult, sqlx::Error>;

/// The same, for a statement that is expected to be cancelled: what the session returns is the
/// outcome, not a panic.
async fn spawn_cancellable(server: &TestServer, sql: String) -> (i32, tokio::task::JoinHandle<Outcome>) {
    let mut conn = raw(server).await;
    let pid = pid(&mut conn).await;
    let task = tokio::spawn(async move { sqlx::Executor::execute(&mut conn, sql.as_str()).await });
    (pid, task)
}

/// Ends the wait of backend `pid` by cancelling its statement, which then fails with 57014.
async fn cancel(server: &TestServer, pid: i32, task: tokio::task::JoinHandle<Outcome>) {
    let cancelled: bool = sqlx::query_scalar("SELECT pg_cancel_backend($1)")
        .bind(pid)
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert!(cancelled);
    let err = tokio::time::timeout(WAIT, task)
        .await
        .unwrap()
        .unwrap()
        .expect_err("the cancelled statement fails");
    assert_eq!(err.as_database_error().and_then(|e| e.code()).as_deref(), Some("57014"));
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
    // A minute: far longer than the test, so what each commit does does not depend on the clock.
    let server = start(60_000).await;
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

    // And the next one is spaced like any other: it sleeps for the rest of the interval (it is
    // counted before it does), and is cancelled there.
    let (second_pid, second) = spawn_cancellable(
        &server,
        "BEGIN; SELECT vitral_ext_hint('orders'); COMMIT".to_string(),
    )
    .await;
    wait_for(server.pool(), second_pid, "Timeout/PgSleep").await;
    assert_eq!(throttled(server.pool()).await, 1);
    cancel(&server, second_pid, second).await;
    assert_eq!(wide_times(server.pool()).await.len(), 1, "the cancelled COMMIT recorded nothing");
    server.shutdown().await;
}

/// The key property, without a race against the clock: the interval is far longer than the test,
/// the second commit is in its sleep for all of it (checked after every step), and the sleep is
/// ended by cancelling it, not by waiting it out.
#[tokio::test]
async fn the_engine_is_not_blocked_while_a_table_wide_commit_sleeps() {
    let _one = ONE_AT_A_TIME.lock().await;
    let server = start(60_000).await;
    let c = WsClient::connect(&server.url).await.unwrap();
    engine_put(&c, "warm").await;
    let mut psql = raw(&server).await;

    run(&mut psql, &wide_sql("w1")).await;
    let mut sleeper = raw(&server).await;
    let sleeper_pid = pid(&mut sleeper).await;
    let sql = wide_sql("w2");
    let second = tokio::spawn(async move { sqlx::Executor::execute(&mut sleeper, sql.as_str()).await });
    // The second one is in the sleep that waits out the rest of the interval...
    wait_for(server.pool(), sleeper_pid, "Timeout/PgSleep").await;
    // ...which holds no scope lock: engine commits and row-level external ones complete, and the
    // sleeper is still asleep after each of them.
    for i in 0..5 {
        tokio::time::timeout(WAIT, engine_put(&c, &format!("e{i}")))
            .await
            .expect("an engine commit completed during the sleep");
        assert_eq!(waiting_on(server.pool(), sleeper_pid).await, "Timeout/PgSleep");
    }
    tokio::time::timeout(WAIT, run(&mut psql, &row_sql("r1", "A")))
        .await
        .expect("a row-level external commit completed during the sleep");
    assert_eq!(waiting_on(server.pool(), sleeper_pid).await, "Timeout/PgSleep");
    assert!(!second.is_finished());

    let cancelled: bool = sqlx::query_scalar("SELECT pg_cancel_backend($1)")
        .bind(sleeper_pid)
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert!(cancelled);
    let err = tokio::time::timeout(WAIT, second)
        .await
        .unwrap()
        .unwrap()
        .expect_err("the cancelled commit fails");
    assert_eq!(err.as_database_error().and_then(|e| e.code()).as_deref(), Some("57014"));
    // The cancelled COMMIT recorded nothing; it did count as having waited.
    assert_eq!(wide_times(server.pool()).await.len(), 1);
    assert_eq!(throttled(server.pool()).await, 1);
    server.shutdown().await;
}

/// The spacing itself, with a short interval: the only test that has to wait one out. It measures
/// the gap between the commits instead of counting exactly which of them waited.
#[tokio::test]
async fn table_wide_commits_are_spaced_by_the_interval() {
    let _one = ONE_AT_A_TIME.lock().await;
    const GAP_MS: i64 = 700;
    let server = start(GAP_MS as u64).await;
    let mut psql = raw(&server).await;
    for i in 0..3 {
        run(&mut psql, &wide_sql(&format!("w{i}"))).await;
    }
    let times = wide_times(server.pool()).await;
    assert_eq!(times.len(), 3);
    // The scope lock was taken at least the interval after the previous one (a little less is
    // allowed for the time between the recorded moment and the row's own timestamp).
    for pair in times.windows(2) {
        assert!(pair[1] - pair[0] >= GAP_MS - 100, "table-wide commits {} ms apart", pair[1] - pair[0]);
    }
    // The first one after a quiet period was not delayed; the others normally were. Whether a
    // later one found its interval already over depends on the machine, so only that some waited
    // is asserted (the gaps above are what the limit promises).
    let waited = throttled(server.pool()).await;
    assert!((1..=2).contains(&waited), "{waited} commits waited");
    server.shutdown().await;
}

/// `TRUNCATE` holds `ACCESS EXCLUSIVE` on `documents` until it ends, so its COMMIT must not sleep:
/// every engine read and write of `documents` would wait for it. The same for a writer that locks
/// the table in a mode that blocks the engine's writes.
#[tokio::test]
async fn a_commit_that_holds_a_lock_on_documents_that_blocks_the_engine_does_not_sleep() {
    let _one = ONE_AT_A_TIME.lock().await;
    let server = start(60_000).await;
    let c = WsClient::connect(&server.url).await.unwrap();
    engine_put(&c, "warm").await;
    let mut psql = raw(&server).await;
    // The interval has just started.
    run(&mut psql, &wide_sql("w1")).await;
    assert_eq!(throttled(server.pool()).await, 0);

    // TRUNCATE is a global change, so its COMMIT goes through the limit. It takes its lock first
    // and commits in a statement of its own. The interval is a minute and the COMMIT is given far
    // less: had it slept, the timeout would fail the test.
    run(&mut psql, "BEGIN; TRUNCATE documents").await;
    let started = std::time::Instant::now();
    let commit = tokio::spawn(async move {
        run(&mut psql, "COMMIT").await;
        psql
    });
    tokio::time::timeout(WAIT, commit)
        .await
        .expect("the COMMIT of a TRUNCATE does not sleep out the interval")
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(30), "{:?}", started.elapsed());
    assert_eq!(throttled(server.pool()).await, 0, "it did not wait for its turn");
    tokio::time::timeout(WAIT, engine_put(&c, "after-truncate"))
        .await
        .expect("an engine commit completes after the TRUNCATE");
    // It took the scope lock and recorded the time like any table-wide commit.
    assert_eq!(wide_times(server.pool()).await.len(), 2);

    // A SHARE lock on `documents` blocks the engine's writes the same way.
    let mut locker = raw(&server).await;
    tokio::time::timeout(
        WAIT,
        run(&mut locker, &format!("BEGIN; LOCK TABLE documents IN SHARE MODE; {}; COMMIT", wide_sql("w2"))),
    )
    .await
    .expect("nor does the COMMIT of a writer that holds a SHARE lock on documents");
    assert_eq!(throttled(server.pool()).await, 0);
    assert_eq!(wide_times(server.pool()).await.len(), 3);
    server.shutdown().await;
}

/// The gate is skipped for exactly what the lock table says: a transaction that holds the scope
/// lock does not ask for it. A setting a session can set to anything does not count.
#[tokio::test]
async fn only_holding_the_scope_lock_skips_the_gate_not_a_setting() {
    let _one = ONE_AT_A_TIME.lock().await;
    let server = start(60_000).await;
    let gate = hold_gate(&server).await;

    // The setting the earlier versions trusted (`vitral.ext_scope` = this transaction's id).
    let mut faker = raw(&server).await;
    let faker_pid = pid(&mut faker).await;
    let sql = format!(
        "BEGIN; SELECT set_config('vitral.ext_scope', pg_current_xact_id()::text, true); {}; COMMIT",
        wide_sql("faked")
    );
    let faked = tokio::spawn(async move { sqlx::Executor::execute(&mut faker, sql.as_str()).await });
    wait_for(server.pool(), faker_pid, "Lock/advisory").await;
    assert!(!faked.is_finished(), "a setting must not skip the gate");

    // Holding the exclusive scope lock does skip it (the gate is still held by the test).
    let mut holder = raw(&server).await;
    tokio::time::timeout(
        WAIT,
        run(
            &mut holder,
            &format!("BEGIN; SELECT pg_advisory_xact_lock(58234, 0); {}; COMMIT", wide_sql("held")),
        ),
    )
    .await
    .expect("a transaction that holds the scope lock does not ask for the gate");

    // The faker gets the gate when it is let go, and then sleeps (the holder has just taken the
    // scope lock and the interval is a minute). It is cancelled there.
    gate.commit().await.unwrap();
    wait_for(server.pool(), faker_pid, "Timeout/PgSleep").await;
    sqlx::query("SELECT pg_cancel_backend($1)")
        .bind(faker_pid)
        .execute(server.pool())
        .await
        .unwrap();
    tokio::time::timeout(WAIT, faked).await.unwrap().unwrap().expect_err("cancelled");
    assert_eq!(wide_times(server.pool()).await.len(), 1);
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

/// Table-wide writers, multi-tenant row-level writers and engine commits, all at once with a short
/// interval, run to completion: the order gate, scope lock, tenant locks holds for the writers that
/// commit in a statement of their own. It does not cover what the documentation lists as the
/// remaining deadlock class (row-lock cycles between writers that touch the same rows, an engine
/// commit of a whole table, the admin route, `SET CONSTRAINTS ALL IMMEDIATE`, `TRUNCATE`).
#[tokio::test]
async fn table_wide_and_tenant_writers_and_engine_commits_all_complete() {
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
    // A minute, so which commit waits does not depend on the clock: the second one sleeps (it is
    // counted before it does) and is cancelled there.
    let (server, clock) = start_watched(config(60_000)).await;
    let mut psql = raw(&server).await;
    run(&mut psql, &wide_sql("w1")).await;
    let (sleeper_pid, sleeper) = spawn_cancellable(&server, wide_sql("w2")).await;
    wait_for(server.pool(), sleeper_pid, "Timeout/PgSleep").await;
    cancel(&server, sleeper_pid, sleeper).await;
    assert_eq!(throttled(server.pool()).await, 1);
    // A round copies the database's count into the gauge. The gauge is the process's and an earlier
    // test may have left a 1 in it: put in a value that only a round of this server can replace.
    metrics::set(Counter::ExtWideThrottled, u64::MAX);
    let deadline = tokio::time::Instant::now() + WAIT;
    while counter(Counter::ExtWideThrottled) != 1 {
        assert!(tokio::time::Instant::now() < deadline, "the gauge was never set");
        harness::turn(&clock, EVERY).await;
    }

    // A writer that keeps the scope lock after its flush (`SET CONSTRAINTS ALL IMMEDIATE`, then
    // stays in the transaction) is found; the engine's own sessions are not. Nothing is cancelled.
    // It takes the scope lock first, as the documented workaround does: the interval is a minute,
    // and a transaction that holds the lock does not wait for it.
    let mut holder = raw(&server).await;
    let holder_pid = pid(&mut holder).await;
    run(
        &mut holder,
        &format!(
            "BEGIN; SELECT pg_advisory_xact_lock(58234, 0); SET CONSTRAINTS ALL IMMEDIATE; {}",
            wide_sql("held")
        ),
    )
    .await;
    let found = extwrites::wide_lock_holders(server.pool(), 0).await.unwrap();
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].pid, Some(holder_pid));
    assert_eq!(found[0].gid, None);
    assert_eq!(found[0].application_name, "psql");
    assert!(!found[0].shared && found[0].started_micros > 0, "{found:?}");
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

/// A writer that holds the *shared* scope lock for long (row-level flushes under `SET CONSTRAINTS
/// ALL IMMEDIATE`, then idle in its transaction) stops every engine commit as soon as a table-wide
/// flush, or an engine commit of a whole table, waits for the exclusive lock: Postgres queues the
/// later shared requests behind that one. It is reported then, and not before.
#[tokio::test]
async fn a_long_shared_hold_is_reported_only_while_an_exclusive_request_waits() {
    let _one = ONE_AT_A_TIME.lock().await;
    let server = start(0).await;
    let mut holder = raw(&server).await;
    let holder_pid = pid(&mut holder).await;
    run(
        &mut holder,
        &format!("BEGIN; SET CONSTRAINTS ALL IMMEDIATE; {}", row_sql("r1", "A")),
    )
    .await;
    // How row-level writers work: they hold the shared lock until they end, and nobody is hurt.
    assert!(extwrites::wide_lock_holders(server.pool(), 0).await.unwrap().is_empty());

    // The engine's own sessions are the engine's business, as for the exclusive lock. (This one
    // must hold its lock before the request below: a later shared request queues behind it.)
    let mut engine = {
        let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
        let opts = vitral::db::options_for(&url, server.schema())
            .unwrap()
            .application_name("vitral-engine-test");
        PgConnection::connect_with(&opts).await.unwrap()
    };
    run(&mut engine, "BEGIN; SELECT pg_advisory_xact_lock_shared(58234, 0)").await;

    // A table-wide flush (the limit is off here) waits for the exclusive lock behind them.
    let (waiter_pid, waiter) = spawn_cancellable(&server, wide_sql("w1")).await;
    wait_for(server.pool(), waiter_pid, "Lock/advisory").await;
    let found = extwrites::wide_lock_holders(server.pool(), 0).await.unwrap();
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].pid, Some(holder_pid));
    assert!(found[0].shared, "{found:?}");
    assert!(found[0].held().contains("shared scope lock"), "{}", found[0].held());
    assert!(
        extwrites::wide_lock_holders(server.pool(), 3_600).await.unwrap().is_empty(),
        "a transaction younger than the threshold is not reported"
    );

    cancel(&server, waiter_pid, waiter).await;
    run(&mut engine, "COMMIT").await;
    assert!(
        extwrites::wide_lock_holders(server.pool(), 0).await.unwrap().is_empty(),
        "nobody waits any more"
    );
    run(&mut holder, "ROLLBACK").await;
    server.shutdown().await;
}

/// End to end, through the watchdog's own rounds: the gauge counts a hold that is over the
/// threshold (`Config::wide_lock_long_secs`, 0 here so that no test waits for 30 seconds) and goes
/// back to 0 when it ends. The two reads of a round do not hide each other: here the counter of
/// the limit cannot be read at all (its sequence was replaced by a table), and the hold is still
/// found.
#[tokio::test]
async fn the_gauge_of_long_holds_rises_and_falls_even_when_the_counter_cannot_be_read() {
    let _one = ONE_AT_A_TIME.lock().await;
    let mut cfg = config(1_000);
    cfg.wide_lock_long_secs = 0;
    let (server, clock) = start_watched(cfg).await;
    let mut psql = raw(&server).await;
    // The sequence exists as far as the watchdog's check of the install goes (a relation of that
    // name), but `SELECT is_called, last_value` on it fails.
    run(&mut psql, "DROP SEQUENCE ext_wide_throttled; CREATE TABLE ext_wide_throttled (x integer)").await;

    // The gauges belong to the process, and an earlier test may have left a value in them: put in
    // one that only a round of this server replaces.
    metrics::set(Counter::ExtWideLockLongHolds, u64::MAX);
    let errors = counter(Counter::ExtWatchdogCheckErrors);
    let clock = &clock;
    let until = |what: &'static str, want: u64| async move {
        let deadline = tokio::time::Instant::now() + WAIT;
        while counter(Counter::ExtWideLockLongHolds) != want {
            assert!(tokio::time::Instant::now() < deadline, "{what}: the gauge never got to {want}");
            harness::turn(clock, EVERY).await;
        }
    };
    until("no holder", 0).await;
    assert!(counter(Counter::ExtWatchdogCheckErrors) > errors, "the counter read failed");

    run(&mut psql, "BEGIN; SELECT pg_advisory_xact_lock(58234, 0)").await;
    until("a holder", 1).await;
    run(&mut psql, "COMMIT").await;
    until("the hold is over", 0).await;

    // The same for the shared lock with a request for the exclusive one waiting.
    run(&mut psql, "BEGIN; SELECT pg_advisory_xact_lock_shared(58234, 0)").await;
    let (waiter_pid, waiter) =
        spawn_cancellable(&server, "BEGIN; SELECT pg_advisory_xact_lock(58234, 0); COMMIT".to_string()).await;
    wait_for(server.pool(), waiter_pid, "Lock/advisory").await;
    until("a shared holder with a waiter", 1).await;
    cancel(&server, waiter_pid, waiter).await;
    until("nobody waits", 0).await;
    run(&mut psql, "ROLLBACK").await;
    run(&mut psql, "DROP TABLE ext_wide_throttled").await;
    server.shutdown().await;
}

/// A session as `role` (a login role of the cluster the test made), as psql would open it.
async fn raw_as(server: &TestServer, role: &str) -> PgConnection {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    let opts = vitral::db::options_for(&url, server.schema())
        .unwrap()
        .username(role)
        .password("np")
        .application_name("psql");
    PgConnection::connect_with(&opts).await.unwrap()
}

/// `usename` of a session whose role was dropped is NULL: the check must still run and report it.
#[tokio::test]
async fn a_holder_whose_role_was_dropped_is_still_reported() {
    let _one = ONE_AT_A_TIME.lock().await;
    let server = start(1_000).await;
    let role = format!("ext_wl_gone_{}", server.schema());
    let mut admin = raw(&server).await;
    run(
        &mut admin,
        &format!(
            "DROP ROLE IF EXISTS \"{role}\"; CREATE ROLE \"{role}\" LOGIN NOSUPERUSER PASSWORD 'np'; \
             GRANT EXECUTE ON FUNCTION pg_catalog.pg_advisory_xact_lock(integer, integer) TO \"{role}\""
        ),
    )
    .await;
    let mut holder = raw_as(&server, &role).await;
    let holder_pid = pid(&mut holder).await;
    // A role with no right on `documents` can hold the scope lock directly (the function is open to
    // PUBLIC unless the operator revoked it).
    run(&mut holder, "BEGIN; SELECT pg_advisory_xact_lock(58234, 0)").await;
    run(
        &mut admin,
        &format!(
            "REVOKE EXECUTE ON FUNCTION pg_catalog.pg_advisory_xact_lock(integer, integer) FROM \"{role}\"; \
             DROP ROLE \"{role}\""
        ),
    )
    .await;

    let found = extwrites::wide_lock_holders(server.pool(), 0).await;
    run(&mut holder, "ROLLBACK").await;
    let found = found.expect("a dropped role does not break the check");
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].pid, Some(holder_pid));
    assert_eq!(found[0].role, "");
    server.shutdown().await;
}

/// A prepared transaction keeps the lock after its session is gone, and has no backend: it is found
/// through `pg_prepared_xacts`. Needs `max_prepared_transactions` above 0 on the test database (the
/// Postgres of the CI job and of the compose files is started with it): skipped on one that does
/// not have it, except in CI, where a skip would leave the join on `virtualtransaction` untested.
#[tokio::test]
async fn a_prepared_transaction_that_holds_the_scope_lock_is_found() {
    let _one = ONE_AT_A_TIME.lock().await;
    let server = start(0).await;
    let max: String = sqlx::query_scalar("SHOW max_prepared_transactions")
        .fetch_one(server.pool())
        .await
        .unwrap();
    if max == "0" {
        assert!(
            std::env::var_os("GITHUB_ACTIONS").is_none(),
            "the CI database must start with -c max_prepared_transactions=10"
        );
        eprintln!("skipped: the test database has max_prepared_transactions = 0");
        server.shutdown().await;
        return;
    }
    let gid = format!("vitral_wide_{}", server.schema());
    let mut writer = raw(&server).await;
    run(
        &mut writer,
        &format!(
            "BEGIN; SET CONSTRAINTS ALL IMMEDIATE; {}; PREPARE TRANSACTION '{gid}'",
            wide_sql("prepared")
        ),
    )
    .await;
    let found = extwrites::wide_lock_holders(server.pool(), 0).await;
    let young = extwrites::wide_lock_holders(server.pool(), 3_600).await;
    run(&mut writer, &format!("ROLLBACK PREPARED '{gid}'")).await;

    let found = found.unwrap();
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].gid.as_deref(), Some(gid.as_str()));
    assert_eq!(found[0].pid, None);
    assert!(!found[0].role.is_empty());
    assert!(found[0].describe().contains(&gid), "{}", found[0].describe());
    assert!(young.unwrap().is_empty(), "younger than the threshold");
    assert!(extwrites::wide_lock_holders(server.pool(), 0).await.unwrap().is_empty());
    server.shutdown().await;
}

/// Without `pg_read_all_stats` the check cannot see other roles' sessions and reports nothing, so
/// the watchdog says so once at start-up: that is decided by `sees_all_sessions`.
#[tokio::test]
async fn the_role_that_cannot_see_other_sessions_is_told_apart() {
    let _one = ONE_AT_A_TIME.lock().await;
    let server = start(1_000).await;
    let role = format!("ext_wl_blind_{}", server.schema());
    let mut admin = raw(&server).await;
    run(
        &mut admin,
        &format!("DROP ROLE IF EXISTS \"{role}\"; CREATE ROLE \"{role}\" LOGIN NOSUPERUSER PASSWORD 'np'"),
    )
    .await;
    assert!(
        extwrites::sees_all_sessions(server.pool()).await.unwrap(),
        "the test's role is a superuser"
    );
    let mut blind = raw_as(&server, &role).await;
    let before = extwrites::sees_all_sessions(&mut blind).await;
    run(&mut admin, &format!("GRANT pg_read_all_stats TO \"{role}\"")).await;
    let after = extwrites::sees_all_sessions(&mut blind).await;
    blind.close().await.unwrap();
    run(&mut admin, &format!("DROP ROLE \"{role}\"")).await;
    assert!(!before.unwrap());
    assert!(after.unwrap());
    server.shutdown().await;
}
