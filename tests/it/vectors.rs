#![allow(non_snake_case)]
use std::time::Duration;

use vitral::harness::{self, TestServer, WsClient};
use serde_json::{Value, json};

fn texts(result: &Value) -> Vec<String> {
    result
        .as_array()
        .unwrap_or(&Vec::new())
        .iter()
        .filter_map(|hit| {
            hit.get("document")
                .and_then(|doc| doc.get("text"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect()
}

#[tokio::test]
async fn nearest_vector_of_A_wins() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let far = client
        .mutate(
            "m1",
            "addNote",
            json!({"tenantId": "A", "text": "far", "embedding": [1.0, 0.0, 0.0]}),
        )
        .await
        .unwrap();
    assert_eq!(far["type"], "mutation_ok", "{far}");
    let near = client
        .mutate(
            "m2",
            "addNote",
            json!({"tenantId": "A", "text": "near", "embedding": [0.0, 1.0, 0.0]}),
        )
        .await
        .unwrap();
    assert_eq!(near["type"], "mutation_ok", "{near}");
    let found = client
        .subscribe(
            "c1",
            "nearestNotes",
            json!({"tenantId": "A", "vector": [0.0, 1.0, 0.0], "limit": 2}),
        )
        .await
        .unwrap();
    assert_eq!(found["type"], "result", "{found}");
    assert_eq!(
        texts(&found["result"]),
        vec!["near".to_string(), "far".to_string()]
    );
    assert_eq!(found["result"][0]["document"]["tenantId"], "A", "{found}");
    assert_eq!(found["result"][1]["document"]["tenantId"], "A", "{found}");
    let hits = found["result"].as_array().unwrap();
    let near_distance = hits[0]["distance"].as_f64().unwrap();
    let far_distance = hits[1]["distance"].as_f64().unwrap();
    assert!(near_distance < far_distance, "{found}");
    server.shutdown().await;
}

#[tokio::test]
async fn closer_vector_from_B_does_not_leak_in() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let photo = client
        .subscribe(
            "c1",
            "nearestNotes",
            json!({"tenantId": "A", "vector": [0.0, 1.0, 0.0], "limit": 5}),
        )
        .await
        .unwrap();
    assert_eq!(photo["type"], "result", "{photo}");
    assert!(texts(&photo["result"]).is_empty(), "{photo}");
    let before = harness::as_i64(&photo["commit"]);
    let intruder = client
        .mutate(
            "mb",
            "addNote",
            json!({"tenantId": "B", "text": "intruder", "embedding": [0.0, 1.0, 0.0]}),
        )
        .await
        .unwrap();
    assert_eq!(intruder["type"], "mutation_ok", "{intruder}");
    harness::settle_fanout(&server.engine, &client).await;
    assert_eq!(client.results("c1").len(), 1);
    let far = client
        .mutate(
            "m1",
            "addNote",
            json!({"tenantId": "A", "text": "far", "embedding": [1.0, 0.0, 0.0]}),
        )
        .await
        .unwrap();
    assert_eq!(far["type"], "mutation_ok", "{far}");
    let near = client
        .mutate(
            "m2",
            "addNote",
            json!({"tenantId": "A", "text": "near", "embedding": [0.2, 0.8, 0.0]}),
        )
        .await
        .unwrap();
    assert_eq!(near["type"], "mutation_ok", "{near}");
    let woken = client
        .wait_match(
            |msg| {
                msg["type"] == "result"
                    && msg["id"] == "c1"
                    && harness::as_i64(&msg["commit"]) > before
                    && msg["result"].as_array().map(|rows| rows.len()).unwrap_or(0) >= 2
            },
            Duration::from_secs(10),
        )
        .await
        .unwrap();
    assert_eq!(
        texts(&woken["result"]),
        vec!["near".to_string(), "far".to_string()]
    );
    assert!(harness::as_i64(&woken["commit"]) > before);
    server.shutdown().await;
}

#[tokio::test]
async fn example_scene_filters_by_kind() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    for (id, text, kind, embedding) in [
        ("m1", "near no kind", None, [1.0, 0.0, 0.0]),
        ("m2", "near note", Some("note"), [1.0, 0.1, 0.0]),
        ("m3", "far faq", Some("faq"), [0.0, 1.0, 0.0]),
        ("m4", "far doc", Some("doc"), [0.0, 0.0, 1.0]),
    ] {
        let mut args = json!({"tenantId": "A", "text": text, "embedding": embedding});
        if let Some(kind) = kind {
            args["kind"] = json!(kind);
        }
        let reply = client.mutate(id, "addNote", args).await.unwrap();
        assert_eq!(reply["type"], "mutation_ok", "{reply}");
    }
    let found = client
        .subscribe(
            "c1",
            "nearestNotes",
            json!({"tenantId": "A", "vector": [1.0, 0.0, 0.0], "limit": 2, "kinds": ["faq", "doc"]}),
        )
        .await
        .unwrap();
    assert_eq!(found["type"], "result", "{found}");
    let mut got = texts(&found["result"]);
    got.sort();
    assert_eq!(got, vec!["far doc".to_string(), "far faq".to_string()]);
    server.shutdown().await;
}

/// Minimal scene in its own directory with a `vectorIndex` and the given options.
fn filter_scene(tag: &str, options: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("vitral-vectors-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let scene = format!(
        r#"vectorIndex("chunks", "embedding", 3{options});
query("chunksPing", {{ args: {{}}, access: "project", handler: async () => null }});
"#
    );
    std::fs::write(dir.join("app.ts"), scene).unwrap();
    dir
}

#[tokio::test]
async fn filterFields_with_more_than_8_fields_does_not_load() {
    let nine: Vec<String> = (0..9).map(|i| format!("\"f{i}\"")).collect();
    let dir = filter_scene("nine", &format!(", {{ filterFields: [{}] }}", nine.join(", ")));
    let started = TestServer::start(&dir, false).await;
    let _ = std::fs::remove_dir_all(&dir);
    let err = started.err().expect("with 9 filterFields it should not have started");
    assert!(err.contains("filterFields allows at most 8"), "{err}");
}

#[tokio::test]
async fn invalid_filterFields_do_not_load() {
    for (tag, options, expected) in [
        ("dotted", r#", { filterFields: ["meta.kind"] }"#, "top-level"),
        ("dup", r#", { filterFields: ["a", "a"] }"#, "repeats"),
        ("self", r#", { filterFields: ["embedding"] }"#, "indexed field"),
        ("nostr", r#", { filterFields: [1] }"#, "string"),
        ("typo", r#", { filterFeilds: ["a"] }"#, "unknown option"),
    ] {
        let dir = filter_scene(tag, options);
        let started = TestServer::start(&dir, false).await;
        let _ = std::fs::remove_dir_all(&dir);
        let err = started.err().unwrap_or_else(|| panic!("{tag}: should not have started"));
        assert!(err.contains(expected), "{tag}: {err}");
    }
}

#[tokio::test]
async fn filterFields_with_8_fields_loads() {
    let eight: Vec<String> = (0..8).map(|i| format!("\"f{i}\"")).collect();
    let dir = filter_scene("eight", &format!(", {{ filterFields: [{}] }}", eight.join(", ")));
    let server = TestServer::start(&dir, false).await;
    let _ = std::fs::remove_dir_all(&dir);
    let server = server.unwrap();
    let fields = server
        .engine
        .registry_snapshot()
        .vector_filter_fields("chunks", "embedding");
    assert_eq!(fields.len(), 8);
    server.shutdown().await;
}

/// Scene with `vectorIndex` and `filterFields: ["current", "kind"]`, plus an insert and a patch.
fn write_scene() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("vitral-vectors-write-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let scene = r#"vectorIndex("chunks", "embedding", 3, { filterFields: ["current", "kind"] });

const CHUNKS_FIELDS = {
  current: v.optional(v.boolean()),
  kind: v.optional(v.string()),
  note: v.optional(v.string()),
  embedding: v.optional(v.array(v.number())),
};

function chunksPick(args) {
  const out = {};
  for (const name of ["current", "kind", "note", "embedding"]) {
    if (args[name] !== undefined) out[name] = args[name];
  }
  return out;
}

mutation("chunksAdd", {
  args: { id: v.string(), ...CHUNKS_FIELDS },
  access: "project",
  handler: async (ctx, args) => {
    await ctx.db.insert("chunks", { id: args.id, tenantId: "tA", ...chunksPick(args) });
    return null;
  },
});

mutation("chunksPatch", {
  args: { id: v.string(), ...CHUNKS_FIELDS },
  access: "project",
  handler: async (ctx, args) => {
    await ctx.db.patch("chunks", args.id, chunksPick(args));
    return null;
  },
});
"#;
    std::fs::write(dir.join("app.ts"), scene).unwrap();
    dir
}

/// `(binary embedding, filter, xmin)` of the document's `vectors` row.
async fn vector_row(server: &TestServer, id: &str) -> Option<(Vec<u8>, Value, String)> {
    sqlx::query_as(
        "SELECT public.vector_send(embedding), filter, xmin::text FROM vectors \
         WHERE table_name = 'chunks' AND id = $1 AND field = 'embedding'",
    )
    .bind(id)
    .fetch_optional(server.pool())
    .await
    .unwrap()
}

async fn ok(client: &WsClient, id: &str, func: &str, args: Value) {
    let reply = client.mutate(id, func, args).await.unwrap();
    assert_eq!(reply["type"], "mutation_ok", "{reply}");
}

#[tokio::test]
async fn patch_of_filterFields_changes_filter_and_leaves_embedding_unchanged() {
    let dir = write_scene();
    let server = TestServer::start(&dir, false).await;
    let _ = std::fs::remove_dir_all(&dir);
    let server = server.unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    ok(
        &client,
        "m1",
        "chunksAdd",
        json!({"id": "c1", "current": true, "kind": "faq", "note": "x", "embedding": [0.1, 0.2, 0.3]}),
    )
    .await;
    let (embedding, filter, xmin) = vector_row(&server, "c1").await.unwrap();
    // The projection carries only the filterFields; `note` is not included.
    assert_eq!(filter, json!({"current": true, "kind": "faq"}));

    ok(
        &client,
        "m2",
        "chunksPatch",
        json!({"id": "c1", "current": false}),
    )
    .await;
    let (embedding2, filter2, xmin2) = vector_row(&server, "c1").await.unwrap();
    assert_eq!(embedding2, embedding, "embedding should not change");
    assert_eq!(filter2, json!({"current": false, "kind": "faq"}));
    assert_ne!(xmin2, xmin, "the row should have been updated");

    // A field that is neither a filter nor the vector: the `vectors` row is not touched.
    ok(
        &client,
        "m3",
        "chunksPatch",
        json!({"id": "c1", "note": "y"}),
    )
    .await;
    let after_note = vector_row(&server, "c1").await.unwrap();
    assert_eq!(
        after_note,
        (embedding2.clone(), filter2.clone(), xmin2.clone())
    );
    let note: String = sqlx::query_scalar(
        "SELECT data->>'note' FROM documents WHERE table_name = 'chunks' AND id = 'c1'",
    )
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert_eq!(note, "y");

    // A filter set to the same value does not touch it either.
    ok(
        &client,
        "m4",
        "chunksPatch",
        json!({"id": "c1", "kind": "faq"}),
    )
    .await;
    assert_eq!(vector_row(&server, "c1").await.unwrap().2, xmin2);

    // Changing the vector rewrites `embedding` and keeps the projection.
    ok(
        &client,
        "m5",
        "chunksPatch",
        json!({"id": "c1", "embedding": [0.3, 0.2, 0.1]}),
    )
    .await;
    let (embedding3, filter3, _) = vector_row(&server, "c1").await.unwrap();
    assert_ne!(embedding3, embedding2);
    assert_eq!(filter3, filter2);

    // If the row is missing, a filter-only patch writes it in full.
    sqlx::query("DELETE FROM vectors WHERE table_name = 'chunks' AND id = 'c1'")
        .execute(server.pool())
        .await
        .unwrap();
    ok(
        &client,
        "m6",
        "chunksPatch",
        json!({"id": "c1", "kind": "doc"}),
    )
    .await;
    let (embedding4, filter4, _) = vector_row(&server, "c1").await.unwrap();
    assert_eq!(embedding4, embedding3);
    assert_eq!(filter4, json!({"current": false, "kind": "doc"}));
    server.shutdown().await;
}

// --- `filter` in `ctx.db.vectorSearch` ---

/// Scene with `filterFields: ["current", "kind", "meta", "n"]`, a batch insert, and reads:
/// `vectorSearch` with `filter`, and `where` on `n` for comparison.
fn query_scene(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("vitral-vectors-q-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let scene = r#"vectorIndex("chunks", "embedding", 3, { filterFields: ["current", "kind", "meta", "n"] });

mutation("chunksAddMany", {
  args: { tenantId: v.string(), docs: v.array(v.any()) },
  access: "project",
  handler: async (ctx, args) => {
    for (const doc of args.docs) await ctx.db.insert("chunks", { ...doc, tenantId: args.tenantId });
    return null;
  },
});

query("chunksNear", {
  args: {
    tenantId: v.string(),
    vector: v.array(v.number()),
    limit: v.optional(v.number()),
    filter: v.optional(v.any()),
  },
  access: "project",
  // Without the rest of the document: one holding an integer ≥ 2^53 does not come back from V8 as a result (serde_v8).
  handler: async (ctx, args) =>
    (await ctx.db.vectorSearch("chunks", {
      tenantId: args.tenantId,
      field: "embedding",
      vector: args.vector,
      limit: args.limit,
      filter: args.filter,
    })).map((hit) => ({
      document: { id: hit.document.id, tenantId: hit.document.tenantId },
      distance: hit.distance,
    })),
});

query("chunksWhereN", {
  args: { tenantId: v.string(), n: v.number() },
  access: "project",
  handler: async (ctx, args) =>
    (await ctx.db.query("chunks").where({ tenantId: args.tenantId, n: args.n }).collect())
      .map((doc) => ({ id: doc.id })),
});
"#;
    std::fs::write(dir.join("app.ts"), scene).unwrap();
    dir
}

async fn start_query_scene(tag: &str) -> TestServer {
    let dir = query_scene(tag);
    let server = TestServer::start(&dir, false).await;
    let _ = std::fs::remove_dir_all(&dir);
    server.unwrap()
}

/// Inserts `docs` into `tenant` in mutations of 500.
async fn add_many(client: &WsClient, tenant: &str, docs: Vec<Value>) {
    for (n, batch) in docs.chunks(500).enumerate() {
        ok(
            client,
            &format!("add-{tenant}-{n}"),
            "chunksAddMany",
            json!({"tenantId": tenant, "docs": batch}),
        )
        .await;
    }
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

async fn near(client: &WsClient, sub: &str, args: Value) -> Value {
    let reply = client.subscribe(sub, "chunksNear", args).await.unwrap();
    assert_eq!(reply["type"], "result", "{reply}");
    reply["result"].clone()
}

/// 90 closer ones that fail on `kind`, 90 closer ones with `current: false`, and 10 farther ones
/// that pass. The same 10 also in tenant B, closer than all of them.
async fn seed_ninety_closer(client: &WsClient) -> Vec<String> {
    let mut docs = Vec::new();
    for i in 0..90 {
        let t = i as f64 * 0.001;
        docs.push(json!({"id": format!("other{i:02}"), "current": true, "kind": "other",
                         "embedding": [1.0, t, 0.0]}));
        docs.push(json!({"id": format!("old{i:02}"), "current": false, "kind": "faq",
                         "embedding": [1.0, 0.0, t]}));
    }
    let mut matching = Vec::new();
    for i in 0..10 {
        let id = format!("match{i:02}");
        docs.push(json!({"id": id, "current": true, "kind": "faq",
                         "meta": {"lang": if i % 2 == 0 { "es" } else { "en" }},
                         "embedding": [0.1, 1.0, i as f64 * 0.1]}));
        matching.push(id);
    }
    add_many(client, "A", docs).await;
    let intruders: Vec<Value> = (0..10)
        .map(|i| json!({"id": format!("b{i:02}"), "current": true, "kind": "faq",
                        "meta": {"lang": "es"}, "embedding": [1.0, 0.0, 0.0]}))
        .collect();
    add_many(client, "B", intruders).await;
    matching
}

#[tokio::test]
async fn with_90_closer_failing_filter_limit_10_returns_the_10_that_pass() {
    let server = start_query_scene("ninety").await;
    let client = WsClient::connect(&server.url).await.unwrap();
    let matching = seed_ninety_closer(&client).await;
    let filter = json!({"current": true, "kind": "faq"});
    let found = near(
        &client,
        "c1",
        json!({"tenantId": "A", "vector": [1.0, 0.0, 0.0], "limit": 10, "filter": filter}),
    )
    .await;
    assert_eq!(sorted(ids(&found)), matching, "{found}");
    for hit in found.as_array().unwrap() {
        assert_eq!(hit["document"]["tenantId"], "A", "{hit}");
    }
    // Without filter, the 10 nearest are all ones that fail.
    let unfiltered = near(
        &client,
        "c2",
        json!({"tenantId": "A", "vector": [1.0, 0.0, 0.0], "limit": 10}),
    )
    .await;
    assert!(ids(&unfiltered).iter().all(|id| !id.starts_with("match")), "{unfiltered}");

    // Through the forced HNSW path (as with a large tenant) the result is the same: the
    // predicate goes before the LIMIT and the iterative scan continues until it is filled.
    let spec = filter.as_object().cloned();
    let fields = server.engine.registry_snapshot().vector_filter_fields("chunks", "embedding");
    let compiled = vitral::search::compile_filter(spec.as_ref(), &fields).unwrap();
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
        vitral::registry::VectorType::Vector,
    )
    .await
    .unwrap();
    let hnsw_ids: Vec<String> =
        rows.iter().map(|(doc, _)| doc["id"].as_str().unwrap().to_string()).collect();
    assert_eq!(sorted(hnsw_ids), matching);
    tx.rollback().await.unwrap();
    server.shutdown().await;
}

#[tokio::test]
async fn list_is_OR_keys_are_AND_and_dotted_paths_work() {
    let server = start_query_scene("or").await;
    let client = WsClient::connect(&server.url).await.unwrap();
    let matching = seed_ninety_closer(&client).await;
    add_many(
        &client,
        "A",
        vec![json!({"id": "doc0", "current": true, "kind": "doc", "embedding": [0.0, 0.0, 1.0]})],
    )
    .await;
    let q = |sub: &'static str, filter: Value| {
        let client = &client;
        async move {
            near(
                client,
                sub,
                json!({"tenantId": "A", "vector": [1.0, 0.0, 0.0], "limit": 100, "filter": filter}),
            )
            .await
        }
    };
    // OR within the list, against a string field.
    let either = q("c1", json!({"current": true, "kind": ["faq", "doc"]})).await;
    let mut expected = matching.clone();
    expected.insert(0, "doc0".to_string());
    assert_eq!(sorted(ids(&either)), expected);
    // A boolean in the list too.
    let any_current = q("c2", json!({"kind": "faq", "current": [true, false]})).await;
    assert_eq!(ids(&any_current).len(), 100, "90 old + 10 match");
    // Dotted path inside a declared field.
    let spanish = q("c3", json!({"kind": "faq", "meta.lang": "es"})).await;
    assert_eq!(
        sorted(ids(&spanish)),
        vec!["match00", "match02", "match04", "match06", "match08"]
    );
    // No results from B, even though B has the nearest ones and they pass the filter.
    for result in [&either, &any_current, &spanish] {
        assert!(ids(result).iter().all(|id| !id.starts_with('b')), "{result}");
    }
    // A value that is not present: empty.
    assert!(ids(&q("c4", json!({"kind": "nothing"})).await).is_empty());
    server.shutdown().await;
}

#[tokio::test]
async fn field_outside_filterFields_is_error() {
    let server = start_query_scene("undeclared").await;
    let client = WsClient::connect(&server.url).await.unwrap();
    for (sub, filter, expected) in [
        ("c1", json!({"note": "x"}), "note is not in the index's filterFields"),
        ("c2", json!({"current": null}), "each value must be a string, number or boolean"),
        ("c3", json!({"kind": []}), "empty list"),
        // `#>` would read `0` as an array index and `@>` as a key: an all-digit segment is an error.
        ("c4", json!({"tags.0": 5}), "only digits"),
        ("c5", json!({"kind.0": "x"}), "only digits"),
    ] {
        let reply = client
            .subscribe(
                sub,
                "chunksNear",
                json!({"tenantId": "A", "vector": [1.0, 0.0, 0.0], "filter": filter}),
            )
            .await
            .unwrap();
        assert_eq!(reply["type"], "error", "{reply}");
        assert!(reply["message"].as_str().unwrap().contains(expected), "{reply}");
    }
    server.shutdown().await;
}

#[tokio::test]
async fn large_integers_match_the_same_by_where_and_by_filter() {
    let server = start_query_scene("bigint").await;
    let client = WsClient::connect(&server.url).await.unwrap();
    // Large integers a scene can store (V8 sends them as f64): 2^53, 2^53 + 2, 2^60,
    // 2^70 (outside i64: stays a float), and -2^63.
    let stored = [
        ("p53", json!(9007199254740992_i64)),
        ("p53b", json!(9007199254740994_i64)),
        ("p60", json!(1152921504606846976_i64)),
        ("p70", json!(2f64.powi(70))),
        ("neg63", json!(i64::MIN)),
        ("small", json!(2)),
    ];
    let docs: Vec<Value> = stored
        .iter()
        .map(|(id, n)| json!({"id": id, "n": n, "embedding": [1.0, 0.0, 0.0]}))
        .collect();
    add_many(&client, "A", docs).await;
    let one = |id: &str| vec![id.to_string()];
    // 2^53 + 1 reaches V8 as 2^53: `where` and `filter` compare it as f64.
    for (sub, (n, want)) in [
        (json!(9007199254740992_i64), one("p53")),
        (json!(9007199254740993_i64), one("p53")),
        (json!(9007199254740994_i64), one("p53b")),
        (json!(1152921504606846976_i64), one("p60")),
        (json!(2f64.powi(70)), one("p70")),
        (json!(i64::MIN), one("neg63")),
        (json!(2.0), one("small")),
        (json!(1152921504606846977_i64 + 1000), vec![]),
    ]
    .into_iter()
    .enumerate()
    {
        let by_where = client
            .subscribe(&format!("w{sub}"), "chunksWhereN", json!({"tenantId": "A", "n": n}))
            .await
            .unwrap();
        assert_eq!(by_where["type"], "result", "{by_where}");
        let where_ids: Vec<String> = by_where["result"]
            .as_array()
            .unwrap()
            .iter()
            .map(|doc| doc["id"].as_str().unwrap().to_string())
            .collect();
        let by_filter = near(
            &client,
            &format!("f{sub}"),
            json!({"tenantId": "A", "vector": [1.0, 0.0, 0.0], "filter": {"n": n}}),
        )
        .await;
        assert_eq!(where_ids, want, "where {n}");
        assert_eq!(ids(&by_filter), want, "filter {n}");
        // Also inside a list.
        let in_list = near(
            &client,
            &format!("l{sub}"),
            json!({"tenantId": "A", "vector": [1.0, 0.0, 0.0], "filter": {"n": [n, "nothing"]}}),
        )
        .await;
        assert_eq!(ids(&in_list), want, "lista {n}");
    }
    server.shutdown().await;
}

/// With seqscan, bitmapscan, and sort turned off, the planner prefers the HNSW
/// when the SQL allows it.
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
async fn explain_filter_is_Filter_of_hnsw_Index_Scan() {
    let server = start_query_scene("explain").await;
    let client = WsClient::connect(&server.url).await.unwrap();
    seed_ninety_closer(&client).await;
    sqlx::query("ANALYZE vectors").execute(server.pool()).await.unwrap();
    let spec = json!({"current": true, "kind": ["faq", "doc"], "n": 3});
    let fields = server.engine.registry_snapshot().vector_filter_fields("chunks", "embedding");
    let compiled =
        vitral::search::compile_filter(spec.as_object(), &fields).unwrap();
    let mut tx = server.pool().begin().await.unwrap();
    prefer_hnsw(&mut tx).await;
    let plan = vitral::search::explain_vector_rows(
        &mut tx,
        "chunks",
        "A",
        "embedding",
        &[1.0, 0.0, 0.0],
        10,
        &compiled,
        vitral::search::VectorPath::Hnsw,
        vitral::registry::VectorType::Vector,
    )
    .await
    .unwrap();
    let lines: Vec<&str> = plan.lines().collect();
    let scan = lines
        .iter()
        .position(|line| line.contains("Index Scan using vectors_hnsw on vectors v"))
        .unwrap_or_else(|| panic!("no HNSW Index Scan:\n{plan}"));
    // The `Filter:` line that follows the scan (before the next node) carries the tenant and the filter.
    let filter_line = lines[scan + 1..]
        .iter()
        .take_while(|line| !line.contains("->"))
        .find(|line| line.trim_start().starts_with("Filter:"))
        .unwrap_or_else(|| panic!("the scan has no Filter:\n{plan}"));
    assert!(filter_line.contains("filter @> ANY"), "{plan}");
    assert!(filter_line.contains("jsonb_typeof"), "{plan}");
    assert!(filter_line.contains("tenant_id"), "{plan}");
    // A `Join Filter` may appear with the join key (`v.id = d.id`), never with the predicate.
    for line in lines.iter().filter(|line| line.contains("Join Filter")) {
        assert!(
            !line.contains("filter @>") && !line.contains("tenant_id") && !line.contains("jsonb"),
            "{plan}"
        );
    }

    // The exact path does not use the HNSW, even with the planner pushed toward it.
    let exact = vitral::search::explain_vector_rows(
        &mut tx,
        "chunks",
        "A",
        "embedding",
        &[1.0, 0.0, 0.0],
        10,
        &compiled,
        vitral::search::VectorPath::Exact,
        vitral::registry::VectorType::Vector,
    )
    .await
    .unwrap();
    assert!(!exact.contains("vectors_hnsw"), "{exact}");
    tx.rollback().await.unwrap();
    server.shutdown().await;
}

#[tokio::test]
async fn small_tenant_among_many_rows_of_large_one_gets_all_its_own() {
    let server = start_query_scene("tiny").await;
    let client = WsClient::connect(&server.url).await.unwrap();
    // The large one: 3000 rows, all closer to the query than any of the small one's.
    let big: Vec<Value> = (0..3000)
        .map(|i| json!({"id": format!("g{i:04}"), "current": true, "kind": "faq",
                        "embedding": [1.0, (i % 50) as f64 * 0.001, (i / 50) as f64 * 0.001]}))
        .collect();
    add_many(&client, "big", big).await;
    // The small one: 12 far rows, 3 of them `kind: "doc"`.
    let tiny: Vec<Value> = (0..12)
        .map(|i| json!({"id": format!("t{i:02}"), "current": true,
                        "kind": if i % 4 == 0 { "doc" } else { "faq" },
                        "embedding": [0.5, 1.0, i as f64 * 0.1]}))
        .collect();
    add_many(&client, "tiny", tiny).await;
    sqlx::query("ANALYZE vectors").execute(server.pool()).await.unwrap();

    // The limit is respected and the order is exact: t00 … t09 (increasingly far).
    let found = near(
        &client,
        "c1",
        json!({"tenantId": "tiny", "vector": [1.0, 0.0, 0.0], "limit": 10}),
    )
    .await;
    let expected: Vec<String> = (0..10).map(|i| format!("t{i:02}")).collect();
    assert_eq!(ids(&found), expected, "{found}");
    let distances: Vec<f64> = found
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["distance"].as_f64().unwrap())
        .collect();
    assert!(distances.windows(2).all(|pair| pair[0] < pair[1]), "{distances:?}");

    // With filter, every row that passes, even if fewer than the limit.
    let docs = near(
        &client,
        "c2",
        json!({"tenantId": "tiny", "vector": [1.0, 0.0, 0.0], "limit": 10, "filter": {"kind": "doc"}}),
    )
    .await;
    assert_eq!(ids(&docs), vec!["t00", "t04", "t08"], "{docs}");

    // The engine chose the exact path for both tenants (they are under the threshold).
    let mut tx = server.pool().begin().await.unwrap();
    for tenant in ["tiny", "big"] {
        let path = vitral::search::choose_vector_path(
            &mut tx,
            "chunks",
            tenant,
            "embedding",
            &vitral::search::Filter::default(),
        )
        .await
        .unwrap();
        assert_eq!(path, vitral::search::VectorPath::Exact, "{tenant}");
    }
    tx.rollback().await.unwrap();
    server.shutdown().await;
}

#[tokio::test]
async fn filtered_search_does_not_wake_on_another_tenants_write() {
    let server = start_query_scene("wake").await;
    let client = WsClient::connect(&server.url).await.unwrap();
    let args = json!({"tenantId": "A", "vector": [1.0, 0.0, 0.0], "filter": {"current": true}});
    let photo = client.subscribe("c1", "chunksNear", args).await.unwrap();
    assert_eq!(photo["type"], "result", "{photo}");
    assert!(ids(&photo["result"]).is_empty(), "{photo}");
    let before = harness::as_i64(&photo["commit"]);
    add_many(
        &client,
        "B",
        vec![json!({"id": "b1", "current": true, "embedding": [1.0, 0.0, 0.0]})],
    )
    .await;
    harness::settle_fanout(&server.engine, &client).await;
    assert_eq!(client.results("c1").len(), 1, "B should not wake A's query");
    add_many(
        &client,
        "A",
        vec![json!({"id": "a1", "current": true, "embedding": [1.0, 0.0, 0.0]})],
    )
    .await;
    let woken = client
        .wait_match(
            |msg| {
                msg["type"] == "result"
                    && msg["id"] == "c1"
                    && harness::as_i64(&msg["commit"]) > before
            },
            Duration::from_secs(10),
        )
        .await
        .unwrap();
    assert_eq!(ids(&woken["result"]), vec!["a1"]);
    server.shutdown().await;
}
