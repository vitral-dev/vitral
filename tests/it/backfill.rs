//! Backfill of `searchIndex` and `vectorIndex` over documents that already existed: in batches
//! with a cursor (an interrupted startup resumes), and with the `done` mark a startup with no
//! changes does not scan the table again (previously, a single INSERT…SELECT per field on every
//! startup: with a few million documents it exceeded `statement_timeout` and the engine did not start).
use vitral::harness::{self, TestServer};
use vitral::search::{self, BACKFILL_BATCH};

async fn seed(server: &TestServer, table: &str, n: i64, vector: bool) {
    let data = if vector {
        "jsonb_build_object('id', id, 'tenantId', 'tA', 'embedding', jsonb_build_array(1, 0, g % 7))"
    } else {
        "jsonb_build_object('id', id, 'tenantId', 'tA', 'title', 'task number ' || g)"
    };
    sqlx::query(&format!(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) \
         SELECT $1, id, 'tA', {data}, 1 FROM (SELECT g, 'd' || lpad(g::text, 8, '0') AS id FROM generate_series(1, $2) g) s"
    ))
    .bind(table)
    .bind(n)
    .execute(server.pool())
    .await
    .unwrap();
}

async fn count(server: &TestServer, sql: &str) -> i64 {
    sqlx::query_scalar(sql)
        .fetch_one(server.pool())
        .await
        .unwrap()
}

async fn prepare(server: &TestServer) {
    let plan = server.engine.registry_snapshot().plan();
    search::prepare(server.pool(), &plan).await.unwrap();
}

#[tokio::test]
async fn search_batches_resume_from_cursor_and_do_not_rescan() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let n = BACKFILL_BATCH * 2 + 7;
    seed(&server, "tasks", n, false).await;
    // Startup already marked `tasks.title` as done (the table was empty): forget it, as
    // if these documents came from before the field was declared.
    sqlx::query("DELETE FROM search_backfills")
        .execute(server.pool())
        .await
        .unwrap();
    prepare(&server).await;
    let rows = "SELECT count(*) FROM search_index WHERE table_name = 'tasks' AND field = 'title'";
    assert_eq!(count(&server, rows).await, n);
    let done: bool = sqlx::query_scalar(
        "SELECT done FROM search_backfills WHERE kind = 'search' AND table_name = 'tasks' AND field = 'title'",
    )
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert!(done);

    // Interrupted halfway: resumes from the cursor and does not touch what came before.
    let cursor = format!("d{:08}", BACKFILL_BATCH);
    sqlx::query("DELETE FROM search_index WHERE table_name = 'tasks' AND id > $1")
        .bind(&cursor)
        .execute(server.pool())
        .await
        .unwrap();
    sqlx::query("DELETE FROM search_index WHERE table_name = 'tasks' AND id = 'd00000001'")
        .execute(server.pool())
        .await
        .unwrap();
    sqlx::query("UPDATE search_backfills SET cursor = $1, done = false WHERE table_name = 'tasks'")
        .bind(&cursor)
        .execute(server.pool())
        .await
        .unwrap();
    prepare(&server).await;
    assert_eq!(
        count(&server, rows).await,
        n - 1,
        "only what comes after the cursor is backfilled"
    );

    // With the mark set, a startup with no changes does not scan the table.
    prepare(&server).await;
    assert_eq!(count(&server, rows).await, n - 1);

    // A field that is no longer declared loses its rows and mark and, when it returns, is fully backfilled.
    search::prepare(server.pool(), &Default::default())
        .await
        .unwrap();
    assert_eq!(
        count(&server, "SELECT count(*) FROM search_backfills").await,
        0
    );
    assert_eq!(count(&server, rows).await, 0, "once undeclared, its rows are deleted");
    prepare(&server).await;
    assert_eq!(count(&server, rows).await, n);
    server.shutdown().await;
}

