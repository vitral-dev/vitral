//! Table-wide changes made straight to Postgres are delivered at most once per
//! `VITRAL_EXT_GLOBAL_MIN_SECS` per table (`src/extwide.rs`): the first one after a quiet period
//! re-runs the subscribers at once, the ones that follow are merged into one later re-run, and
//! nothing else is delayed. Each test starts its own engine with an explicit configuration.
use std::time::{Duration, Instant};

use serde_json::json;
use vitral::extwrites::Config;
use vitral::harness::{self, TestServer, WsClient};
use vitral::metrics::{Counter, counter};

use super::external_writes::{WAIT, count, dir, ids, occ_run, occ_seed, raw, run, sub_list, wait_ids, wait_runs};

/// The delay of the tests that wait for it.
const DELAY: u64 = 5;

async fn start_with(cfg: Config) -> TestServer {
    TestServer::start_ext(&dir(), cfg).await.unwrap()
}

async fn start_delay(secs: u64) -> TestServer {
    let mut cfg = Config::parse("notes").unwrap();
    cfg.global_min_secs = secs;
    // Only the delivery spacing is under test: the limit on the scope lock would add its own wait.
    cfg.wide_lock_min_ms = 0;
    start_with(cfg).await
}

async fn sub_notes(c: &WsClient, id: &str) -> serde_json::Value {
    let first = c
        .subscribe(id, "list", json!({"table": "notes", "tenantId": "A"}))
        .await
        .unwrap();
    assert_eq!(first["type"], "result", "{first}");
    first
}

fn note_sql(id: &str) -> String {
    format!(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) VALUES \
         ('notes', '{id}', 'A', '{{\"id\":\"{id}\",\"tenantId\":\"A\"}}', 1)"
    )
}

/// A transaction that inserts note `id` for tenant A and is table-wide: a second row that
/// disagrees with itself about its tenant (or, with `global`, a `TRUNCATE` first).
fn wide_txn(id: &str, global: bool) -> String {
    let wide = if global {
        "TRUNCATE documents".to_string()
    } else {
        format!(
            "INSERT INTO documents (table_name, id, tenant_id, data, version) VALUES \
             ('notes', 'skew-{id}', 'C', '{{\"id\":\"skew-{id}\",\"tenantId\":\"D\"}}', 1)"
        )
    };
    format!("BEGIN; {wide}; {}; COMMIT;", note_sql(id))
}

