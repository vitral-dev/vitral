//! Batched import: each batch in its own transaction with its own commit, and if it is cut short,
//! the same command with the same zip resumes from `import_progress` without rewriting what is
//! already there.
use vitral::harness::{self, TestServer};
use vitral::transfer::{self, IMPORT_BATCH, ImportMode};

async fn seed(server: &TestServer, tenant: &str, n: usize) {
    sqlx::query(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) \
         SELECT 'items', id, $2, jsonb_build_object('id', id, 'tenantId', $2, 'k', g), 1 \
         FROM (SELECT g, $2 || lpad(g::text, 6, '0') AS id FROM generate_series(1, $1) g) s",
    )
    .bind(n as i64)
    .bind(tenant)
    .execute(server.pool())
    .await
    .unwrap();
}

async fn count(server: &TestServer, tenant: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM documents WHERE table_name = 'items' AND tenant_id = $1")
        .bind(tenant)
        .fetch_one(server.pool())
        .await
        .unwrap()
}

async fn progress(server: &TestServer) -> Vec<(String, i64)> {
    sqlx::query_as("SELECT phase, line FROM import_progress")
        .fetch_all(server.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn imports_in_batches_and_resumes_where_it_stopped() {
    let n = IMPORT_BATCH * 2 + 37;
    let src = TestServer::start(&harness::scenes_dir(), false).await.unwrap();
    seed(&src, "A", n).await;
    let zip = std::env::temp_dir().join(format!("vitral-import-{}.zip", ulid::Ulid::new()));
    transfer::export(&src.engine, &zip, Some("A")).await.unwrap();
    src.shutdown().await;

    let dst = TestServer::start(&harness::scenes_dir(), false).await.unwrap();
    // A document that already exists in the second batch: the first batch stays written and the
    // progress row points at its end.
    let clash = format!("A{:06}", IMPORT_BATCH + 10);
    sqlx::query(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) \
         VALUES ('items', $1, 'A', jsonb_build_object('id', $1, 'tenantId', 'A'), 1)",
    )
    .bind(&clash)
    .execute(dst.pool())
    .await
    .unwrap();
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM commits").fetch_one(dst.pool()).await.unwrap();
    let err = transfer::import(&dst.engine, &zip, None, ImportMode::Append, None).await.unwrap_err();
    assert!(err.contains("already exists"), "{err}");
    assert_eq!(count(&dst, "A").await, IMPORT_BATCH as i64 + 1);
    assert_eq!(progress(&dst).await, vec![("insert".to_string(), IMPORT_BATCH as i64)]);

    // With the clash removed, the same command resumes from the second batch (if it started from
    // scratch, it would clash with the first).
    sqlx::query("DELETE FROM documents WHERE table_name = 'items' AND id = $1")
        .bind(&clash)
        .execute(dst.pool())
        .await
        .unwrap();
    let s = transfer::import(&dst.engine, &zip, None, ImportMode::Append, None).await.unwrap();
    assert_eq!(s.tables, vec![("items".to_string(), n)]);
    assert_eq!(count(&dst, "A").await, n as i64);
    assert!(progress(&dst).await.is_empty());
    // One commit per batch, not one giant commit.
    let after: i64 = sqlx::query_scalar("SELECT count(*) FROM commits").fetch_one(dst.pool()).await.unwrap();
    assert_eq!(after - before, 3);

    // Batched --replace: deletes A's data (including what isn't in the zip) and leaves B alone.
    seed(&dst, "B", 5).await;
    sqlx::query(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) \
         VALUES ('items', 'Azz', 'A', '{\"id\":\"Azz\",\"tenantId\":\"A\"}', 1)",
    )
    .execute(dst.pool())
    .await
    .unwrap();
    transfer::import(&dst.engine, &zip, None, ImportMode::Replace, None).await.unwrap();
    assert_eq!(count(&dst, "A").await, n as i64);
    assert_eq!(count(&dst, "B").await, 5);
    assert!(progress(&dst).await.is_empty());
    let _ = std::fs::remove_file(&zip);
    dst.shutdown().await;
}
