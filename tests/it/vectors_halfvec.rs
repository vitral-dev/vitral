#![allow(non_snake_case)]
//! `vectorIndex(..., { type: "halfvec" })`: the `vectors.embedding` column is `halfvec(N)`,
//! the HNSW uses `halfvec_cosine_ops`, and queries cast to `::halfvec`. Without `type`,
//! everything stays as before (`vector`). `documents.data` does not change.
use serde_json::{Value, json};
use vitral::harness::TestServer;
use vitral::harness::WsClient;
use vitral::registry::{IndexPlan, VectorType};

/// A scene in its own directory: `vectorIndex("chunks", "embedding", 3, OPTIONS)`, a batch insert,
/// and `vectorSearch` with `filter`.
fn scene(tag: &str, options: &str) -> std::path::PathBuf {
    let dir =
        std::env::temp_dir().join(format!("vitral-halfvec-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let scene = format!(
        r#"vectorIndex("chunks", "embedding", 3{options});

mutation("chunksAddMany", {{
  args: {{ tenantId: v.string(), docs: v.array(v.any()) }},
  access: "project",
  handler: async (ctx, args) => {{
    for (const doc of args.docs) await ctx.db.insert("chunks", {{ ...doc, tenantId: args.tenantId }});
    return null;
  }},
}});

query("chunksNear", {{
  args: {{
    tenantId: v.string(),
    vector: v.array(v.number()),
    limit: v.optional(v.number()),
    filter: v.optional(v.any()),
  }},
  access: "project",
  handler: async (ctx, args) =>
    (await ctx.db.vectorSearch("chunks", {{
      tenantId: args.tenantId,
      field: "embedding",
      vector: args.vector,
      limit: args.limit,
      filter: args.filter,
    }})).map((hit) => ({{
      document: {{ id: hit.document.id, tenantId: hit.document.tenantId }},
      distance: hit.distance,
    }})),
}});
"#
    );
    std::fs::write(dir.join("app.ts"), scene).unwrap();
    dir
}

const HALFVEC: &str = r#", { filterFields: ["current", "kind"], type: "halfvec" }"#;
const DEFAULT: &str = r#", { filterFields: ["current", "kind"] }"#;

async fn start(tag: &str, options: &str) -> TestServer {
    let dir = scene(tag, options);
    let server = TestServer::start(&dir, false).await;
    let _ = std::fs::remove_dir_all(&dir);
    server.unwrap()
}

async fn start_err(tag: &str, options: &str) -> String {
    let dir = scene(tag, options);
    let started = TestServer::start(&dir, false).await;
    let _ = std::fs::remove_dir_all(&dir);
    started
        .err()
        .unwrap_or_else(|| panic!("{tag}: should not have started"))
}

/// `(typname, typmod)` of `vectors.embedding` and the operator class of `vectors_hnsw`.
async fn layout(server: &TestServer) -> (String, i32, String) {
    let (typname, typmod): (String, i32) = sqlx::query_as(
        "SELECT t.typname::text, a.atttypmod::int \
         FROM pg_attribute a \
         JOIN pg_class c ON c.oid = a.attrelid \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         JOIN pg_type t ON t.oid = a.atttypid \
         WHERE n.nspname = current_schema() AND c.relname = 'vectors' \
           AND a.attname = 'embedding' AND a.attnum > 0 AND NOT a.attisdropped",
    )
    .fetch_one(server.pool())
    .await
    .unwrap();
    let opclass: String = sqlx::query_scalar(
        "SELECT opc.opcname::text \
         FROM pg_index i \
         JOIN pg_class c ON c.oid = i.indexrelid \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         JOIN pg_opclass opc ON opc.oid = i.indclass[0] \
         WHERE n.nspname = current_schema() AND c.relname = 'vectors_hnsw'",
    )
    .fetch_one(server.pool())
    .await
    .unwrap();
    (typname, typmod, opclass)
}

async fn add_many(client: &WsClient, tenant: &str, docs: Vec<Value>) {
    for (n, batch) in docs.chunks(500).enumerate() {
        let reply = client
            .mutate(
                &format!("add-{tenant}-{n}"),
                "chunksAddMany",
                json!({"tenantId": tenant, "docs": batch}),
            )
            .await
            .unwrap();
        assert_eq!(reply["type"], "mutation_ok", "{reply}");
    }
}

async fn near(client: &WsClient, sub: &str, args: Value) -> Value {
    let reply = client.subscribe(sub, "chunksNear", args).await.unwrap();
    assert_eq!(reply["type"], "result", "{reply}");
    reply["result"].clone()
}

fn ids(result: &Value) -> Vec<String> {
    result
        .as_array()
        .unwrap_or_else(|| panic!("not an array: {result}"))
        .iter()
        .map(|hit| hit["document"]["id"].as_str().unwrap().to_string())
        .collect()
}

fn sorted(mut list: Vec<String>) -> Vec<String> {
    list.sort();
    list
}

/// In A, 90 closer vectors that fail the `filter` and 10 farther ones that pass; in B, the same 10,
/// closer than all of them. Returns A's passing ids, sorted.
async fn seed(client: &WsClient) -> Vec<String> {
    let mut docs = Vec::new();
    for i in 0..90 {
        let t = i as f64 * 0.01;
        docs.push(json!({"id": format!("other{i:02}"), "current": true, "kind": "other",
                         "embedding": [1.0, t, 0.0]}));
    }
    let mut matching = Vec::new();
    for i in 0..10 {
        let id = format!("match{i:02}");
        docs.push(json!({"id": id, "current": true, "kind": "faq",
                         "embedding": [0.1, 1.0, i as f64 * 0.1]}));
        matching.push(id);
    }
    add_many(client, "A", docs).await;
    let intruders: Vec<Value> = (0..10)
        .map(|i| json!({"id": format!("b{i:02}"), "current": true, "kind": "faq",
                        "embedding": [1.0, 0.0, 0.0]}))
        .collect();
    add_many(client, "B", intruders).await;
    matching
}

/// With seqscan, bitmapscan, and sort turned off, the planner prefers the HNSW (as in
/// `tests/it/vectors.rs`).
async fn prefer_hnsw(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>) {
    for setting in [
        "SET LOCAL enable_seqscan = off",
        "SET LOCAL enable_bitmapscan = off",
        "SET LOCAL enable_sort = off",
    ] {
        sqlx::query(setting).execute(&mut **tx).await.unwrap();
    }
}

#[tokio::test]
async fn without_type_column_and_hnsw_stay_vector_as_before() {
    let server = start("default", DEFAULT).await;
    assert_eq!(server.engine.registry_snapshot().vector_type(), VectorType::Vector);
    assert_eq!(
        layout(&server).await,
        ("vector".to_string(), 3, "vector_cosine_ops".to_string())
    );
    let client = WsClient::connect(&server.url).await.unwrap();
    add_many(
        &client,
        "A",
        vec![json!({"id": "a1", "current": true, "kind": "faq", "embedding": [0.0, 1.0, 0.0]})],
    )
    .await;
    let found = near(&client, "c1", json!({"tenantId": "A", "vector": [0.0, 1.0, 0.0]})).await;
    assert_eq!(ids(&found), vec!["a1"]);
    server.shutdown().await;
}

#[tokio::test]
async fn type_halfvec_indexes_queries_and_filters() {
    let server = start("main", HALFVEC).await;
    assert_eq!(server.engine.registry_snapshot().vector_type(), VectorType::Halfvec);
    assert_eq!(
        layout(&server).await,
        ("halfvec".to_string(), 3, "halfvec_cosine_ops".to_string())
    );
    let client = WsClient::connect(&server.url).await.unwrap();
    let matching = seed(&client).await;

    // The document stores the vector as is (JSON f64): halfvec is only the indexed copy.
    add_many(
        &client,
        "C",
        vec![json!({"id": "exact", "embedding": [0.1, 0.2, 0.3]})],
    )
    .await;
    let stored: Value = sqlx::query_scalar(
        "SELECT data->'embedding' FROM documents WHERE table_name = 'chunks' AND id = 'exact'",
    )
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert_eq!(stored, json!([0.1, 0.2, 0.3]));

    // Without filter: A's nearest, never B's.
    let plain = near(
        &client,
        "c1",
        json!({"tenantId": "A", "vector": [1.0, 0.0, 0.0], "limit": 5}),
    )
    .await;
    let plain_ids = ids(&plain);
    assert_eq!(plain_ids.len(), 5, "{plain}");
    assert!(plain_ids.iter().all(|id| id.starts_with("other")), "{plain}");
    let distances: Vec<f64> = plain
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["distance"].as_f64().unwrap())
        .collect();
    assert!(distances.windows(2).all(|pair| pair[0] <= pair[1]), "{distances:?}");

    // With filter: the 10 that pass, even though 90 closer ones do not.
    let filter = json!({"current": true, "kind": "faq"});
    let found = near(
        &client,
        "c2",
        json!({"tenantId": "A", "vector": [1.0, 0.0, 0.0], "limit": 10, "filter": filter}),
    )
    .await;
    assert_eq!(sorted(ids(&found)), matching, "{found}");

    // Forcing the HNSW (iterative scan, as with a large tenant) gives the same result.
    let fields = server.engine.registry_snapshot().vector_filter_fields("chunks", "embedding");
    let compiled = vitral::search::compile_filter(filter.as_object(), &fields).unwrap();
    sqlx::query("ANALYZE vectors").execute(server.pool()).await.unwrap();
    let mut tx = server.pool().begin().await.unwrap();
    prefer_hnsw(&mut tx).await;
    let rows = vitral::search::vector_rows(
        &mut tx,
        "chunks",
        "A",
        "embedding",
        &[1.0, 0.0, 0.0],
        10,
        &compiled,
        vitral::search::VectorPath::Hnsw,
        VectorType::Halfvec,
    )
    .await
    .unwrap();
    let hnsw_ids: Vec<String> =
        rows.iter().map(|(doc, _)| doc["id"].as_str().unwrap().to_string()).collect();
    assert_eq!(sorted(hnsw_ids), matching);

    // The plan uses the halfvec HNSW with the tenant and the filter as the scan's `Filter`.
    let plan = vitral::search::explain_vector_rows(
        &mut tx,
        "chunks",
        "A",
        "embedding",
        &[1.0, 0.0, 0.0],
        10,
        &compiled,
        vitral::search::VectorPath::Hnsw,
        VectorType::Halfvec,
    )
    .await
    .unwrap();
    let lines: Vec<&str> = plan.lines().collect();
    let scan = lines
        .iter()
        .position(|line| line.contains("Index Scan using vectors_hnsw on vectors v"))
        .unwrap_or_else(|| panic!("no HNSW Index Scan:\n{plan}"));
    let filter_line = lines[scan + 1..]
        .iter()
        .take_while(|line| !line.contains("->"))
        .find(|line| line.trim_start().starts_with("Filter:"))
        .unwrap_or_else(|| panic!("the scan has no Filter:\n{plan}"));
    assert!(filter_line.contains("tenant_id"), "{plan}");
    assert!(filter_line.contains("filter @>"), "{plan}");
    assert!(plan.contains("halfvec"), "{plan}");

    // The exact path does not use the HNSW and gives the same result.
    let exact = vitral::search::vector_rows(
        &mut tx,
        "chunks",
        "A",
        "embedding",
        &[1.0, 0.0, 0.0],
        10,
        &compiled,
        vitral::search::VectorPath::Exact,
        VectorType::Halfvec,
    )
    .await
    .unwrap();
    let exact_ids: Vec<String> =
        exact.iter().map(|(doc, _)| doc["id"].as_str().unwrap().to_string()).collect();
    assert_eq!(sorted(exact_ids), matching);
    tx.rollback().await.unwrap();
    server.shutdown().await;
}

