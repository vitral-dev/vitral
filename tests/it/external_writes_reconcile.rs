//! Rows written straight to Postgres also keep `index_entries`, `search_index` and `vectors` in
//! step, so `withIndex`, search and vector reads converge (`src/extreconcile.rs`). Each test
//! starts its own engine in its own schema with an explicit configuration.
//!
//! The vector tests need the pgvector extension, like `vectors.rs`.
use std::time::Duration;

use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use vitral::access::Mode;
use vitral::deploy::ScenesSource;
use vitral::extwrites::Config;
use vitral::harness::{self, TestServer, WsClient};
use vitral::metrics::{Counter, counter};
use vitral::subscribe::Engine;

use super::common::wait_until;
use super::external_writes::{WAIT, count, dir, ext_commits, ids, quiesce, raw, run, start, wait_ids};

/// `INSERT` of one `items` document (the table has an index and a search index).
fn item_sql(id: &str, tenant: &str, kind: &str, title: &str) -> String {
    let doc = json!({"id": id, "tenantId": tenant, "kind": kind, "title": title})
        .to_string()
        .replace('\'', "''");
    format!(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) \
         VALUES ('items', '{id}', '{tenant}', '{doc}', 1)"
    )
}

async fn sub(c: &WsClient, id: &str, func: &str, args: Value) -> Value {
    let first = c.subscribe(id, func, args).await.unwrap();
    assert_eq!(first["type"], "result", "{first}");
    first
}