#[tokio::test]
async fn vectors_backfill_in_batches_with_one_insert_per_batch() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let n = BACKFILL_BATCH + 3;
    seed(&server, "notes", n, true).await;
    // One with an invalid vector is skipped, as before.
    sqlx::query(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) \
         VALUES ('notes', 'zz', 'tA', '{\"id\":\"zz\",\"tenantId\":\"tA\",\"embedding\":[1]}', 1)",
    )
    .execute(server.pool())
    .await
    .unwrap();
    sqlx::query("DELETE FROM search_backfills")
        .execute(server.pool())
        .await
        .unwrap();
    prepare(&server).await;
    assert_eq!(
        count(
            &server,
            "SELECT count(*) FROM vectors WHERE table_name = 'notes' AND field = 'embedding'"
        )
        .await,
        n
    );
    server.shutdown().await;
}

// --- filterFields: the `filter` column of `vectors` and `search_index` ---

const FILTER_SCENE: &str = r#"
vectorIndex("chunks", "embedding", 3, { filterFields: ["kind", "current"] });
searchIndex("chunks", "title", { filterFields: ["kind"] });
query("chunksPing", { args: {}, access: "project", handler: async () => null });
"#;

async fn filter_server(tag: &str) -> TestServer {
    let dir = std::env::temp_dir().join(format!("vitral-backfill-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("app.ts"), FILTER_SCENE).unwrap();
    let server = TestServer::start(&dir, false).await;
    let _ = std::fs::remove_dir_all(&dir);
    server.unwrap()
}

/// `kind` is 'faq', 'doc', or absent (g % 3); `current` is whether g is even.
async fn seed_chunks(server: &TestServer, n: i64) {
    sqlx::query(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) \
         SELECT 'chunks', id, 'tA', jsonb_strip_nulls(jsonb_build_object('id', id, 'tenantId', 'tA', \
                'title', 'part ' || g, 'embedding', jsonb_build_array(1, 0, g % 7), \
                'current', g % 2 = 0, \
                'kind', CASE g % 3 WHEN 0 THEN 'faq' WHEN 1 THEN 'doc' END)), 1 \
         FROM (SELECT g, 'd' || lpad(g::text, 8, '0') AS id FROM generate_series(1, $1) g) s",
    )
    .bind(n)
    .execute(server.pool())
    .await
    .unwrap();
}

/// Rows whose `filter` is not the projection of their document.
async fn wrong_filters(server: &TestServer) -> (i64, i64) {
    let vectors = count(
        server,
        "SELECT count(*) FROM vectors v JOIN documents d ON d.table_name = v.table_name AND d.id = v.id \
         WHERE v.table_name = 'chunks' AND v.filter IS DISTINCT FROM \
               jsonb_strip_nulls(jsonb_build_object('kind', d.data->'kind', 'current', d.data->'current'))",
    )
    .await;
    let searches = count(
        server,
        "SELECT count(*) FROM search_index s JOIN documents d ON d.table_name = s.table_name AND d.id = s.id \
         WHERE s.table_name = 'chunks' AND s.filter IS DISTINCT FROM \
               jsonb_strip_nulls(jsonb_build_object('kind', d.data->'kind'))",
    )
    .await;
    (vectors, searches)
}

async fn exec(server: &TestServer, sql: &str) {
    sqlx::query(sql).execute(server.pool()).await.unwrap();
}

#[tokio::test]
async fn database_without_filter_column_starts_and_backfills() {
    let server = filter_server("nocol").await;
    let n = BACKFILL_BATCH * 2 + 7;
    seed_chunks(&server, n).await;
    // Like a database from before `filterFields`: no column, no fillfactor, no rows, and the
    // old mark. `schema_state` is deleted so the schema gets applied again.
    for sql in [
        "DELETE FROM vectors",
        "DELETE FROM search_index",
        "DELETE FROM search_backfills",
        "ALTER TABLE vectors DROP COLUMN filter",
        "ALTER TABLE vectors RESET (fillfactor)",
        "ALTER TABLE search_index DROP COLUMN filter",
        "ALTER TABLE search_backfills DROP COLUMN filter_fields",
        "DELETE FROM schema_state",
    ] {
        exec(&server, sql).await;
    }
    // Some rows that were already there (from an older engine): they keep their `embedding`.
    exec(
        &server,
        "INSERT INTO vectors (table_name, id, tenant_id, field, embedding) \
         SELECT 'chunks', id, 'tA', 'embedding', '[9,9,9]' FROM documents \
         WHERE table_name = 'chunks' ORDER BY id LIMIT 5",
    )
    .await;

    vitral::db::apply_schema(server.pool()).await.unwrap();
    prepare(&server).await;

    let fillfactor = count(
        &server,
        "SELECT count(*) FROM pg_class WHERE relname = 'vectors' AND relnamespace = current_schema()::regnamespace \
         AND 'fillfactor=50' = ANY(reloptions)",
    )
    .await;
    assert_eq!(fillfactor, 1, "vectors with fillfactor 50");
    assert_eq!(
        count(&server, "SELECT count(*) FROM vectors WHERE table_name = 'chunks'").await,
        n
    );
    assert_eq!(
        count(&server, "SELECT count(*) FROM search_index WHERE table_name = 'chunks'").await,
        n
    );
    assert_eq!(wrong_filters(&server).await, (0, 0));
    assert_eq!(
        count(&server, "SELECT count(*) FROM vectors WHERE embedding::text = '[9,9,9]'").await,
        5,
        "the filter backfill does not rewrite embedding"
    );
    // An absent field does not appear in the projection.
    assert_eq!(
        count(
            &server,
            "SELECT count(*) FROM vectors WHERE table_name = 'chunks' AND NOT filter ? 'kind'"
        )
        .await,
        count(
            &server,
            "SELECT count(*) FROM documents WHERE table_name = 'chunks' AND NOT data ? 'kind'"
        )
        .await,
    );
    let marks: Vec<(String, bool, serde_json::Value)> = sqlx::query_as(
        "SELECT kind, done, filter_fields FROM search_backfills WHERE table_name = 'chunks' ORDER BY kind",
    )
    .fetch_all(server.pool())
    .await
    .unwrap();
    assert_eq!(
        marks,
        vec![
            ("search".into(), true, serde_json::json!(["kind"])),
            ("vector".into(), true, serde_json::json!(["current", "kind"])),
        ]
    );
    server.shutdown().await;
}

async fn vectors_options(server: &TestServer) -> (Vec<String>, i64) {
    sqlx::query_as(
        "SELECT coalesce(reloptions, '{}'::text[]), relfilenode::bigint FROM pg_class \
         WHERE relname = 'vectors' AND relnamespace = current_schema()::regnamespace",
    )
    .fetch_one(server.pool())
    .await
    .unwrap()
}

/// `xmin` of the `vectors` row in `pg_class`: any `ALTER TABLE … SET` (even one that changes
/// nothing and does not rewrite the table) rewrites that row and moves it.
async fn vectors_xmin(server: &TestServer) -> String {
    sqlx::query_scalar(
        "SELECT xmin::text FROM pg_class \
         WHERE relname = 'vectors' AND relnamespace = current_schema()::regnamespace",
    )
    .fetch_one(server.pool())
    .await
    .unwrap()
}

#[tokio::test]
async fn vectors_stays_at_fillfactor_50_unless_set_by_hand() {
    let server = filter_server("fillfactor").await;
    let fifty = vec!["fillfactor=50".to_string()];
    // New table: 50.
    let (options, file) = vectors_options(&server).await;
    assert_eq!(options, fifty, "new table");
    // A second startup changes nothing, does not rewrite the table, and runs no DDL (same `xmin`).
    let xmin = vectors_xmin(&server).await;
    prepare(&server).await;
    assert_eq!(vectors_options(&server).await, (fifty.clone(), file));
    assert_eq!(vectors_xmin(&server).await, xmin, "the second startup runs no DDL");
    // 90 (what this engine used to set) becomes 50, without a rewrite.
    exec(&server, "ALTER TABLE vectors SET (fillfactor = 90)").await;
    let before = vectors_xmin(&server).await;
    prepare(&server).await;
    assert_eq!(vectors_options(&server).await, (fifty.clone(), file), "90 becomes 50");
    // The probe sees the DDL: `SET (fillfactor = 50)` did move `xmin`.
    assert_ne!(vectors_xmin(&server).await, before, "going from 90 to 50 runs DDL");
    // No fillfactor: 50.
    exec(&server, "ALTER TABLE vectors RESET (fillfactor)").await;
    prepare(&server).await;
    assert_eq!(vectors_options(&server).await, (fifty.clone(), file), "no fillfactor");
    // Any other value set by hand is left alone, including on the next startup.
    exec(&server, "ALTER TABLE vectors SET (fillfactor = 70)").await;
    let xmin = vectors_xmin(&server).await;
    for _ in 0..2 {
        prepare(&server).await;
        assert_eq!(vectors_xmin(&server).await, xmin, "with 70 no DDL runs");
        assert_eq!(
            vectors_options(&server).await,
            (vec!["fillfactor=70".to_string()], file),
            "70 stays"
        );
    }
    server.shutdown().await;
}

#[tokio::test]
async fn interrupted_filter_backfill_resumes_from_cursor_and_redoes_on_change() {
    let server = filter_server("resume").await;
    let n = BACKFILL_BATCH * 2 + 7;
    seed_chunks(&server, n).await;
    exec(&server, "DELETE FROM search_backfills").await;
    prepare(&server).await;
    assert_eq!(wrong_filters(&server).await, (0, 0));

    // Interrupted halfway with the same filterFields: rows before the cursor are not touched again.
    let cursor = format!("d{:08}", BACKFILL_BATCH);
    exec(&server, "UPDATE vectors SET filter = '{\"stale\": 1}'").await;
    sqlx::query("UPDATE search_backfills SET cursor = $1, done = false WHERE kind = 'vector'")
        .bind(&cursor)
        .execute(server.pool())
        .await
        .unwrap();
    prepare(&server).await;
    let stale = "SELECT count(*) FROM vectors WHERE filter = '{\"stale\": 1}'";
    assert_eq!(count(&server, stale).await, BACKFILL_BATCH, "only what comes after the cursor is backfilled");
    let done: bool = sqlx::query_scalar("SELECT done FROM search_backfills WHERE kind = 'vector'")
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert!(done);

    // With the mark set and the same filterFields, a startup does not scan the table.
    prepare(&server).await;
    assert_eq!(count(&server, stale).await, BACKFILL_BATCH);

    // Different filterFields in the mark (the scene changed them): it starts over from the beginning,
    // even if it was halfway through with the old ones.
    sqlx::query(
        "UPDATE search_backfills SET filter_fields = '[\"other\"]', cursor = $1, done = false WHERE kind = 'vector'",
    )
    .bind(&cursor)
    .execute(server.pool())
    .await
    .unwrap();
    prepare(&server).await;
    assert_eq!(count(&server, stale).await, 0);
    assert_eq!(wrong_filters(&server).await, (0, 0));
    server.shutdown().await;
}

#[tokio::test]
async fn without_filter_fields_an_old_mark_does_not_rescan() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    seed(&server, "tasks", 10, false).await;
    // The mark from an older engine: `filter_fields` NULL and `done`. With no `filterFields` in the
    // scene it is the same as none: nothing is backfilled.
    exec(&server, "UPDATE search_backfills SET filter_fields = NULL").await;
    prepare(&server).await;
    let rows = "SELECT count(*) FROM search_index WHERE table_name = 'tasks'";
    assert_eq!(count(&server, rows).await, 0, "did not rerun the table");
    // Only the search mark: `scenes/vectors.ts` does declare `filterFields` in its vectorIndex.
    assert_eq!(
        count(
            &server,
            "SELECT count(*) FROM search_backfills WHERE kind = 'search' AND filter_fields IS NOT NULL"
        )
        .await,
        0
    );
    server.shutdown().await;
}
