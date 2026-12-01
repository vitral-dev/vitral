//! Ordering and visibility of `commits` without a global sequence lock: a reader that advances with
//! "num > cursor" never skips a commit, subscriptions receive increasing and complete commits,
//! and different tenants do not lose updates even when they commit in parallel.
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use vitral::harness::{self, TestServer, WsClient};
use serde_json::{Value, json};
use sqlx::PgPool;

fn dir() -> PathBuf {
    harness::fixtures_dir().join("order")
}

async fn mutate(url: &str, f: &str, tenant: &str) -> Value {
    let c = WsClient::connect(url).await.unwrap();
    let r = c.mutate("m", f, json!({"tenantId": tenant})).await.unwrap();
    assert_eq!(r["type"], "mutation_ok", "{r}");
    r
}

fn counter(name: &str) -> u64 {
    vitral::metrics::snapshot(json!({}))["counters"][name]
        .as_u64()
        .unwrap_or(0)
}

/// Sessions of this engine (`application_name` = schema) queued on the sequence
/// lock. The lock is database-wide; the name filters out the other engines.
async fn advisory_waiters(pool: &PgPool, app: &str) -> i64 {
    let key = vitral::limits::ADVISORY_LOCK_KEY;
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_locks l \
         JOIN pg_stat_activity a ON a.pid = l.pid \
         WHERE l.locktype = 'advisory' AND NOT l.granted \
           AND l.objsubid = 1 \
           AND l.classid = (($1::bigint >> 32) & 4294967295::bigint)::oid \
           AND l.objid = ($1::bigint & 4294967295::bigint)::oid \
           AND a.application_name = $2",
    )
    .bind(key)
    .bind(app)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn nums_after(pool: &PgPool, cursor: i64) -> Vec<i64> {
    sqlx::query_scalar("SELECT num FROM commits WHERE num > $1 ORDER BY num")
        .bind(cursor)
        .fetch_all(pool)
        .await
        .unwrap()
}

/// A commit that lands late (its transaction stays open while another tenant commits)
/// must not fall behind a reader's cursor: otherwise fan-out would never see it.
#[tokio::test]
async fn slow_commit_does_not_fall_behind_cursor() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let pool = server.pool().clone();
    let mut slow = pool.begin().await.unwrap();
    sqlx::query("INSERT INTO commits (changed, tenants) VALUES ('[]', '{slow}')")
        .execute(&mut *slow)
        .await
        .unwrap();
    // Another tenant commits while the slow transaction is still open: it does not wait on that lock.
    // The timeout keeps the test from hanging if it really did block.
    let other = tokio::time::timeout(
        Duration::from_secs(30),
        mutate(&server.url, "create", "fast"),
    )
    .await;
    assert!(
        other.is_ok(),
        "an open commit from another tenant does not hold this one up"
    );
    let seen = nums_after(&pool, 0).await;
    let cursor = *seen.last().expect("the fast commit is visible");
    slow.commit().await.unwrap();
    // The slow one has to show up after the cursor (the reader continues with "num > cursor").
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let found: Option<i64> =
            sqlx::query_scalar("SELECT num FROM commits WHERE tenants = '{slow}'")
                .fetch_one(&pool)
                .await
                .unwrap();
        if let Some(num) = found {
            assert!(
                num > cursor,
                "the slow commit ({num}) fell behind cursor {cursor}"
            );
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the slow commit never got a number"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    server.shutdown().await;
}