/// Waits until every commit has its number, then until the fanout has handled them all.
async fn numbered_and_drained(server: &TestServer, c: &WsClient) {
    let deadline = tokio::time::Instant::now() + WAIT;
    while count(server.pool(), "SELECT count(*) FROM commits WHERE num IS NULL").await != 0 {
        assert!(tokio::time::Instant::now() < deadline, "commits were never numbered");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    harness::settle_fanout(&server.engine, c).await;
}

async fn two_wide_writes(global: bool, first: &[&str], last: &[&str]) {
    let server = start_delay(DELAY).await;
    let c = WsClient::connect(&server.url).await.unwrap();
    sub_notes(&c, "s").await;
    let mut psql = raw(&server).await;
    let commits_before = counter(Counter::ExtWideCommits);

    // The first one after a quiet period re-runs the subscriber at once. The clock starts before
    // the write, so it never under-counts the time since the delivery.
    let started = Instant::now();
    run(&mut psql, &wide_txn("n1", global)).await;
    wait_ids(&c, "s", first).await;
    assert_eq!(c.results("s").len(), 2);
    // Wiring check only: the counter is process-wide and other tests only add to it.
    assert!(counter(Counter::ExtWideCommits) > commits_before);

    // The second one is written (and numbered, and seen by the drain) while the delay runs: the
    // subscriber keeps what it has until the wake fires.
    run(&mut psql, &wide_txn("n2", global)).await;
    numbered_and_drained(&server, &c).await;
    let seen = c.results("s");
    // On a slow machine the delay may be over before this point; the wake is then allowed to have
    // fired, and there is nothing left to assert about the window.
    if started.elapsed() < Duration::from_secs(DELAY) {
        assert_eq!(seen.len(), 2, "held back until the delay is up");
        assert_eq!(ids(seen.last().unwrap()), first);
    }

    // A subscription created in the window reads the data as it is now.
    assert_eq!(ids(&sub_notes(&c, "late").await), last);

    // One more re-run of the first subscriber, after the delay, with the second write in it.
    wait_ids(&c, "s", last).await;
    numbered_and_drained(&server, &c).await;
    assert_eq!(c.results("s").len(), 3, "one wake for the held change");
    assert_eq!(
        c.results("late").len(),
        1,
        "the wake does not re-run what already read the newer data"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn table_wide_writes_are_merged_into_a_later_wake() {
    two_wide_writes(false, &["n1"], &["n1", "n2"]).await;
}

#[tokio::test]
async fn global_writes_are_merged_into_a_later_wake() {
    two_wide_writes(true, &["n1"], &["n2"]).await;
}

// Anything that is not table-wide goes through at once, inside a delay that is much longer than
// the test waits.
#[tokio::test]
async fn row_level_and_tenant_changes_are_not_delayed() {
    let mut cfg = Config::parse("notes").unwrap();
    cfg.global_min_secs = 600;
    cfg.stmt_row_cap = 1;
    let server = start_with(cfg).await;
    let c = WsClient::connect(&server.url).await.unwrap();
    sub_notes(&c, "s").await;
    let mut psql = raw(&server).await;

    run(&mut psql, &wide_txn("n1", false)).await;
    wait_ids(&c, "s", &["n1"]).await;
    run(&mut psql, &wide_txn("n2", false)).await;
    numbered_and_drained(&server, &c).await;
    assert_eq!(ids(c.results("s").last().unwrap()), ["n1"], "the second wide write is held");

    // A row-level write re-runs it now, against the latest data (the held write's row is in it).
    run(&mut psql, &note_sql("n3")).await;
    wait_ids(&c, "s", &["n1", "n2", "n3"]).await;

    // A statement over the row cap is one coarse change for (notes, A): not delayed either.
    run(
        &mut psql,
        "UPDATE documents SET data = jsonb_set(data, '{n}', '7') \
         WHERE table_name = 'notes' AND tenant_id = 'A'",
    )
    .await;
    let all_seven = |m: &serde_json::Value| {
        m["result"]
            .as_array()
            .is_some_and(|rows| rows.iter().all(|r| r["n"] == 7))
    };
    c.wait_result("s", all_seven, WAIT).await.unwrap();
    server.shutdown().await;
}

#[tokio::test]
async fn zero_turns_the_delay_off() {
    let server = start_delay(0).await;
    let c = WsClient::connect(&server.url).await.unwrap();
    sub_notes(&c, "s").await;
    let mut psql = raw(&server).await;
    run(&mut psql, &wide_txn("n1", false)).await;
    wait_ids(&c, "s", &["n1"]).await;
    run(&mut psql, &wide_txn("n2", false)).await;
    // The default (10 s) would hold this one for several seconds.
    c.wait_result("s", |m| ids(m) == ["n1", "n2"], Duration::from_secs(5))
        .await
        .unwrap();
    server.shutdown().await;
}

/// Only the delivery waits: validation sees a table-wide commit the moment it is written, so a
/// mutation that read the table conflicts and runs again while the re-run of subscribers is held.
#[tokio::test]
async fn a_held_table_wide_commit_still_makes_a_mutation_that_read_the_table_retry() {
    let mut cfg = Config::parse("orders").unwrap();
    cfg.global_min_secs = 600;
    let server = start_with(cfg).await;
    occ_seed(&server).await;
    let c = WsClient::connect(&server.url).await.unwrap();
    sub_list(&c, "s", "orders", "A").await;
    let mut psql = raw(&server).await;

    // The first table-wide commit is delivered at once and starts the hold.
    run(
        &mut psql,
        "INSERT INTO documents (table_name, id, tenant_id, data, version) VALUES \
         ('orders', 'skew', 'C', '{\"id\":\"skew\",\"tenantId\":\"D\"}', 1)",
    )
    .await;
    wait_runs(&c, "s", 2).await;
    numbered_and_drained(&server, &c).await;
    assert!(!server.wide_held("orders"), "nothing is held yet");

    // The second one moves `o1` to another tenant, between the mutation's read and its commit.
    // (`orders` has an index, so the reconciler's own commit re-runs its subscribers anyway; the
    // subscriber cannot tell the held wake apart, so the engine is asked whether it holds one.)
    let out = occ_run(
        &server,
        "UPDATE documents SET data = jsonb_set(jsonb_set(data, '{n}', '2'), '{tenantId}', '\"B\"') \
         WHERE table_name = 'orders' AND id = 'o1'",
    )
    .await;
    assert_eq!(out.wide_commits, 2);
    assert_eq!(out.read, 2, "validation saw the held commit and the mutation ran again");
    numbered_and_drained(&server, &c).await;
    assert!(server.wide_held("orders"), "the second table-wide commit was not held");
    server.shutdown().await;
}
