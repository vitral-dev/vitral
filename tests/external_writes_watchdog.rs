//! The watchdog of the external-writes capture (`src/extwatchdog.rs`): while the engine runs it
//! finds a trigger that was disabled or dropped, reinstalls the capture and announces the change,
//! leaves alone a fingerprint that another process installed, reports a role that can `CREATE`
//! in the engine's schema, and reports (without repairing) capture objects that another role owns
//! or may call or write. Its counters and the two gauges are process-wide, so this file is
//! its own binary and its tests take one lock.
//! Each test starts its own engine in its own schema with an explicit configuration, and moves the
//! watchdog's clock by hand: a round runs only when the test asks for it.
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use serde_json::{Value, json};
use sqlx::{Connection, PgConnection, PgPool};
use vitral::clock::ManualClock;
use vitral::extwrites::{Config, FAIL_NEXT_PROBE};
use vitral::harness::{self, TestServer, WsClient};
use vitral::metrics::{Counter, counter};

const WAIT: Duration = Duration::from_secs(20);

/// One test at a time: the counters and the gauge belong to the process.
static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn dir() -> std::path::PathBuf {
    harness::fixtures_dir().join("external")
}

/// The interval of the watchdog on the test's clock.
const EVERY: Duration = Duration::from_secs(1);

/// The capture on `spec`, checked every `secs` seconds of the clock returned with the server.
async fn start(spec: &str, secs: u64) -> (TestServer, Arc<ManualClock>) {
    let mut cfg = Config::parse(spec).unwrap();
    cfg.watchdog_secs = secs;
    let clock = Arc::new(ManualClock::new());
    let server = TestServer::start_clock(&dir(), Some(cfg), clock.clone()).await.unwrap();
    (server, clock)
}

/// Runs `n` rounds of the watchdog, each one to its end.
async fn rounds(clock: &ManualClock, n: u64) {
    let checks = counter(Counter::ExtWatchdogChecks);
    for _ in 0..n {
        harness::turn(clock, EVERY).await;
    }
    assert_eq!(counter(Counter::ExtWatchdogChecks), checks + n, "one round for each interval");
}

/// A session as psql would open it: same schema, no engine marker in `application_name`.
async fn raw(server: &TestServer) -> PgConnection {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    let opts = vitral::db::options_for(&url, server.schema())
        .unwrap()
        .application_name("psql");
    PgConnection::connect_with(&opts).await.unwrap()
}

/// Drops a cluster-wide role (and what it was granted) when the test ends, even if an assertion
/// failed first: a role outlives the schema it was granted on.
struct RoleGuard(String);

/// Runs `sql` on a connection of its own from a thread of its own (a guard cannot await), ignoring
/// any error.
fn run_apart(sql: String) {
    let _ = std::thread::spawn(move || {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
            return;
        };
        runtime.block_on(async {
            let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
            if let Ok(mut conn) = PgConnection::connect(&url).await {
                let _ = sqlx::raw_sql(&sql).execute(&mut conn).await;
            }
        });
    })
    .join();
}

impl Drop for RoleGuard {
    fn drop(&mut self) {
        let role = &self.0;
        run_apart(format!("DROP OWNED BY {role}; DROP ROLE IF EXISTS {role}"));
    }
}

/// Drops a database the test made when it ends. Declare it after the role guard: it goes first,
/// and a role cannot be dropped while it holds a privilege on a database.
struct DbGuard(String);

impl Drop for DbGuard {
    fn drop(&mut self) {
        run_apart(format!("DROP DATABASE IF EXISTS \"{}\" WITH (FORCE)", self.0));
    }
}