/// Polls until the count query returns `want`.
async fn wait_count(pool: &PgPool, sql: &str, want: i64) {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let got = count(pool, sql).await;
        if got == want {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "{sql}: wanted {want}, got {got}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Announces a change to `notes` (it must be captured; it has nothing derived, so nothing is rebuilt)
/// for a tenant nobody reads, and waits until the reconciler's cursor is past it. Numbers follow the
/// order of the commits: every earlier commit was in reach of that pass or of one before it. Once
/// per server.
async fn fence(pool: &PgPool, psql: &mut PgConnection) {
    run(psql, "SELECT vitral_ext_hint('notes', 'fence')").await;
    let passed = "SELECT count(*) FROM ext_reconcile_state WHERE cursor >= \
                  (SELECT num FROM commits WHERE origin = 'ext-hint' AND tenants = '{fence}')";
    wait_count(pool, passed, 1).await;
}

/// Waits until the reconciler has made a whole pass that found nothing to do. A pass like that
/// renews `scanned_at` when it is over a minute old. The first round may be served by a pass that
/// was already running; the second one starts after it.
async fn idle_pass(pool: &PgPool) {
    for _ in 0..2 {
        sqlx::query("UPDATE ext_reconcile_state SET scanned_at = now() - interval '2 minutes'")
            .execute(pool)
            .await
            .unwrap();
        wait_until("the reconciler made a pass", || async {
            count(
                pool,
                "SELECT count(*) FROM ext_reconcile_state WHERE scanned_at > now() - interval '1 minute'",
            )
            .await
                == 1
        })
        .await;
    }
}

const ENTRIES: &str = "SELECT count(*) FROM index_entries WHERE table_name = 'items'";
const SEARCH_ROWS: &str = "SELECT count(*) FROM search_index WHERE table_name = 'items'";
const CURSOR_AT_NEWEST: &str = "SELECT count(*) FROM ext_reconcile_state \
     WHERE cursor > 0 AND cursor = (SELECT max(num) FROM commits WHERE origin = 'ext')";

async fn reconcile_commits(pool: &PgPool) -> i64 {
    count(pool, "SELECT count(*) FROM commits WHERE origin = 'ext-reconcile'").await
}

/// Advisory locks of the reconciler held for this schema: 1 while an engine is the reconciler.
async fn leader_locks(pool: &PgPool, schema: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND classid = 58237 \
         AND objsubid = 2 AND objid = hashtext($1::text)::oid",
    )
    .bind(schema)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn wait_leader(pool: &PgPool, schema: &str, want: i64) {
    let deadline = tokio::time::Instant::now() + WAIT;
    while leader_locks(pool, schema).await != want {
        assert!(
            tokio::time::Instant::now() < deadline,
            "leader locks never reached {want}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// A second engine on the schema of `server`, with the capture configured as given.
async fn boot_second(server: &TestServer, ext: Config) -> std::sync::Arc<Engine> {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL");
    let app = format!("{}-second", vitral::extwrites::ENGINE_APP);
    let (pool, _) = vitral::db::pool_for_app(&url, server.schema(), &app)
        .await
        .unwrap();
    Engine::boot_with_ext(
        pool,
        &dir(),
        false,
        server.file_root.clone(),
        Mode::Enforce,
        ScenesSource::Dir,
        ext,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn raw_writes_keep_the_index_current_and_a_with_index_query_converges() {
    // `notes` is only for the fence at the end.
    let server = start("items,notes").await;
    let pool = server.pool();
    let c = WsClient::connect(&server.url).await.unwrap();
    assert!(ids(&sub(&c, "x", "itemsByKind", json!({"tenantId": "A", "kind": "x"})).await).is_empty());
    sub(&c, "y", "itemsByKind", json!({"tenantId": "A", "kind": "y"})).await;
    sub(&c, "other", "itemsByKind", json!({"tenantId": "B", "kind": "x"})).await;
    let mut psql = raw(&server).await;

    run(&mut psql, &item_sql("i1", "A", "x", "first")).await;
    wait_ids(&c, "x", &["i1"]).await;
    assert_eq!(
        count(pool, &format!("{ENTRIES} AND doc_id = 'i1'")).await,
        1,
        "the insert was indexed"
    );

    run(
        &mut psql,
        "UPDATE documents SET data = jsonb_set(data, '{kind}', '\"y\"') \
         WHERE table_name = 'items' AND id = 'i1'",
    )
    .await;
    wait_ids(&c, "x", &[]).await;
    wait_ids(&c, "y", &["i1"]).await;
    assert_eq!(
        count(pool, &format!("{ENTRIES} AND doc_id = 'i1'")).await,
        1,
        "the old key was replaced, not kept next to the new one"
    );

    run(
        &mut psql,
        "DELETE FROM documents WHERE table_name = 'items' AND id = 'i1'",
    )
    .await;
    wait_ids(&c, "y", &[]).await;
    wait_count(pool, ENTRIES, 0).await;

    // The reconcile commits stop: they are not walked themselves.
    wait_count(pool, CURSOR_AT_NEWEST, 1).await;
    let settled = reconcile_commits(pool).await;
    assert!(settled >= 3, "one per statement at least: {settled}");
    fence(pool, &mut psql).await;
    quiesce(&server, &c).await;
    assert_eq!(reconcile_commits(pool).await, settled);

    // Tenant B read nothing of tenant A's: no re-run, from either commit.
    assert_eq!(c.results("other").len(), 1, "{:?}", c.messages("other"));
    assert!(counter(Counter::ExtReconciledDocs) >= 3);
    server.shutdown().await;
}

#[tokio::test]
async fn raw_update_of_a_searchable_field_moves_the_search_result() {
    let server = start("items").await;
    let pool = server.pool();
    let c = WsClient::connect(&server.url).await.unwrap();
    sub(&c, "old", "searchItems", json!({"tenantId": "A", "text": "manzana"})).await;
    sub(&c, "new", "searchItems", json!({"tenantId": "A", "text": "pera"})).await;
    let mut psql = raw(&server).await;

    run(&mut psql, &item_sql("s1", "A", "x", "manzana roja")).await;
    wait_ids(&c, "old", &["s1"]).await;
    wait_ids(&c, "new", &[]).await;

    run(
        &mut psql,
        "UPDATE documents SET data = jsonb_set(data, '{title}', '\"pera verde\"') \
         WHERE table_name = 'items' AND id = 's1'",
    )
    .await;
    wait_ids(&c, "old", &[]).await;
    wait_ids(&c, "new", &["s1"]).await;
    assert_eq!(count(pool, SEARCH_ROWS).await, 1);

    run(
        &mut psql,
        "DELETE FROM documents WHERE table_name = 'items' AND id = 's1'",
    )
    .await;
    wait_ids(&c, "new", &[]).await;
    wait_count(pool, SEARCH_ROWS, 0).await;
    server.shutdown().await;
}

#[tokio::test]
async fn a_row_moved_to_another_tenant_leaves_the_old_tenants_search_empty() {
    let server = start("items").await;
    let c = WsClient::connect(&server.url).await.unwrap();
    sub(&c, "old", "searchItems", json!({"tenantId": "A", "text": "manzana"})).await;
    sub(&c, "new", "searchItems", json!({"tenantId": "B", "text": "manzana"})).await;
    sub(&c, "by-kind", "itemsByKind", json!({"tenantId": "A", "kind": "x"})).await;
    let mut psql = raw(&server).await;

    run(&mut psql, &item_sql("mv", "A", "x", "manzana roja")).await;
    wait_ids(&c, "old", &["mv"]).await;
    wait_ids(&c, "by-kind", &["mv"]).await;

    // One small statement: a row-level change that names both tenants.
    run(
        &mut psql,
        "UPDATE documents SET tenant_id = 'B', data = jsonb_set(data, '{tenantId}', '\"B\"') \
         WHERE table_name = 'items' AND id = 'mv'",
    )
    .await;
    wait_ids(&c, "new", &["mv"]).await;
    wait_ids(&c, "old", &[]).await;
    wait_ids(&c, "by-kind", &[]).await;

    // The end state alone could also come from tenant A being re-run by some other commit. The
    // reconcile commit that follows the update must name tenant A itself.
    quiesce(&server, &c).await;
    let announced = count(
        server.pool(),
        "SELECT count(*) FROM commits WHERE origin = 'ext-reconcile' \
         AND num > (SELECT max(num) FROM commits WHERE origin = 'ext') \
         AND 'A' = ANY(tenants)",
    )
    .await;
    assert!(announced > 0, "the old tenant was not announced after the move");
    server.shutdown().await;
}

/// A trigger makes the sync of one document fail every time, with an error that is not about its
/// content. After a few passes it is quarantined: the documents around it are indexed, the cursor
/// reaches the newest commit, and a later successful sync takes it out again.
#[tokio::test]
async fn a_document_that_keeps_failing_is_quarantined_and_the_others_carry_on() {
    let mut cfg = Config::parse("items").unwrap();
    cfg.quarantine_after = 3;
    let server = TestServer::start_ext(&dir(), cfg).await.unwrap();
    let pool = server.pool();
    let c = WsClient::connect(&server.url).await.unwrap();
    sub(&c, "found", "searchItems", json!({"tenantId": "A", "text": "manzana"})).await;
    sub(&c, "by-y", "itemsByKind", json!({"tenantId": "A", "kind": "y"})).await;
    let mut psql = raw(&server).await;
    let quarantined = counter(Counter::ExtReconcileQuarantined);

    let rows: Vec<String> = [("q1", "uno"), ("q2", "dos"), ("q3", "tres")]
        .iter()
        .map(|(id, word)| {
            let doc = json!({"id": id, "tenantId": "A", "kind": "x", "title": format!("manzana {word}")})
                .to_string()
                .replace('\'', "''");
            format!("('items', '{id}', 'A', '{doc}', 1)")
        })
        .collect();
    run(
        &mut psql,
        &format!(
            "INSERT INTO documents (table_name, id, tenant_id, data, version) VALUES {}",
            rows.join(", ")
        ),
    )
    .await;
    assert_eq!(ext_commits(pool).await, 1, "one statement, one commit");

    // All three are indexed first, so that "its entries are left as they were" is observable.
    wait_ids(&c, "found", &["q1", "q2", "q3"]).await;
    wait_count(pool, CURSOR_AT_NEWEST, 1).await;
    quiesce(&server, &c).await;
    assert_eq!(count(pool, ENTRIES).await, 3);
    let q2_entries = count(pool, &format!("{ENTRIES} AND doc_id = 'q2'")).await;
    assert!(q2_entries > 0);
    let errors = counter(Counter::ExtReconcileErrors);

    // Now the sync of q2 fails every time, with an error that is not about its content. One
    // statement moves all three documents to another kind.
    run(
        &mut psql,
        "CREATE FUNCTION quarantine_probe() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN RAISE EXCEPTION 'probe' USING ERRCODE = 'XX000'; END $$; \
         CREATE TRIGGER quarantine_probe BEFORE INSERT ON index_entries \
         FOR EACH ROW WHEN (NEW.doc_id = 'q2') EXECUTE FUNCTION quarantine_probe()",
    )
    .await;
    run(
        &mut psql,
        "UPDATE documents SET data = jsonb_set(data, '{kind}', '\"y\"') \
         WHERE table_name = 'items'",
    )
    .await;

    wait_ids(&c, "by-y", &["q1", "q3"]).await;
    let skipped = "SELECT count(*) FROM ext_reconcile_skipped \
                   WHERE table_name = 'items' AND id = 'q2' AND attempts >= 3";
    wait_count(pool, skipped, 1).await;
    wait_count(pool, CURSOR_AT_NEWEST, 1).await;
    assert_eq!(count(pool, ENTRIES).await, 3);
    // Not cleared, not rewritten: still the entries of the old row.
    assert_eq!(count(pool, &format!("{ENTRIES} AND doc_id = 'q2'")).await, q2_entries);
    assert_eq!(count(pool, SEARCH_ROWS).await, 3);
    assert_eq!(counter(Counter::ExtReconcileQuarantined), quarantined + 1);
    assert!(counter(Counter::ExtReconcileErrors) >= errors + 2, "the passes before it failed");

    // It stays quiet: the cursor is at the newest commit and nothing retries the document.
    let attempts = count(pool, "SELECT attempts::bigint FROM ext_reconcile_skipped").await;
    assert_eq!(attempts, 3, "one count per pass, none extra for the pass that quarantined it");
    idle_pass(pool).await;
    assert_eq!(
        count(pool, "SELECT attempts::bigint FROM ext_reconcile_skipped").await,
        attempts
    );
    assert_eq!(counter(Counter::ExtReconcileQuarantined), quarantined + 1);

    // A later commit that names it while it still fails is tried and counted, and the pass
    // does not fail: the cursor reaches the new commit.
    let errors = counter(Counter::ExtReconcileErrors);
    run(
        &mut psql,
        "UPDATE documents SET data = jsonb_set(data, '{title}', '\"manzana dos bis\"') \
         WHERE table_name = 'items' AND id = 'q2'",
    )
    .await;
    wait_count(
        pool,
        "SELECT count(*) FROM ext_reconcile_skipped WHERE attempts > 3",
        1,
    )
    .await;
    wait_count(pool, CURSOR_AT_NEWEST, 1).await;
    assert_eq!(counter(Counter::ExtReconcileErrors), errors, "the pass did not fail");
    assert_eq!(counter(Counter::ExtReconcileQuarantined), quarantined + 1);

    // The row is fixed (here: the trigger goes away) and written again: the next sync succeeds.
    run(&mut psql, "DROP TRIGGER quarantine_probe ON index_entries").await;
    run(
        &mut psql,
        "UPDATE documents SET data = jsonb_set(data, '{title}', '\"manzana dos bis\"') \
         WHERE table_name = 'items' AND id = 'q2'",
    )
    .await;
    wait_ids(&c, "by-y", &["q1", "q2", "q3"]).await;
    wait_count(pool, "SELECT count(*) FROM ext_reconcile_skipped", 0).await;
    assert_eq!(count(pool, ENTRIES).await, 3);
    server.shutdown().await;
}

/// Needs pgvector. One statement writes three rows: the middle one has the wrong dimension.
#[tokio::test]
async fn a_valid_vector_is_found_and_an_invalid_one_is_counted_without_stopping_the_batch() {
    let dir = harness::fixtures_dir().join("external_vectors");
    let server = TestServer::start_ext(&dir, Config::parse("chunks").unwrap())
        .await
        .unwrap();
    let pool = server.pool();
    let c = WsClient::connect(&server.url).await.unwrap();
    sub(&c, "near", "near", json!({"tenantId": "A", "vector": [1, 0, 0]})).await;
    let mut psql = raw(&server).await;
    let before = counter(Counter::ExtReconcileInvalidDocs);

    let chunk = |id: &str, embedding: Value| {
        json!({"id": id, "tenantId": "A", "kind": "k", "embedding": embedding})
            .to_string()
            .replace('\'', "''")
    };
    run(
        &mut psql,
        &format!(
            "INSERT INTO documents (table_name, id, tenant_id, data, version) VALUES \
             ('chunks', 'c1', 'A', '{}', 1), ('chunks', 'c2', 'A', '{}', 1), ('chunks', 'c3', 'A', '{}', 1)",
            chunk("c1", json!([1, 0, 0])),
            chunk("c2", json!([1, 0])),
            chunk("c3", json!([0, 1, 0])),
        ),
    )
    .await;
    wait_ids(&c, "near", &["c1", "c3"]).await;
    assert_eq!(
        count(pool, "SELECT count(*) FROM vectors WHERE id = 'c2'").await,
        0,
        "no entry for the invalid vector"
    );
    assert_eq!(count(pool, "SELECT count(*) FROM vectors").await, 2);
    assert!(counter(Counter::ExtReconcileInvalidDocs) > before);
    // The rest of the invalid document is indexed: it is not dropped from the index.
    assert_eq!(
        count(pool, "SELECT count(*) FROM index_entries WHERE doc_id = 'c2'").await,
        1
    );

    // A valid vector made invalid leaves no stale entry; made valid again it is found again.
    run(
        &mut psql,
        "UPDATE documents SET data = jsonb_set(data, '{embedding}', '[1, 0]') \
         WHERE table_name = 'chunks' AND id = 'c1'",
    )
    .await;
    wait_ids(&c, "near", &["c3"]).await;
    assert_eq!(
        count(pool, "SELECT count(*) FROM vectors WHERE id = 'c1'").await,
        0
    );
    run(
        &mut psql,
        "UPDATE documents SET data = jsonb_set(data, '{embedding}', '[0, 0, 1]') \
         WHERE table_name = 'chunks' AND id = 'c1'",
    )
    .await;
    wait_ids(&c, "near", &["c1", "c3"]).await;
    server.shutdown().await;
}

/// Needs pgvector: a statement over the row cap rebuilds the table's vectors too.
#[tokio::test]
async fn a_coarse_change_rebuilds_vectors_and_removes_those_of_deleted_documents() {
    let dir = harness::fixtures_dir().join("external_vectors");
    let mut cfg = Config::parse("chunks").unwrap();
    cfg.stmt_row_cap = 2;
    let server = TestServer::start_ext(&dir, cfg).await.unwrap();
    let pool = server.pool();
    let c = WsClient::connect(&server.url).await.unwrap();
    sub(&c, "near", "near", json!({"tenantId": "A", "vector": [1, 0, 0]})).await;
    let mut psql = raw(&server).await;
    run(
        &mut psql,
        "INSERT INTO documents (table_name, id, tenant_id, data, version) \
         SELECT 'chunks', 'v' || n, 'A', jsonb_build_object('id', 'v' || n, 'tenantId', 'A', \
                'kind', 'k', 'embedding', jsonb_build_array(1, n, 0)), 1 \
         FROM generate_series(1, 5) n",
    )
    .await;
    wait_ids(&c, "near", &["v1", "v2", "v3", "v4", "v5"]).await;
    run(&mut psql, "DELETE FROM documents WHERE table_name = 'chunks'").await;
    wait_ids(&c, "near", &[]).await;
    wait_count(pool, "SELECT count(*) FROM vectors", 0).await;
    server.shutdown().await;
}

#[tokio::test]
async fn a_statement_over_the_row_cap_converges_through_a_table_rebuild() {
    let mut cfg = Config::parse("items").unwrap();
    cfg.stmt_row_cap = 2;
    let server = TestServer::start_ext(&dir(), cfg).await.unwrap();
    let pool = server.pool();
    let c = WsClient::connect(&server.url).await.unwrap();
    sub(&c, "x", "itemsByKind", json!({"tenantId": "A", "kind": "x"})).await;
    sub(&c, "y", "itemsByKind", json!({"tenantId": "A", "kind": "y"})).await;
    let mut psql = raw(&server).await;
    let resyncs = counter(Counter::ExtReconcileResyncs);

    run(
        &mut psql,
        "INSERT INTO documents (table_name, id, tenant_id, data, version) \
         SELECT 'items', 'g' || n, 'A', jsonb_build_object('id', 'g' || n, 'tenantId', 'A', \
                'kind', 'x', 'title', 'item ' || n), 1 \
         FROM generate_series(1, 6) n",
    )
    .await;
    let coarse: String = sqlx::query_scalar(
        "SELECT changed -> 0 ->> 'id' FROM commits WHERE origin = 'ext' ORDER BY id LIMIT 1",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(coarse, "*", "the statement was recorded as a coarse change");
    wait_ids(&c, "x", &["g1", "g2", "g3", "g4", "g5", "g6"]).await;
    assert_eq!(count(pool, ENTRIES).await, 6);
    assert_eq!(count(pool, SEARCH_ROWS).await, 6);

    run(
        &mut psql,
        "UPDATE documents SET data = jsonb_set(data, '{kind}', '\"y\"') WHERE table_name = 'items'",
    )
    .await;
    wait_ids(&c, "x", &[]).await;
    wait_ids(&c, "y", &["g1", "g2", "g3", "g4", "g5", "g6"]).await;
    assert_eq!(count(pool, ENTRIES).await, 6, "no key was left behind");

    run(&mut psql, "DELETE FROM documents WHERE table_name = 'items'").await;
    wait_ids(&c, "y", &[]).await;
    wait_count(pool, ENTRIES, 0).await;
    wait_count(pool, SEARCH_ROWS, 0).await;
    // The sweep that empties the tables comes just before the count is bumped.
    let deadline = tokio::time::Instant::now() + WAIT;
    while counter(Counter::ExtReconcileResyncs) < resyncs + 3 {
        assert!(tokio::time::Instant::now() < deadline, "the table was not rebuilt three times");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    server.shutdown().await;
}

#[tokio::test]
async fn truncate_clears_every_derived_table() {
    let server = start("items").await;
    let pool = server.pool();
    let c = WsClient::connect(&server.url).await.unwrap();
    sub(&c, "x", "itemsByKind", json!({"tenantId": "A", "kind": "x"})).await;
    let mut psql = raw(&server).await;
    run(
        &mut psql,
        &format!(
            "{}; {}; {}",
            item_sql("t1", "A", "x", "uno"),
            item_sql("t2", "A", "x", "dos"),
            item_sql("t3", "B", "x", "tres")
        ),
    )
    .await;
    wait_ids(&c, "x", &["t1", "t2"]).await;
    wait_count(pool, ENTRIES, 3).await;
    wait_count(pool, SEARCH_ROWS, 3).await;

    run(&mut psql, "TRUNCATE documents").await;
    wait_ids(&c, "x", &[]).await;
    wait_count(pool, ENTRIES, 0).await;
    wait_count(pool, SEARCH_ROWS, 0).await;
    server.shutdown().await;
}

#[tokio::test]
async fn the_cursor_persists_and_a_restarted_engine_catches_up_and_replays_harmlessly() {
    let server = start("items").await;
    let pool = server.pool();
    let mut psql = raw(&server).await;
    run(&mut psql, &item_sql("r1", "A", "x", "uno")).await;
    wait_count(pool, ENTRIES, 1).await;
    wait_count(pool, CURSOR_AT_NEWEST, 1).await;

    // The first engine stops; the triggers stay, and writes keep being recorded.
    server.engine.request_shutdown();
    wait_leader(pool, server.schema(), 0).await;
    run(&mut psql, &item_sql("r2", "A", "x", "dos")).await;
    run(
        &mut psql,
        "UPDATE documents SET data = jsonb_set(data, '{kind}', '\"y\"') \
         WHERE table_name = 'items' AND id = 'r1'",
    )
    .await;
    assert_eq!(count(pool, ENTRIES).await, 1, "nobody is reconciling");

    // A new engine resumes after the stored cursor.
    let second = boot_second(&server, Config::parse("items").unwrap()).await;
    wait_count(pool, ENTRIES, 2).await;
    wait_count(pool, CURSOR_AT_NEWEST, 1).await;
    let keys = "SELECT coalesce(string_agg(index_name || ':' || encode(key, 'hex') || ':' || doc_id, ',' \
                ORDER BY doc_id), '') FROM index_entries WHERE table_name = 'items'";
    let before: String = sqlx::query_scalar(keys).fetch_one(pool).await.unwrap();
    let kinds: i64 = count(
        pool,
        "SELECT count(*) FROM index_entries i JOIN documents d ON d.id = i.doc_id \
         WHERE i.table_name = 'items' AND d.data ->> 'kind' = 'y'",
    )
    .await;
    assert_eq!(kinds, 1, "r1 moved to its new key");

    // Replaying the whole history changes nothing.
    let docs = counter(Counter::ExtReconciledDocs);
    sqlx::query("UPDATE ext_reconcile_state SET cursor = 0")
        .execute(pool)
        .await
        .unwrap();
    wait_count(pool, CURSOR_AT_NEWEST, 1).await;
    assert!(counter(Counter::ExtReconciledDocs) > docs, "it did run again");
    let after: String = sqlx::query_scalar(keys).fetch_one(pool).await.unwrap();
    assert_eq!(before, after);
    assert_eq!(count(pool, SEARCH_ROWS).await, 2);

    second.request_shutdown();
    second.pool().close().await;
    server.shutdown().await;
}

/// The whole restart, as a deployment sees it: external commits are written while no engine runs,
/// a new engine starts on the same database, numbers them, and the reconciler brings the derived
/// entries up to date for a new subscriber.
#[tokio::test]
async fn external_commits_written_while_the_engine_is_down_are_delivered_after_a_restart() {
    let mut server = start("items").await;
    let mut psql = raw(&server).await;
    run(&mut psql, &item_sql("r0", "A", "x", "zero")).await;
    run(&mut psql, &item_sql("r1", "A", "x", "uno")).await;
    wait_count(server.pool(), ENTRIES, 2).await;
    wait_count(server.pool(), CURSOR_AT_NEWEST, 1).await;
    let cursor_before: i64 = sqlx::query_scalar("SELECT cursor FROM ext_reconcile_state")
        .fetch_one(server.pool())
        .await
        .unwrap();

    // No engine: the triggers stay and the writes are recorded, but nothing numbers them or
    // updates the entries.
    server.engine.request_shutdown();
    wait_leader(server.pool(), server.schema(), 0).await;
    run(&mut psql, &item_sql("r2", "A", "x", "dos")).await;
    run(
        &mut psql,
        "UPDATE documents SET data = jsonb_set(data, '{kind}', '\"y\"') \
         WHERE table_name = 'items' AND id = 'r1'",
    )
    .await;
    run(&mut psql, "DELETE FROM documents WHERE table_name = 'items' AND id = 'r0'").await;
    assert_eq!(ext_commits(server.pool()).await, 5);
    assert_eq!(count(server.pool(), ENTRIES).await, 2, "nobody is reconciling");
    assert_eq!(
        count(server.pool(), "SELECT count(*) FROM commits WHERE num IS NULL").await,
        3,
        "the three writes wait for a number"
    );

    server.restart_ext(&dir(), Config::parse("items").unwrap()).await.unwrap();
    // A subscriber of the new engine first reads what the old entries say, then converges.
    let c = WsClient::connect(&server.url).await.unwrap();
    sub(&c, "x", "itemsByKind", json!({"tenantId": "A", "kind": "x"})).await;
    sub(&c, "y", "itemsByKind", json!({"tenantId": "A", "kind": "y"})).await;
    wait_ids(&c, "x", &["r2"]).await;
    wait_ids(&c, "y", &["r1"]).await;
    wait_count(server.pool(), CURSOR_AT_NEWEST, 1).await;
    let cursor_after: i64 = sqlx::query_scalar("SELECT cursor FROM ext_reconcile_state")
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert!(cursor_after > cursor_before, "{cursor_before} -> {cursor_after}");
    assert_eq!(count(server.pool(), "SELECT count(*) FROM commits WHERE num IS NULL").await, 0);
    assert_eq!(count(server.pool(), ENTRIES).await, 2, "r0's entry went with the row");
    assert_eq!(count(server.pool(), SEARCH_ROWS).await, 2);

    // The new engine captures from here on, with no gap between the two runs.
    run(&mut psql, &item_sql("r3", "A", "y", "tres")).await;
    wait_ids(&c, "y", &["r1", "r3"]).await;
    wait_count(server.pool(), ENTRIES, 3).await;
    server.shutdown().await;
}

#[tokio::test]
async fn only_one_engine_reconciles_a_schema_and_another_takes_over() {
    let server = start("items").await;
    let pool = server.pool();
    wait_leader(pool, server.schema(), 1).await;
    let second = boot_second(&server, Config::parse("items").unwrap()).await;
    // The second engine asks for the lock when it starts and then every second. A refused request
    // leaves nothing to wait for, so this spans a few of them by the wall clock.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(leader_locks(pool, server.schema()).await, 1, "still one");

    // The first stops: the second picks the work up.
    server.engine.request_shutdown();
    let mut psql = raw(&server).await;
    run(&mut psql, &item_sql("l1", "A", "x", "uno")).await;
    wait_count(pool, ENTRIES, 1).await;
    assert_eq!(leader_locks(pool, server.schema()).await, 1);

    second.request_shutdown();
    second.pool().close().await;
    server.shutdown().await;
}

#[tokio::test]
async fn engine_writes_and_tables_without_derived_data_are_left_alone() {
    let server = start("items,notes").await;
    let pool = server.pool();
    let c = WsClient::connect(&server.url).await.unwrap();
    sub(&c, "x", "itemsByKind", json!({"tenantId": "A", "kind": "x"})).await;
    let done = c
        .mutate(
            "m1",
            "putItem",
            json!({"id": "e1", "tenantId": "A", "kind": "x", "title": "engine"}),
        )
        .await
        .unwrap();
    assert_eq!(done["type"], "mutation_ok", "{done}");
    wait_ids(&c, "x", &["e1"]).await;

    // A table with no index, search or vector: recorded as usual, nothing to reconcile.
    let mut psql = raw(&server).await;
    run(
        &mut psql,
        "INSERT INTO documents (table_name, id, tenant_id, data, version) VALUES \
         ('notes', 'n1', 'A', '{\"id\":\"n1\",\"tenantId\":\"A\"}', 1)",
    )
    .await;
    // Both commits are behind the cursor, and a pass announces what it did before it moves it.
    wait_count(pool, CURSOR_AT_NEWEST, 1).await;
    assert_eq!(ext_commits(pool).await, 1);
    assert_eq!(reconcile_commits(pool).await, 0, "nothing was announced");
    assert_eq!(count(pool, ENTRIES).await, 1, "the engine's own entry, untouched");
    assert_eq!(
        count(pool, "SELECT count(*) FROM commits WHERE origin = 'engine'").await,
        1
    );
    server.shutdown().await;
}

#[tokio::test]
async fn with_the_feature_off_nothing_reconciles() {
    let server = TestServer::start_ext(&dir(), Config::off()).await.unwrap();
    let pool = server.pool();
    // No task runs with the feature off, so there is no event to wait for, here or below: both
    // waits span more than the reconciler's poll (a second), by the wall clock.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(leader_locks(pool, server.schema()).await, 0);
    let state: Option<String> = sqlx::query_scalar("SELECT to_regclass('ext_reconcile_state')::text")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(state, None, "no state table without the feature");

    // A raw write is not captured, and nothing builds its entries.
    let mut psql = raw(&server).await;
    run(&mut psql, &item_sql("f1", "A", "x", "uno")).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(count(pool, ENTRIES).await, 0);
    assert_eq!(count(pool, "SELECT count(*) FROM commits").await, 0);

    // The engine's own writes still maintain theirs.
    let c = WsClient::connect(&server.url).await.unwrap();
    let done = c
        .mutate(
            "m1",
            "putItem",
            json!({"id": "f2", "tenantId": "A", "kind": "x", "title": "dos"}),
        )
        .await
        .unwrap();
    assert_eq!(done["type"], "mutation_ok", "{done}");
    assert_eq!(count(pool, &format!("{ENTRIES} AND doc_id = 'f2'")).await, 1);
    server.shutdown().await;
}