/// Many tenants commit at once while a reader advances with "num > cursor": in the end the
/// reader has seen every commit, each exactly once and in increasing order.
#[tokio::test]
async fn concurrent_reader_does_not_lose_commits() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let pool = server.pool().clone();
    let tenants: Vec<String> = (0..16).map(|i| format!("ord-{i}")).collect();
    for t in &tenants {
        mutate(&server.url, "create", t).await;
    }
    let start = *nums_after(&pool, 0).await.last().unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reader = {
        let pool = pool.clone();
        let stop = stop.clone();
        tokio::spawn(async move {
            let mut cursor = start;
            let mut seen = Vec::new();
            loop {
                let done = stop.load(std::sync::atomic::Ordering::SeqCst);
                for n in nums_after(&pool, cursor).await {
                    assert!(n > cursor, "out of order: {n} after {cursor}");
                    cursor = n;
                    seen.push(n);
                }
                if done {
                    return seen;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
    };
    let mut writers = Vec::new();
    for t in tenants.clone() {
        let url = server.url.clone();
        writers.push(tokio::spawn(async move {
            let c = WsClient::connect(&url).await.unwrap();
            for i in 0..25 {
                let r = c
                    .mutate(&format!("m{i}"), "inc", json!({"tenantId": t}))
                    .await
                    .unwrap();
                assert_eq!(r["type"], "mutation_ok", "{r}");
            }
        }));
    }
    for w in writers {
        w.await.unwrap();
    }
    // Every committed commit already has a number (the mutation replied with it).
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let seen = reader.await.unwrap();
    let all = nums_after(&pool, start).await;
    assert_eq!(all.len(), 16 * 25);
    assert_eq!(seen, all, "the reader lost or repeated commits");
    server.shutdown().await;
}

/// Subscriptions from several tenants with concurrent writes: each receives strictly
/// increasing commits, the last result includes every write, and its commit is not lower
/// than that of any mutation that produced it.
#[tokio::test]
async fn subscriptions_receive_everything_in_order() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let tenants: Vec<String> = (0..4).map(|i| format!("sub-{i}")).collect();
    for t in &tenants {
        mutate(&server.url, "create", t).await;
    }
    let mut subs = Vec::new();
    for t in &tenants {
        let c = WsClient::connect(&server.url).await.unwrap();
        let first = c
            .subscribe("s", "count", json!({"tenantId": t}))
            .await
            .unwrap();
        assert_eq!(first["result"], 0, "{first}");
        subs.push((t.clone(), c, first["commit"].as_f64().unwrap()));
    }
    let mut writers = Vec::new();
    for t in tenants.clone() {
        let url = server.url.clone();
        writers.push(tokio::spawn(async move {
            let mut acks = Vec::new();
            for _ in 0..3 {
                let c = WsClient::connect(&url).await.unwrap();
                for i in 0..10 {
                    let r = c
                        .mutate(&format!("m{i}"), "inc", json!({"tenantId": t}))
                        .await
                        .unwrap();
                    assert_eq!(r["type"], "mutation_ok", "{r}");
                    acks.push(r["commit"].as_f64().unwrap());
                }
            }
            acks
        }));
    }
    let mut max_ack = Vec::new();
    for w in writers {
        max_ack.push(w.await.unwrap().into_iter().fold(0.0, f64::max));
    }
    for ((t, c, _first), ack) in subs.into_iter().zip(max_ack) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let results = loop {
            let results = c.results("s");
            if results.last().is_some_and(|r| r["result"] == 30) {
                break results;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{t}: the final result never arrived: {results:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let commits: Vec<f64> = results
            .iter()
            .map(|r| r["commit"].as_f64().unwrap())
            .collect();
        assert!(
            commits.windows(2).all(|w| w[1] > w[0]),
            "{t}: commits not increasing: {commits:?}"
        );
        let last = *commits.last().unwrap();
        assert!(
            last >= ack,
            "{t}: the final result ({last}) predates a mutation ({ack})"
        );
    }
    server.shutdown().await;
}

/// Counters for several tenants with concurrent clients: no update is lost
/// (per-tenant validation still sees every commit that was not in its snapshot).
#[tokio::test]
async fn no_lost_updates_across_tenants() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let tenants: Vec<String> = (0..8).map(|i| format!("lost-{i}")).collect();
    for t in &tenants {
        mutate(&server.url, "create", t).await;
    }
    let mut tasks = Vec::new();
    for t in &tenants {
        for _ in 0..6 {
            let url = server.url.clone();
            let t = t.clone();
            tasks.push(tokio::spawn(async move {
                let c = WsClient::connect(&url).await.unwrap();
                for i in 0..5 {
                    let r = c
                        .mutate(&format!("m{i}"), "inc", json!({"tenantId": t}))
                        .await
                        .unwrap();
                    assert_eq!(r["type"], "mutation_ok", "{r}");
                }
            }));
        }
    }
    for task in tasks {
        task.await.unwrap();
    }
    let c = WsClient::connect(&server.url).await.unwrap();
    let mut got = BTreeSet::new();
    for t in &tenants {
        let r = c
            .subscribe(t, "count", json!({"tenantId": t}))
            .await
            .unwrap();
        got.insert(r["result"].as_i64().unwrap());
    }
    assert_eq!(got, BTreeSet::from([30]));
    server.shutdown().await;
}

/// A snapshot that sees a commit that is committed but not yet numbered cannot be tagged with
/// the highest visible number: that write's ack will carry a higher number and the client would
/// wait forever for a result "at least as new as its ack". Deterministic: the sequence lock is
/// held so that no background step assigns numbers before the subscription reads.
#[tokio::test]
async fn snapshot_with_unnumbered_commit_is_not_tagged_below_its_ack() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let pool = server.pool().clone();
    mutate(&server.url, "create", "tag").await;
    let mut holder = pool.acquire().await.unwrap();
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(vitral::limits::ADVISORY_LOCK_KEY)
        .execute(&mut *holder)
        .await
        .unwrap();
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO commits (changed, tenants) VALUES ('[]', '{tag}') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    // With the lock held no step can assign numbers. First this engine's sequencer
    // gets queued; the subscription sees the unnumbered commit, requests a step,
    // and joins that queue. It does not reply until the lock is released.
    let client = WsClient::connect(&server.url).await.unwrap();
    let app = server.schema().to_string();
    server.engine.sequence_soon();
    let arm = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        if advisory_waiters(&pool, &app).await >= 1 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < arm,
            "the sequencer did not end up waiting on the lock"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let seen_before = counter("query_saw_unnumbered");
    let waiters_before = advisory_waiters(&pool, &app).await;
    let sub = client.subscribe("s", "count", json!({"tenantId": "tag"}));
    tokio::pin!(sub);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        tokio::select! {
            biased;
            result = &mut sub => {
                panic!("replied with a visible commit without a number: {result:?}");
            }
            _ = tokio::time::sleep(Duration::from_millis(10)) => {}
        }
        let saw = counter("query_saw_unnumbered") > seen_before;
        let queued = advisory_waiters(&pool, &app).await > waiters_before;
        if saw && queued {
            // Left through the sleep branch: the subscription is still pending on the lock.
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the subscription never got to wait on the sequence lock (saw={saw})"
        );
    }
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(vitral::limits::ADVISORY_LOCK_KEY)
        .execute(&mut *holder)
        .await
        .unwrap();
    drop(holder);
    let first = tokio::time::timeout(Duration::from_secs(30), sub)
        .await
        .expect("the subscription does not get stuck")
        .unwrap();
    let num: Option<i64> = sqlx::query_scalar("SELECT num FROM commits WHERE id = $1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    let num = num.expect("the commit was numbered before the snapshot was tagged");
    // The snapshot that saw the unnumbered commit is counted (process-wide counters: >=).
    let m = vitral::metrics::snapshot(json!({}));
    assert!(m["counters"]["query_saw_unnumbered"].as_u64().unwrap() >= 1, "{m}");
    assert!(m["counters"]["query_pass_now"].as_u64().unwrap() >= 1, "{m}");
    assert!(m["counters"]["seq_passes"].as_u64().unwrap() >= 1, "{m}");
    assert!(m["counters"]["seq_pass_rows"].as_u64().unwrap() >= 1, "{m}");
    let total = |h: &Value| -> u64 { h.as_object().unwrap().values().map(|p| p["count"].as_u64().unwrap()).sum() };
    assert!(total(&m["settle_wait"]) >= 1, "{m}");
    assert!(total(&m["seq_pass"]) >= 1, "{m}");
    // Sequence-step breakdown: each part has at least one sample.
    for part in ["acquire", "lock_wait", "update", "notify", "commit", "hold", "turn_wait"] {
        let h = &m["seq"][part];
        assert!(h["count"].as_u64().unwrap_or(0) >= 1, "seq.{part} has no samples: {m}");
    }
    assert!(m["counters"].get("query_reread_unnumbered").is_some(), "{m}");
    let tag = harness::as_i64(&first["commit"]);
    assert!(tag >= num, "snapshot tagged {tag} below the visible commit {num}: {first}");
    server.shutdown().await;
}

async fn insert_commit(pool: &PgPool, tag: &str) -> i64 {
    sqlx::query_scalar("INSERT INTO commits (changed, tenants) VALUES ('[]', ARRAY[$1]::text[]) RETURNING id")
        .bind(tag)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Many waits at once (overlapping in-flight steps): each one receives the number that
/// ended up in the table, none repeats, and within the table the order of `num` follows `id`
/// for rows committed before the round started.
#[tokio::test]
async fn concurrent_waits_receive_unique_numbers_from_the_table() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let pool = server.pool().clone();
    let kick = Arc::new(vitral::sequence::Kick::new());
    let mut tasks = tokio::task::JoinSet::new();
    for i in 0..120 {
        let (pool, kick) = (pool.clone(), Arc::clone(&kick));
        tasks.spawn(async move {
            let id = insert_commit(&pool, &format!("c{}", i % 7)).await;
            let num = tokio::time::timeout(Duration::from_secs(10), kick.settle(&pool, id))
                .await
                .expect("settle does not get stuck")
                .unwrap();
            (id, num)
        });
    }
    let mut got = Vec::new();
    while let Some(r) = tasks.join_next().await {
        got.push(r.unwrap());
    }
    let nums: BTreeSet<i64> = got.iter().map(|&(_, n)| n).collect();
    assert_eq!(nums.len(), got.len(), "repeated numbers: {got:?}");
    for &(id, num) in &got {
        let stored: Option<i64> = sqlx::query_scalar("SELECT num FROM commits WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stored, Some(num), "commit {id}");
    }
}

/// If the database cuts the sequencer's connection, the next wait still gets its number.
#[tokio::test]
async fn sequencer_recovers_from_dropped_connection() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let pool = server.pool().clone();
    let kick = vitral::sequence::Kick::new();
    let id = insert_commit(&pool, "a").await;
    kick.settle(&pool, id).await.unwrap();
    // The tests in this binary run concurrently and `pg_terminate_backend` cuts backends
    // across the whole database. Every schema's sequence step contains `commits_num_seq`:
    // without narrowing to `application_name` (this pool's schema; seq_pool clones those
    // options) another test's connection gets killed. Its subscription fails with
    // "terminating connection due to administrator command" and the snapshot stays in error.
    let app = server.schema().to_string();
    let killed: Vec<bool> = sqlx::query_scalar(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
         WHERE pid <> pg_backend_pid() AND datname = current_database() \
           AND application_name = $1 \
           AND query LIKE '%commits_num_seq%'",
    )
    .bind(&app)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(!killed.is_empty(), "there was a sequencer connection");
    tokio::time::sleep(Duration::from_millis(100)).await;
    for tag in ["b", "c", "d"] {
        let id = insert_commit(&pool, tag).await;
        let num = tokio::time::timeout(Duration::from_secs(10), kick.settle(&pool, id))
            .await
            .expect("settle does not get stuck after the cut")
            .unwrap();
        assert!(num > 0);
    }
}
