//! The commit-time flush of an external write takes the engine's own advisory locks, in the
//! engine's order. These tests hold the scope lock by hand and ask for the exclusive one, so they
//! must not share a process with other tests (advisory locks span the whole database): this file
//! is its own binary, and everything is one test so its phases never overlap.
use std::time::Duration;

use sqlx::{Connection, PgConnection};
use vitral::extwrites::Config;
use vitral::harness::{self, TestServer};

async fn raw(server: &TestServer) -> PgConnection {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    let opts = vitral::db::options_for(&url, server.schema())
        .unwrap()
        .application_name("psql");
    PgConnection::connect_with(&opts).await.unwrap()
}

fn doc_sql(id: &str, tenant: &str) -> String {
    format!(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) VALUES \
         ('orders', '{id}', '{tenant}', '{{\"id\":\"{id}\",\"tenantId\":\"{tenant}\"}}', 1)"
    )
}

async fn ext_commits(server: &TestServer) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM commits WHERE origin = 'ext'")
        .fetch_one(server.pool())
        .await
        .unwrap()
}

/// What an engine commit of `tenants` holds between its validation and its COMMIT
/// (`mutate::lock_scope`: shared scope lock, then each tenant's lock in key order).
async fn engine_like(
    server: &TestServer,
    tenants: &[&str],
    pause: Duration,
) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = server.pool().begin().await.unwrap();
    let mut keys: Vec<i32> = tenants
        .iter()
        .map(|t| vitral::mutate::tenant_key(t))
        .collect();
    keys.sort_unstable();
    keys.dedup();
    sqlx::query("SELECT pg_advisory_xact_lock_shared(58234, 0)")
        .execute(&mut *tx)
        .await
        .unwrap();
    for key in keys {
        sqlx::query("SELECT pg_advisory_xact_lock(58235, $1)")
            .bind(key)
            .execute(&mut *tx)
            .await
            .unwrap();
        tokio::time::sleep(pause).await;
    }
    tx
}

#[tokio::test]
async fn the_flush_takes_the_engines_locks_in_the_engines_order() {
    // The limit on how often table-wide commits take the scope lock has its own tests.
    let mut cfg = Config::parse("orders").unwrap();
    cfg.wide_lock_min_ms = 0;
    let server = TestServer::start_ext(&harness::fixtures_dir().join("external"), cfg)
        .await
        .unwrap();

    // 1. A row-level external COMMIT waits for an engine commit of the same tenant, not of another.
    let held = engine_like(&server, &["A"], Duration::ZERO).await;
    let mut psql = raw(&server).await;
    let mut other = raw(&server).await;
    let a = doc_sql("w1", "A");
    let write = sqlx::raw_sql(&a).execute(&mut psql);
    tokio::pin!(write);
    tokio::select! {
        _ = &mut write => panic!("the external COMMIT should wait for tenant A's lock"),
        _ = tokio::time::sleep(Duration::from_millis(500)) => {}
    }
    assert_eq!(ext_commits(&server).await, 0);
    let b = doc_sql("w2", "B");
    tokio::time::timeout(
        Duration::from_secs(10),
        sqlx::raw_sql(&b).execute(&mut other),
    )
    .await
    .expect("another tenant's external write does not wait")
    .unwrap();
    held.commit().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), &mut write)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ext_commits(&server).await, 2);

    // 2. A table-wide external commit takes the exclusive scope lock: it waits for any engine
    // commit, whatever its tenant.
    let held = engine_like(&server, &["unrelated"], Duration::ZERO).await;
    let wide = "INSERT INTO documents (table_name, id, tenant_id, data, version) VALUES \
                ('orders', 'wide1', 'A', '{\"id\":\"wide1\",\"tenantId\":\"B\"}', 1)";
    let mut psql_wide = raw(&server).await;
    let write = sqlx::raw_sql(wide).execute(&mut psql_wide);
    tokio::pin!(write);
    tokio::select! {
        _ = &mut write => panic!("a table-wide external COMMIT should wait for the scope lock"),
        _ = tokio::time::sleep(Duration::from_millis(500)) => {}
    }
    held.commit().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), &mut write)
        .await
        .unwrap()
        .unwrap();
    let wide_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM commits WHERE origin = 'ext' AND wide")
            .fetch_one(server.pool())
            .await
            .unwrap();
    assert_eq!(wide_rows, 1);

    // 3. Lock order: tenants whose keys fall on both sides of 2^31 (negative and positive as a
    // signed integer), written together by an external transaction while an engine-style
    // committer takes the same two locks in the engine's order. A different order in the flush
    // would deadlock one of them; Postgres would abort it with an error.
    let negative = (0..)
        .map(|i| format!("neg-{i}"))
        .find(|t| vitral::mutate::tenant_key(t) < 0)
        .unwrap();
    let positive = (0..)
        .map(|i| format!("pos-{i}"))
        .find(|t| vitral::mutate::tenant_key(t) > 0)
        .unwrap();
    let mut psql_order = raw(&server).await;
    for round in 0..30 {
        let engine = async {
            let tx = engine_like(
                &server,
                &[negative.as_str(), positive.as_str()],
                Duration::from_millis(15),
            )
            .await;
            tx.commit().await.unwrap();
        };
        let external = async {
            let mut tx = psql_order.begin().await.unwrap();
            // The statement order is the opposite of the lock order on purpose.
            sqlx::raw_sql(&doc_sql(&format!("p{round}"), &positive))
                .execute(&mut *tx)
                .await
                .unwrap();
            sqlx::raw_sql(&doc_sql(&format!("n{round}"), &negative))
                .execute(&mut *tx)
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(5)).await;
            tx.commit()
                .await
                .unwrap_or_else(|err| panic!("round {round}: {err}"));
        };
        tokio::join!(engine, external);
    }
    server.shutdown().await;
}