/// The roles and databases these tests make belong to the cluster, and a membership of
/// `pg_write_all_data` or `pg_maintain` is counted by every engine on it. A test that was killed
/// never reached its guard: take away what it left, so that the next run starts from nothing.
async fn drop_leftovers() {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    let mut conn = PgConnection::connect(&url).await.unwrap();
    let databases: Vec<String> =
        sqlx::query_scalar("SELECT datname::text FROM pg_database WHERE datname LIKE 'ext\\_wc\\_%'")
            .fetch_all(&mut conn)
            .await
            .unwrap();
    for db in databases {
        let _ = sqlx::raw_sql(&format!("DROP DATABASE IF EXISTS \"{db}\" WITH (FORCE)"))
            .execute(&mut conn)
            .await;
    }
    let roles: Vec<String> = sqlx::query_scalar(
        "SELECT rolname::text FROM pg_roles WHERE rolname LIKE 'ext\\_wc\\_%' OR rolname LIKE 'ext\\_wo\\_%'",
    )
    .fetch_all(&mut conn)
    .await
    .unwrap();
    for role in roles {
        let _ = sqlx::raw_sql(&format!("DROP OWNED BY \"{role}\"; DROP ROLE IF EXISTS \"{role}\""))
            .execute(&mut conn)
            .await;
    }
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

/// Runs rounds until `check` holds for the counter (a macro: `Counter` is not `Copy`).
macro_rules! rounds_until {
    ($clock:expr, $which:ident, $name:expr, $check:expr) => {{
        let check = $check;
        let deadline = tokio::time::Instant::now() + WAIT;
        while !check(counter(Counter::$which)) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "{} never got there (is {})",
                $name,
                counter(Counter::$which)
            );
            rounds(&$clock, 1).await;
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
    let (server, clock) = start("orders", 1).await;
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

    // A write made while the insert trigger is off is not recorded. One call is one transaction,
    // so a round cannot enable the trigger between the two statements.
    run(
        &mut psql,
        &format!("ALTER TABLE documents DISABLE TRIGGER vitral_ext_ins; {}", doc_sql("o1")),
    )
    .await;
    assert_eq!(ext_commits(pool).await, 0);

    // The next round enables it again and announces the table, so the subscriber re-runs and
    // shows the row nobody recorded.
    rounds_until!(clock, ExtWatchdogRepairs, "ext_watchdog_repairs", |n| n > repairs);
    assert_eq!(enabled_triggers(pool).await, 5);
    wait_ids(&c, "s", &["o1"]).await;
    assert_eq!(hint_commits(pool).await, 1, "one announcement, for every table");
    assert_eq!(counter(Counter::ExtWatchdogRepairs), repairs + 1);
    assert_eq!(counter(Counter::ExtWatchdogFailures), failures);
    assert!(counter(Counter::ExtWatchdogChecks) > checks);
    assert_eq!(counter(Counter::ExtSchemaCreateExposed), 0);

    // And the capture works again.
    run(&mut psql, &doc_sql("o2")).await;
    wait_ids(&c, "s", &["o1", "o2"]).await;
    assert_eq!(ext_commits(pool).await, 1);
    // One more round, which has nothing left to announce.
    rounds(&clock, 1).await;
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
    let (server, clock) = start("orders", 1).await;
    let pool = server.pool();
    let c = WsClient::connect(&server.url).await.unwrap();
    subscribe_orders(&c, "s").await;
    let mut psql = raw(&server).await;
    let repairs = counter(Counter::ExtWatchdogRepairs);

    run(&mut psql, "DROP TRIGGER vitral_ext_upd ON documents").await;
    rounds_until!(clock, ExtWatchdogRepairs, "ext_watchdog_repairs", |n| n > repairs);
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
    rounds_until!(clock, ExtWatchdogRepairs, "ext_watchdog_repairs", |n| n > repairs + 1);
    assert_eq!(enabled_triggers(pool).await, 5);
    run(&mut psql, &doc_sql("o2")).await;
    wait_ids(&c, "s", &["o1", "o2"]).await;
    assert_eq!(ext_commits(pool).await, 3);
    assert_eq!(counter(Counter::ExtWatchdogRepairs), repairs + 2);
    server.shutdown().await;
}

#[tokio::test]
async fn a_dropped_hint_function_is_created_again_and_no_change_is_announced() {
    let _one = ONE_AT_A_TIME.lock().await;
    let (server, clock) = start("orders", 1).await;
    let pool = server.pool();
    let mut psql = raw(&server).await;
    let repairs = counter(Counter::ExtWatchdogRepairs);
    let hint_function = "SELECT count(*) FROM pg_proc WHERE proname = 'vitral_ext_hint' \
                         AND pronamespace = current_schema()::regnamespace";

    run(&mut psql, "DROP FUNCTION vitral_ext_hint(text, text, text[], boolean)").await;
    rounds_until!(clock, ExtWatchdogRepairs, "ext_watchdog_repairs", |n| n > repairs);
    assert_eq!(count(pool, hint_function).await, 1);
    // Two more rounds after the repair: an announcement owed by it would have been made by now.
    rounds(&clock, 2).await;
    assert_eq!(hint_commits(pool).await, 0, "no write was missed, so nothing is announced");
    run(&mut psql, "SELECT vitral_ext_hint('orders', 'A')").await;
    assert_eq!(hint_commits(pool).await, 1);
    server.shutdown().await;
}

#[tokio::test]
async fn a_dropped_hint_function_does_not_hide_a_fingerprint_that_changed_without_an_install() {
    let _one = ONE_AT_A_TIME.lock().await;
    let (server, clock) = start("orders", 1).await;
    let pool = server.pool();
    let mut psql = raw(&server).await;
    let repairs = counter(Counter::ExtWatchdogRepairs);

    // The watchdog has seen its own install recorded (it compares install times with it).
    rounds(&clock, 2).await;

    // A schema restored from a dump of an older release: every trigger is there, the recorded
    // fingerprint is not ours and is older than our install, and the hint function is missing. One
    // call is one transaction, so a round sees both changes or neither.
    run(
        &mut psql,
        "DROP FUNCTION vitral_ext_hint(text, text, text[], boolean); \
         UPDATE schema_state SET hash = 'restored', applied_at = applied_at - interval '1 hour' \
          WHERE name = 'ext_capture'",
    )
    .await;
    rounds_until!(clock, ExtWatchdogRepairs, "ext_watchdog_repairs", |n| n > repairs);
    rounds(&clock, 2).await;
    assert_eq!(
        count(pool, "SELECT count(*) FROM pg_proc WHERE proname = 'vitral_ext_hint' \
                      AND pronamespace = current_schema()::regnamespace")
            .await,
        1
    );
    assert_eq!(hint_commits(pool).await, 1, "the repair is announced once, as for a missing trigger");
    server.shutdown().await;
}

#[tokio::test]
async fn a_repair_that_fails_is_counted_and_the_engine_keeps_running() {
    let _one = ONE_AT_A_TIME.lock().await;
    let (server, clock) = start("orders", 1).await;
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
    rounds_until!(clock, ExtWatchdogFailures, "ext_watchdog_failures", |n| n >= failures + 2);
    assert_eq!(counter(Counter::ExtWatchdogRepairs), repairs);
    assert_eq!(enabled_triggers(pool).await, 4, "nothing was half installed");

    // The engine still serves: a subscriber sees a write that a trigger still captures.
    run(&mut psql, &doc_sql("o1")).await;
    wait_ids(&c, "s", &["o1"]).await;

    // Once the obstacle is gone, the next round repairs it.
    run(&mut psql, "DROP FUNCTION vitral_ext_coarse(text, text)").await;
    rounds_until!(clock, ExtWatchdogRepairs, "ext_watchdog_repairs", |n| n > repairs);
    assert_eq!(enabled_triggers(pool).await, 5);
    server.shutdown().await;
}

#[tokio::test]
async fn a_repair_that_committed_but_failed_its_check_is_still_announced() {
    let _one = ONE_AT_A_TIME.lock().await;
    let (server, clock) = start("orders", 1).await;
    let pool = server.pool();
    let c = WsClient::connect(&server.url).await.unwrap();
    subscribe_orders(&c, "s").await;
    let mut psql = raw(&server).await;
    let (repairs, failures) = (
        counter(Counter::ExtWatchdogRepairs),
        counter(Counter::ExtWatchdogFailures),
    );

    // The next repair installs the capture, then the check that follows it fails (as it would for
    // want of a connection from the pool): the repair reports an error although it worked.
    FAIL_NEXT_PROBE.store(true, Ordering::SeqCst);
    run(
        &mut psql,
        &format!("ALTER TABLE documents DISABLE TRIGGER vitral_ext_ins; {}", doc_sql("o1")),
    )
    .await;
    rounds_until!(clock, ExtWatchdogFailures, "ext_watchdog_failures", |n| n > failures);
    assert_eq!(enabled_triggers(pool).await, 5, "the install had committed");
    assert!(!FAIL_NEXT_PROBE.load(Ordering::SeqCst), "the failure was used up");

    // The next round finds the capture healthy and still announces: the subscriber shows the row
    // nobody recorded, once.
    rounds(&clock, 1).await;
    wait_ids(&c, "s", &["o1"]).await;
    rounds(&clock, 2).await;
    assert_eq!(hint_commits(pool).await, 1, "one announcement, for every table");
    assert_eq!(counter(Counter::ExtWatchdogFailures), failures + 1);
    assert_eq!(counter(Counter::ExtWatchdogRepairs), repairs, "not counted as a repair");
    server.shutdown().await;
}

#[tokio::test]
async fn a_role_that_can_create_in_the_schema_is_reported_and_nothing_stops() {
    let _one = ONE_AT_A_TIME.lock().await;
    let (server, clock) = start("orders", 1).await;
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

    let _cleanup = RoleGuard(role.clone());
    run(
        &mut psql,
        &format!(
            "CREATE ROLE {role} NOLOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE; \
             GRANT CREATE ON SCHEMA {schema} TO {role}"
        ),
    )
    .await;
    rounds_until!(clock, ExtSchemaCreateExposed, "ext_schema_create_exposed", |n| n == 1);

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
    rounds_until!(clock, ExtSchemaCreateExposed, "ext_schema_create_exposed", |n| n == 0);
    server.shutdown().await;
}

#[tokio::test]
async fn interval_zero_starts_no_watchdog() {
    let _one = ONE_AT_A_TIME.lock().await;
    let (server, clock) = start("orders", 0).await;
    let pool = server.pool();
    let mut psql = raw(&server).await;
    let (checks, repairs) = (
        counter(Counter::ExtWatchdogChecks),
        counter(Counter::ExtWatchdogRepairs),
    );
    run(&mut psql, "ALTER TABLE documents DISABLE TRIGGER vitral_ext_ins").await;
    // Nobody ever sleeps on the clock (a watchdog does as soon as it starts), and an hour of it
    // brings no round.
    let sleeper = tokio::time::timeout(Duration::from_millis(500), clock.sleeping()).await;
    assert!(sleeper.is_err(), "a watchdog is waiting for its interval");
    clock.advance(Duration::from_secs(3_600));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(enabled_triggers(pool).await, 4, "nobody put it back");
    assert_eq!(counter(Counter::ExtWatchdogChecks), checks);
    assert_eq!(counter(Counter::ExtWatchdogRepairs), repairs);
    server.shutdown().await;
}

/// Polls until the count query returns `want`.
async fn wait_count(pool: &PgPool, sql: &str, want: i64) {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let got = count(pool, sql).await;
        if got == want {
            return;
        }
        assert!(tokio::time::Instant::now() < deadline, "{sql}: wanted {want}, got {got}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn recorded_hash(pool: &PgPool) -> Option<String> {
    sqlx::query_scalar("SELECT hash FROM schema_state WHERE name = 'ext_capture'")
        .fetch_optional(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_process_with_another_configuration_is_reported_and_not_undone() {
    let _one = ONE_AT_A_TIME.lock().await;
    let (server, clock) = start("orders", 1).await;
    let pool = server.pool();
    let mine = recorded_hash(pool).await.expect("installed at start");
    let (repairs, failures, errors, disagreements) = (
        counter(Counter::ExtWatchdogRepairs),
        counter(Counter::ExtWatchdogFailures),
        counter(Counter::ExtWatchdogCheckErrors),
        counter(Counter::ExtWatchdogDisagreements),
    );

    // Another engine on the same schema, with another allowlist, starts and installs its capture.
    let other = Config::parse("orders,items").unwrap();
    vitral::extwrites::ensure(pool, &other).await.unwrap();
    let theirs = recorded_hash(pool).await.unwrap();
    assert_ne!(theirs, mine);
    rounds_until!(clock, ExtWatchdogDisagreements, "ext_watchdog_disagreements", |n| n > disagreements);

    // Several more rounds: this one neither reinstalls its own version nor announces anything, so
    // the two do not keep replacing each other, and the report is made once.
    rounds(&clock, 3).await;
    assert_eq!(recorded_hash(pool).await.as_deref(), Some(theirs.as_str()));
    assert_eq!(enabled_triggers(pool).await, 5);
    assert_eq!(counter(Counter::ExtWatchdogRepairs), repairs);
    assert_eq!(counter(Counter::ExtWatchdogFailures), failures);
    assert_eq!(counter(Counter::ExtWatchdogCheckErrors), errors);
    assert_eq!(counter(Counter::ExtWatchdogDisagreements), disagreements + 1);
    assert_eq!(hint_commits(pool).await, 0);

    // A later install by a third process is reported again.
    sqlx::query(
        "UPDATE schema_state SET hash = 'a-third-configuration', applied_at = now() \
         WHERE name = 'ext_capture'",
    )
    .execute(pool)
    .await
    .unwrap();
    rounds_until!(clock, ExtWatchdogDisagreements, "ext_watchdog_disagreements", |n| n
        > disagreements + 1);
    assert_eq!(counter(Counter::ExtWatchdogRepairs), repairs);
    assert_eq!(hint_commits(pool).await, 0);
    server.shutdown().await;
}

#[tokio::test]
async fn a_fingerprint_that_is_missing_or_was_changed_without_an_install_is_installed_again() {
    let _one = ONE_AT_A_TIME.lock().await;
    let (server, clock) = start("orders", 1).await;
    let pool = server.pool();
    let c = WsClient::connect(&server.url).await.unwrap();
    subscribe_orders(&c, "s").await;
    let mine = recorded_hash(pool).await.expect("installed at start");
    let (repairs, disagreements) = (
        counter(Counter::ExtWatchdogRepairs),
        counter(Counter::ExtWatchdogDisagreements),
    );

    // The hash differs and its time is not after this engine's install: not another process's
    // install, so the capture is put back (a restore of `schema_state` from an older backup).
    sqlx::query("UPDATE schema_state SET hash = 'stale' WHERE name = 'ext_capture'")
        .execute(pool)
        .await
        .unwrap();
    rounds_until!(clock, ExtWatchdogRepairs, "ext_watchdog_repairs", |n| n > repairs);
    assert_eq!(recorded_hash(pool).await.as_deref(), Some(mine.as_str()));
    wait_count(pool, "SELECT count(*) FROM commits WHERE origin = 'ext-hint'", 1).await;

    // No fingerprint at all.
    sqlx::query("DELETE FROM schema_state WHERE name = 'ext_capture'")
        .execute(pool)
        .await
        .unwrap();
    rounds_until!(clock, ExtWatchdogRepairs, "ext_watchdog_repairs", |n| n > repairs + 1);
    assert_eq!(recorded_hash(pool).await.as_deref(), Some(mine.as_str()));
    assert_eq!(counter(Counter::ExtWatchdogDisagreements), disagreements);

    // The capture records writes again.
    let mut psql = raw(&server).await;
    run(&mut psql, &doc_sql("o1")).await;
    wait_ids(&c, "s", &["o1"]).await;
    server.shutdown().await;
}

#[tokio::test]
async fn a_repair_rebuilds_the_derived_entries_of_every_table_even_an_emptied_one() {
    let _one = ONE_AT_A_TIME.lock().await;
    // A pattern, so no table is named: `items` is matched only by it.
    let (server, clock) = start("*", 1).await;
    let pool = server.pool();
    let mut psql = raw(&server).await;
    let orders = "SELECT count(*) FROM index_entries WHERE table_name = 'orders'";
    let items = "SELECT count(*) FROM index_entries WHERE table_name = 'items'";
    run(
        &mut psql,
        "INSERT INTO documents (table_name, id, tenant_id, data, version) VALUES \
         ('items', 'i1', 'A', '{\"id\":\"i1\",\"tenantId\":\"A\",\"kind\":\"k\",\"title\":\"t\"}', 1)",
    )
    .await;
    wait_count(pool, items, 1).await;
    let repairs = counter(Counter::ExtWatchdogRepairs);

    // While the triggers are off a row is added to one table and the only row of the other is
    // deleted: nothing is recorded, so the index has no entry for the first and a stale one for
    // the second. All in one call (one transaction), so no round lands in the middle; the counts
    // are only checked after the repair, which is what changes them.
    run(
        &mut psql,
        "ALTER TABLE documents DISABLE TRIGGER vitral_ext_ins; \
         ALTER TABLE documents DISABLE TRIGGER vitral_ext_del; \
         INSERT INTO documents (table_name, id, tenant_id, data, version) VALUES \
         ('orders', 'o1', 'A', '{\"id\":\"o1\",\"tenantId\":\"A\",\"status\":\"new\"}', 1); \
         DELETE FROM documents WHERE table_name = 'items'",
    )
    .await;

    rounds_until!(clock, ExtWatchdogRepairs, "ext_watchdog_repairs", |n| n > repairs);
    wait_count(pool, orders, 1).await;
    wait_count(pool, items, 0).await;
    assert_eq!(hint_commits(pool).await, 1, "one announcement, for every table");
    server.shutdown().await;
}

#[tokio::test]
async fn a_foreign_owner_or_an_extra_grant_is_counted_and_nothing_is_reinstalled_or_stopped() {
    let _one = ONE_AT_A_TIME.lock().await;
    drop_leftovers().await;
    let (server, clock) = start("orders", 1).await;
    let pool = server.pool();
    let c = WsClient::connect(&server.url).await.unwrap();
    subscribe_orders(&c, "s").await;
    let mut psql = raw(&server).await;
    let role = format!("\"ext_wo_{}\"", server.schema());
    let (repairs, failures) = (
        counter(Counter::ExtWatchdogRepairs),
        counter(Counter::ExtWatchdogFailures),
    );
    rounds(&clock, 2).await;
    assert_eq!(counter(Counter::ExtOwnerProblems), 0, "a normal install has nothing to report");

    let _cleanup = RoleGuard(role.clone());
    run(
        &mut psql,
        &format!("CREATE ROLE {role} NOLOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE"),
    )
    .await;
    // The operator's grant of the hint function is not a problem, and `SELECT` on a staging table
    // is not either.
    run(
        &mut psql,
        &format!(
            "GRANT USAGE ON SCHEMA \"{}\" TO {role}; \
             GRANT EXECUTE ON FUNCTION vitral_ext_hint(text, text, text[], boolean) TO {role}; \
             GRANT SELECT ON ext_pending TO {role}",
            server.schema()
        ),
    )
    .await;
    rounds(&clock, 2).await;
    assert_eq!(counter(Counter::ExtOwnerProblems), 0);

    // Another role owns a function, may write a staging table, and PUBLIC may call another.
    run(
        &mut psql,
        &format!(
            "ALTER FUNCTION vitral_ext_coarse(text, text) OWNER TO {role}; \
             GRANT INSERT ON ext_pending TO {role}; \
             GRANT EXECUTE ON FUNCTION vitral_ext_stage(jsonb, text[], boolean) TO PUBLIC"
        ),
    )
    .await;
    rounds_until!(clock, ExtOwnerProblems, "ext_owner_problems", |n| n == 3);
    rounds(&clock, 2).await;

    // Reported only: no reinstall (it could not change an owner), no failure, no announcement; the
    // engine keeps serving and the capture still works.
    assert_eq!(counter(Counter::ExtOwnerProblems), 3);
    assert_eq!(counter(Counter::ExtWatchdogRepairs), repairs);
    assert_eq!(counter(Counter::ExtWatchdogFailures), failures);
    assert_eq!(hint_commits(pool).await, 0);
    assert_eq!(enabled_triggers(pool).await, 5);
    let owner: String = sqlx::query_scalar(
        "SELECT pg_get_userbyid(proowner)::text FROM pg_proc WHERE proname = 'vitral_ext_coarse' \
         AND pronamespace = current_schema()::regnamespace",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(owner, role.trim_matches('"'), "the owner was not changed back");
    run(&mut psql, &doc_sql("o1")).await;
    wait_ids(&c, "s", &["o1"]).await;

    // Fixed by the statements the log names: the gauge goes back to 0.
    run(
        &mut psql,
        &format!(
            "ALTER FUNCTION vitral_ext_coarse(text, text) OWNER TO CURRENT_USER; \
             REVOKE INSERT ON ext_pending FROM {role}; \
             REVOKE EXECUTE ON FUNCTION vitral_ext_stage(jsonb, text[], boolean) FROM PUBLIC"
        ),
    )
    .await;
    rounds_until!(clock, ExtOwnerProblems, "ext_owner_problems", |n| n == 0);
    assert_eq!(counter(Counter::ExtWatchdogRepairs), repairs);
    assert_eq!(counter(Counter::ExtWatchdogFailures), failures);
    server.shutdown().await;
}

#[tokio::test]
async fn a_function_that_is_not_security_definer_or_changed_its_search_path_is_reported_only() {
    let _one = ONE_AT_A_TIME.lock().await;
    let (server, clock) = start("orders", 1).await;
    let pool = server.pool();
    let mut psql = raw(&server).await;
    let schema = server.schema().to_string();
    let (repairs, failures) = (
        counter(Counter::ExtWatchdogRepairs),
        counter(Counter::ExtWatchdogFailures),
    );
    rounds(&clock, 2).await;
    assert_eq!(counter(Counter::ExtOwnerProblems), 0);

    // No raw write is made while these are changed: the capture is not exercised in this state.
    run(
        &mut psql,
        "ALTER FUNCTION vitral_ext_flush() SECURITY INVOKER; \
         ALTER FUNCTION vitral_ext_capture_ins() SET search_path = public",
    )
    .await;
    rounds_until!(clock, ExtOwnerProblems, "ext_owner_problems", |n| n == 2);
    rounds(&clock, 2).await;
    assert_eq!(counter(Counter::ExtWatchdogRepairs), repairs, "not reinstalled");
    assert_eq!(counter(Counter::ExtWatchdogFailures), failures);
    assert_eq!(enabled_triggers(pool).await, 5);

    run(
        &mut psql,
        &format!(
            "ALTER FUNCTION vitral_ext_flush() SECURITY DEFINER; \
             ALTER FUNCTION vitral_ext_capture_ins() SET search_path = pg_catalog, \"{schema}\", pg_temp"
        ),
    )
    .await;
    rounds_until!(clock, ExtOwnerProblems, "ext_owner_problems", |n| n == 0);
    server.shutdown().await;
}

/// A privilege on single columns of a staging table is reported like any other write: counted,
/// not repaired. A writer's column privileges on `documents` are not. Membership of
/// `pg_write_all_data` (cluster-wide, which is why this is the file that runs one test at a time)
/// is warned about only: a start-up does not refuse for it, so it has a gauge of its own
/// (`ext_owner_warnings`) and leaves `ext_owner_problems` at 0 for a deployment that accepts it.
#[tokio::test]
async fn column_privileges_and_pg_write_all_data_are_counted() {
    let _one = ONE_AT_A_TIME.lock().await;
    drop_leftovers().await;
    let (server, clock) = start("orders", 1).await;
    let mut psql = raw(&server).await;
    let role = format!("\"ext_wc_{}\"", server.schema());
    let (repairs, failures) = (
        counter(Counter::ExtWatchdogRepairs),
        counter(Counter::ExtWatchdogFailures),
    );
    let _cleanup = RoleGuard(role.clone());
    run(
        &mut psql,
        &format!(
            "CREATE ROLE {role} NOLOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE; \
             GRANT USAGE ON SCHEMA \"{}\" TO {role}; \
             GRANT INSERT (data), UPDATE (data) ON documents TO {role}",
            server.schema()
        ),
    )
    .await;
    rounds(&clock, 2).await;
    assert_eq!(counter(Counter::ExtOwnerProblems), 0, "a writer's columns on documents are its own");
    assert_eq!(counter(Counter::ExtOwnerWarnings), 0);

    // A member of the predefined role: a warning, counted apart, and no problem. The gauge of
    // the problems stays at 0, so a problem that comes later changes it.
    run(&mut psql, &format!("GRANT pg_write_all_data TO {role}")).await;
    rounds_until!(clock, ExtOwnerWarnings, "ext_owner_warnings", |n| n == 1);
    rounds(&clock, 2).await;
    assert_eq!(counter(Counter::ExtOwnerProblems), 0, "accepting the member leaves the alert resolved");
    // A start-up goes on (the install is unchanged, so no DDL runs): it warns, it does not refuse.
    vitral::extwrites::ensure(server.pool(), &Config::parse("orders").unwrap())
        .await
        .unwrap();

    run(
        &mut psql,
        &format!(
            "GRANT INSERT (changes) ON ext_pending TO {role}; \
             GRANT UPDATE (cursor) ON ext_reconcile_state TO {role}"
        ),
    )
    .await;
    rounds_until!(clock, ExtOwnerProblems, "ext_owner_problems", |n| n == 2);
    rounds(&clock, 2).await;
    assert_eq!(counter(Counter::ExtOwnerProblems), 2);
    assert_eq!(counter(Counter::ExtOwnerWarnings), 1);
    assert_eq!(counter(Counter::ExtWatchdogRepairs), repairs);
    assert_eq!(counter(Counter::ExtWatchdogFailures), failures);

    run(
        &mut psql,
        &format!(
            "REVOKE INSERT (changes) ON ext_pending FROM {role}; \
             REVOKE UPDATE (cursor) ON ext_reconcile_state FROM {role}"
        ),
    )
    .await;
    rounds_until!(clock, ExtOwnerProblems, "ext_owner_problems", |n| n == 0);
    assert_eq!(counter(Counter::ExtOwnerWarnings), 1, "the member is still there");
    run(&mut psql, &format!("REVOKE pg_write_all_data FROM {role}")).await;
    rounds_until!(clock, ExtOwnerWarnings, "ext_owner_warnings", |n| n == 0);
    server.shutdown().await;
}

/// Membership of `pg_write_all_data` (and `pg_maintain`, PostgreSQL 17+) belongs to the cluster, so
/// it counts only for a role that can connect to this database. Checked on a database of its own,
/// where `CONNECT` is closed to PUBLIC, so that no other test is affected.
#[tokio::test]
async fn a_member_that_cannot_connect_to_the_database_is_not_counted() {
    let _one = ONE_AT_A_TIME.lock().await;
    drop_leftovers().await;
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    let mut admin = PgConnection::connect(&url).await.unwrap();
    let suffix = std::process::id();
    let role = format!("ext_wc_conn_{suffix}");
    let db = format!("ext_wc_db_{suffix}");
    let version: i32 = sqlx::query_scalar("SELECT current_setting('server_version_num')::int")
        .fetch_one(&mut admin)
        .await
        .unwrap();
    let mut groups = vec!["pg_write_all_data"];
    if version >= 170000 {
        groups.push("pg_maintain");
    }

    let _role = RoleGuard(format!("\"{role}\""));
    let _db = DbGuard(db.clone());
    run(
        &mut admin,
        &format!(
            "CREATE ROLE \"{role}\" NOLOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE; \
             {grants}",
            grants = groups
                .iter()
                .map(|g| format!("GRANT {g} TO \"{role}\""))
                .collect::<Vec<_>>()
                .join("; ")
        ),
    )
    .await;
    run(&mut admin, &format!("CREATE DATABASE \"{db}\"")).await;
    run(&mut admin, &format!("REVOKE CONNECT ON DATABASE \"{db}\" FROM PUBLIC")).await;
    let opts: sqlx::postgres::PgConnectOptions = url.parse().unwrap();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with(opts.database(&db))
        .await
        .unwrap();

    // The role is a member, and cannot connect: nothing to report.
    let found = vitral::extwrites::ownership(&pool).await.unwrap();
    assert!(found.problems.is_empty() && found.warnings.is_empty(), "{found:?}");
    run(&mut admin, &format!("GRANT CONNECT ON DATABASE \"{db}\" TO \"{role}\"")).await;
    // Warnings, not problems.
    let found = vitral::extwrites::ownership(&pool).await.unwrap();
    assert!(found.problems.is_empty(), "{found:?}");
    let found = found.warnings;
    assert_eq!(found.len(), groups.len(), "{found:?}");
    for group in &groups {
        assert!(
            found.iter().any(|p| p.contains(&format!("\"{role}\" is a member of {group}"))
                && p.contains(&format!("REVOKE {group} FROM \"{role}\""))),
            "{group}: {found:?}"
        );
    }
    pool.close().await;
}