#[tokio::test]
async fn halfvec_rejects_out_of_range_value() {
    let server = start("range", HALFVEC).await;
    let client = WsClient::connect(&server.url).await.unwrap();
    let reply = client
        .mutate(
            "m1",
            "chunksAddMany",
            json!({"tenantId": "A", "docs": [{"id": "big", "embedding": [70000.0, 0.0, 0.0]}]}),
        )
        .await
        .unwrap();
    assert_eq!(reply["type"], "error", "{reply}");
    assert!(
        reply["message"].as_str().unwrap().contains("halfvec range"),
        "{reply}"
    );
    // Nothing was written: neither the document nor the index row.
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM documents WHERE table_name = 'chunks'")
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(count, 0);
    // It is not accepted as a query vector either.
    let query = client
        .subscribe(
            "c1",
            "chunksNear",
            json!({"tenantId": "A", "vector": [0.0, -70000.0, 0.0]}),
        )
        .await
        .unwrap();
    assert_eq!(query["type"], "error", "{query}");
    assert!(
        query["message"].as_str().unwrap().contains("halfvec range"),
        "{query}"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn invalid_type_does_not_load() {
    for (tag, options, expected) in [
        ("bit", r#", { type: "bit" }"#, "type unknown: bit"),
        ("upper", r#", { type: "HALFVEC" }"#, "type unknown"),
        ("num", r#", { type: 16 }"#, "type is not a string"),
        ("typo", r#", { tipe: "halfvec" }"#, "unknown option"),
    ] {
        let err = start_err(tag, options).await;
        assert!(err.contains(expected), "{tag}: {err}");
    }
}

#[tokio::test]
async fn two_vectorIndex_with_different_types_do_not_load() {
    let options = r#", { type: "halfvec" });
vectorIndex("notes", "embedding", 3"#;
    let err = start_err("mixed", options).await;
    assert!(err.contains("do not share a type"), "{err}");
}

fn plan(vector_type: VectorType) -> IndexPlan {
    IndexPlan {
        vectors: vec![("chunks".to_string(), "embedding".to_string(), 3)],
        dimension: Some(3),
        vector_type,
        ..Default::default()
    }
}

/// As with a different dimension: the existing `vectors` table does not change type on its own,
/// and startup fails with a clear error instead of keeping the old type.
#[tokio::test]
async fn changing_type_of_existing_index_fails_at_startup() {
    let server = start("to-vector", HALFVEC).await;
    let err = vitral::search::prepare(server.pool(), &plan(VectorType::Vector))
        .await
        .expect_err("halfvec to vector should not pass");
    assert!(err.contains("vectors already exists with type halfvec"), "{err}");
    assert!(err.contains("declares type vector"), "{err}");
    // The table stays as it was, and with the same type it passes again.
    assert_eq!(layout(&server).await.0, "halfvec");
    vitral::search::prepare(server.pool(), &plan(VectorType::Halfvec))
        .await
        .unwrap();
    server.shutdown().await;

    let server = start("to-halfvec", DEFAULT).await;
    let err = vitral::search::prepare(server.pool(), &plan(VectorType::Halfvec))
        .await
        .expect_err("vector to halfvec should not pass");
    assert!(err.contains("vectors already exists with type vector"), "{err}");
    assert_eq!(layout(&server).await.0, "vector");
    server.shutdown().await;
}
