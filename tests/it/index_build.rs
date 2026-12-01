//! Building indexes at startup over documents that already existed: in batches, with a cursor to
//! resume if cut short, without locking the table, and with batched deletes when the index is
//! removed.
use std::time::Duration;

use vitral::harness::{self, TestServer};
use vitral::indexes::{self, BUILD_BATCH};
use serde_json::Value;

fn decl(fields: &[&str]) -> Vec<(String, String, Vec<String>)> {
    vec![(
        "items".into(),
        "by_k".into(),
        fields.iter().map(|f| f.to_string()).collect(),
    )]
}

async fn seed(server: &TestServer, n: i64) {
    sqlx::query(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) \
         SELECT 'items', id, 'tA', jsonb_build_object('id', id, 'tenantId', 'tA', 'k', g % 13, 'j', 'x' || g), 1 \
         FROM (SELECT g, 'i' || lpad(g::text, 8, '0') AS id FROM generate_series(1, $1) g) s",
    )
    .bind(n)
    .execute(server.pool())
    .await
    .unwrap();
}

/// The entries are exactly the keys of each document for those fields.
async fn assert_entries(server: &TestServer, fields: &[&str], n: i64) {
    let fields: Vec<String> = fields.iter().map(|f| f.to_string()).collect();
    let docs: Vec<(String, Value)> =
        sqlx::query_as("SELECT id, data FROM documents WHERE table_name = 'items' ORDER BY id")
            .fetch_all(server.pool())
            .await
            .unwrap();
    let mut want: Vec<(Vec<u8>, String)> = docs
        .iter()
        .map(|(id, data)| (indexes::doc_key(&fields, data, id), id.clone()))
        .collect();
    want.sort();
    let got: Vec<(Vec<u8>, String)> = sqlx::query_as(
        "SELECT key, doc_id FROM index_entries WHERE table_name = 'items' AND index_name = 'by_k' ORDER BY key",
    )
    .fetch_all(server.pool())
    .await
    .unwrap();
    assert_eq!(got.len() as i64, n);
    assert_eq!(got, want);
    let (ready, cursor): (bool, Option<String>) = sqlx::query_as(
        "SELECT ready, build_cursor FROM index_defs WHERE table_name = 'items' AND index_name = 'by_k'",
    )
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert!(ready);
    assert_eq!(cursor, None);
}

#[tokio::test]
async fn builds_in_batches_resumes_from_cursor_changes_fields_and_deletes() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let n = BUILD_BATCH * 2 + 5;
    seed(&server, n).await;
    indexes::prepare(server.pool(), &decl(&["k"]))
        .await
        .unwrap();
    assert_entries(&server, &["k"], n).await;

    // Cut off halfway: what comes before the cursor is not written again.
    let cursor = format!("i{:08}", BUILD_BATCH + 1);
    sqlx::query("DELETE FROM index_entries WHERE table_name = 'items' AND doc_id > $1")
        .bind(&cursor)
        .execute(server.pool())
        .await
        .unwrap();
    sqlx::query(
        "UPDATE index_defs SET ready = false, build_cursor = $1 WHERE table_name = 'items'",
    )
    .bind(&cursor)
    .execute(server.pool())
    .await
    .unwrap();
    indexes::prepare(server.pool(), &decl(&["k"]))
        .await
        .unwrap();
    assert_entries(&server, &["k"], n).await;

    // Different fields: new keys for every document, none of the old ones.
    indexes::prepare(server.pool(), &decl(&["k", "j"]))
        .await
        .unwrap();
    assert_entries(&server, &["k", "j"], n).await;

    // No longer declared: entries and definition are deleted.
    indexes::prepare(server.pool(), &[]).await.unwrap();
    let left: i64 =
        sqlx::query_scalar("SELECT count(*) FROM index_entries WHERE table_name = 'items'")
            .fetch_one(server.pool())
            .await
            .unwrap();
    let defs: i64 =
        sqlx::query_scalar("SELECT count(*) FROM index_defs WHERE table_name = 'items'")
            .fetch_one(server.pool())
            .await
            .unwrap();
    assert_eq!((left, defs), (0, 0));
    server.shutdown().await;
}

#[tokio::test]
async fn build_does_not_wait_for_open_write_on_another_table() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    seed(&server, 50).await;
    // A live (uncommitted) write on `documents`: previously, `LOCK TABLE documents IN
    // EXCLUSIVE MODE` waited for it to finish and stalled every other write behind it.
    let mut open = server.pool().begin().await.unwrap();
    sqlx::query(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) \
         VALUES ('other', 'o1', 'tB', '{\"id\":\"o1\",\"tenantId\":\"tB\"}', 1)",
    )
    .execute(&mut *open)
    .await
    .unwrap();
    tokio::time::timeout(
        Duration::from_secs(10),
        indexes::prepare(server.pool(), &decl(&["k"])),
    )
    .await
    .expect("the build must not wait for the open write")
    .unwrap();
    open.rollback().await.unwrap();
    assert_entries(&server, &["k"], 50).await;
    server.shutdown().await;
}

#[tokio::test]
async fn dropping_large_index_goes_by_ranges_and_leaves_others_alone() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    // Several delete batches (each BUILD_BATCH * 5), with an empty key at the start.
    let n = BUILD_BATCH * 5 * 3 + 7;
    sqlx::query(
        "INSERT INTO index_defs (table_name, index_name, fields) VALUES ('items', 'by_k', '[\"k\"]')",
    )
    .execute(server.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO index_entries (table_name, index_name, key, doc_id) \
         SELECT 'items', 'by_k', CASE WHEN g = 1 THEN ''::bytea ELSE int8send(g) END, 'i' || g \
         FROM generate_series(1, $1) g \
         UNION ALL SELECT 'items', 'by_z', int8send(g), 'z' || g FROM generate_series(1, 3) g",
    )
    .bind(n)
    .execute(server.pool())
    .await
    .unwrap();
    indexes::prepare(server.pool(), &[]).await.unwrap();
    let left: Vec<(String, i64)> = sqlx::query_as(
        "SELECT index_name, count(*) FROM index_entries WHERE table_name = 'items' GROUP BY 1",
    )
    .fetch_all(server.pool())
    .await
    .unwrap();
    assert_eq!(left, vec![("by_z".to_string(), 3)]);
    server.shutdown().await;
}
