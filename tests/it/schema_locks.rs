//! Applying the schema at startup does not queue writes behind a long transaction. An
//! `ALTER TABLE … ADD COLUMN IF NOT EXISTS` requests ACCESS EXCLUSIVE even when the column already
//! exists: with an `export` reading `commits`, any `vitral migrate`/`keys`/`import` (they all apply
//! the schema) left every mutation waiting until the export finished.
use std::time::Duration;

use sqlx::PgPool;
use tokio::task::JoinHandle;
use vitral::db;
use vitral::harness::{self, TestServer};

async fn commits_waiters(pool: &PgPool) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*)::bigint FROM pg_locks l \
         JOIN pg_class c ON c.oid = l.relation \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = current_schema() \
           AND c.relname = 'commits' \
           AND NOT l.granted",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn insert_waiting(pool: &PgPool) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*)::bigint FROM pg_stat_activity \
         WHERE datname = current_database() \
           AND pid <> pg_backend_pid() \
           AND wait_event_type = 'Lock' \
           AND query LIKE 'INSERT INTO commits%' \
           AND application_name = current_setting('application_name')",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

fn spawn_insert(pool: PgPool) -> JoinHandle<()> {
    tokio::spawn(async move {
        sqlx::query("INSERT INTO commits (changed, tenants) VALUES ('[]', '{}')")
            .execute(&pool)
            .await
            .unwrap();
    })
}

/// The INSERT finishes while the reader is still open. If it were queued behind an
/// `ACCESS EXCLUSIVE` request, it couldn't commit until that request released the lock.
async fn insert_finishes_while_held(server: &TestServer) {
    let insert = spawn_insert(server.pool().clone());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        if insert.is_finished() {
            insert.await.unwrap();
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the write did not finish while the commits reader was still open"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Waits until the schema is requesting a lock on `commits` that the reader won't release.
async fn wait_schema_blocked(pool: &PgPool, apply: &JoinHandle<Result<(), String>>) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        assert!(!apply.is_finished(), "the ALTER went through with the reader open");
        if commits_waiters(pool).await > 0 {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the schema never requested the commits lock"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A write may end up behind the ALTER attempt in progress, but that attempt gives up on
/// `lock_timeout`. If the write stays in `Lock` longer than that limit (plus a margin for
/// Postgres to abort the attempt), the lock is not being released.
async fn insert_not_stuck_behind_schema(server: &TestServer) {
    let pool = server.pool().clone();
    let insert = spawn_insert(pool.clone());
    let limit = Duration::from_millis(db::SCHEMA_LOCK_TIMEOUT_MS + 1500);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut waiting_since: Option<tokio::time::Instant> = None;
    // A single poll without the wait doesn't reset the clock: `pg_stat_activity` sometimes
    // hides it for an instant. When the ALTER gives up, it waits >= 250 ms before retrying:
    // three empty polls in a row do mark that break.
    let mut misses = 0u32;
    loop {
        if insert.is_finished() {
            insert.await.unwrap();
            return;
        }
        if insert_waiting(&pool).await > 0 {
            misses = 0;
            let since = waiting_since.get_or_insert_with(tokio::time::Instant::now);
            assert!(
                since.elapsed() < limit,
                "a write is still on the lock after {limit:?} (lock_timeout did not release the ALTER)"
            );
        } else {
            misses += 1;
            if misses >= 3 {
                waiting_since = None;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the write did not finish with the reader open"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn same_schema_takes_no_locks() {
    let server = TestServer::start(&harness::scenes_dir(), false).await.unwrap();
    let hash: String = sqlx::query_scalar("SELECT hash FROM schema_state WHERE name = 'schema'")
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(hash, db::schema_hash());
    // A long reader on commits (like export) doesn't hold up a second startup.
    let mut reader = server.pool().begin().await.unwrap();
    sqlx::query("SELECT count(*) FROM commits")
        .execute(&mut *reader)
        .await
        .unwrap();
    let apply = tokio::spawn({
        let pool = server.pool().clone();
        async move { db::apply_schema(&pool).await }
    });
    tokio::time::timeout(Duration::from_secs(30), apply)
        .await
        .expect("with no schema changes there is nothing to wait for")
        .unwrap()
        .unwrap();
    insert_finishes_while_held(&server).await;
    reader.commit().await.unwrap();
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn new_schema_waits_with_timeout_and_retries() {
    let server = TestServer::start(&harness::scenes_dir(), false).await.unwrap();
    sqlx::query("UPDATE schema_state SET hash = 'old'").execute(server.pool()).await.unwrap();
    let mut reader = server.pool().begin().await.unwrap();
    sqlx::query("SELECT count(*) FROM commits").execute(&mut *reader).await.unwrap();
    let pool = server.pool().clone();
    let apply = tokio::spawn(async move { db::apply_schema(&pool).await });
    // Each write starts with the ALTER already waiting. Otherwise it could slip into the
    // pause between retries and not measure the limit at all.
    for _ in 0..4 {
        assert!(
            !apply.is_finished(),
            "the ALTER cannot go through with the reader open"
        );
        wait_schema_blocked(server.pool(), &apply).await;
        insert_not_stuck_behind_schema(&server).await;
    }
    assert!(
        !apply.is_finished(),
        "the ALTER cannot go through with the reader open"
    );
    reader.commit().await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), apply)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let hash: String = sqlx::query_scalar("SELECT hash FROM schema_state WHERE name = 'schema'")
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(hash, db::schema_hash());
    server.shutdown().await;
}
