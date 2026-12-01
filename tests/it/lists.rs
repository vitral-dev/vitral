use std::time::Duration;

use vitral::harness::{self, TestServer, WsClient};
use serde_json::{Value, json};

const LIST_SCENE: &str = r#"
query("listItems", {
  access: { public: "test: index reads and pagination" },
  args: {
    tenantId: v.string(),
    order: v.optional(v.string()),
    take: v.optional(v.number()),
  },
  handler: async (ctx, args) => {
    const q = ctx.db.query("items").where({ tenantId: args.tenantId });
    if (args.order === "desc") q.order("desc");
    if (typeof args.take === "number") q.take(args.take);
    return await q.list();
  },
});

query("listTagged", {
  access: { public: "test: index reads and pagination" },
  args: { tenantId: v.string(), tag: v.string(), take: v.number() },
  handler: async (ctx, args) => {
    return await ctx.db
      .query("items")
      .where({ tenantId: args.tenantId, tag: args.tag })
      .order("desc")
      .take(args.take)
      .list();
  },
});

mutation("addItem", {
  access: { public: "test: index reads and pagination" },
  args: { tenantId: v.string(), id: v.string(), tag: v.optional(v.string()) },
  handler: async (ctx, args) => {
    const doc = { id: args.id, tenantId: args.tenantId };
    if (typeof args.tag === "string") doc.tag = args.tag;
    await ctx.db.insert("items", doc);
  },
});
"#;

fn ids(result: &Value) -> Vec<String> {
    result
        .as_array()
        .unwrap_or(&Vec::new())
        .iter()
        .filter_map(|doc| doc.get("id").and_then(Value::as_str).map(str::to_string))
        .collect()
}

fn scene_dir(name: &str) -> std::path::PathBuf {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("vitral-{name}-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("list.ts"), LIST_SCENE).unwrap();
    dir
}

#[tokio::test]
async fn tenant_only_list_orders_trims_and_leaves_jsonb_to_rust() {
    let dir = scene_dir("list-take");
    let server = TestServer::start(&dir, false).await.unwrap();
    harness::seed(server.pool(), "items", "a", "A", json!({"tag": "red"}))
        .await
        .unwrap();
    harness::seed(server.pool(), "items", "b", "A", json!({"tag": "blue"}))
        .await
        .unwrap();
    harness::seed(server.pool(), "items", "c", "A", json!({"tag": "red"}))
        .await
        .unwrap();
    harness::seed(server.pool(), "items", "d", "A", json!({"tag": "blue"}))
        .await
        .unwrap();
    harness::seed(server.pool(), "items", "z", "B", json!({"tag": "red"}))
        .await
        .unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();

    let desc = client
        .subscribe(
            "desc",
            "listItems",
            json!({"tenantId": "A", "order": "desc"}),
        )
        .await
        .unwrap();
    assert_eq!(desc["type"], "result", "{desc}");
    assert_eq!(ids(&desc["result"]), vec!["d", "c", "b", "a"]);

    let page = client
        .subscribe(
            "page",
            "listItems",
            json!({"tenantId": "A", "order": "desc", "take": 2}),
        )
        .await
        .unwrap();
    assert_eq!(page["type"], "result", "{page}");
    assert_eq!(ids(&page["result"]), vec!["d", "c"]);

    let asc = client
        .subscribe("asc", "listItems", json!({"tenantId": "A", "take": 1}))
        .await
        .unwrap();
    assert_eq!(asc["type"], "result", "{asc}");
    assert_eq!(ids(&asc["result"]), vec!["a"]);

    let zero = client
        .subscribe("zero", "listItems", json!({"tenantId": "A", "take": 0}))
        .await
        .unwrap();
    assert_eq!(zero["type"], "result", "{zero}");
    assert!(zero["result"].as_array().unwrap().is_empty());
    let zero_commit = harness::as_i64(&zero["commit"]);

    let negative = client
        .subscribe("neg", "listItems", json!({"tenantId": "A", "take": -1}))
        .await
        .unwrap();
    assert_eq!(negative["type"], "error", "{negative}");
    assert!(
        negative["message"]
            .as_str()
            .unwrap_or("")
            .contains("negative take"),
        "{negative}"
    );

    let tagged = client
        .subscribe(
            "tag",
            "listTagged",
            json!({"tenantId": "A", "tag": "red", "take": 1}),
        )
        .await
        .unwrap();
    assert_eq!(tagged["type"], "result", "{tagged}");
    assert_eq!(ids(&tagged["result"]), vec!["c"]);

    let created = client
        .mutate("m1", "addItem", json!({"tenantId": "A", "id": "e"}))
        .await
        .unwrap();
    assert_eq!(created["type"], "mutation_ok", "{created}");
    let woken = client
        .wait_match(
            |msg| {
                msg["type"] == "result"
                    && msg["id"] == "page"
                    && harness::as_i64(&msg["commit"]) > harness::as_i64(&page["commit"])
            },
            Duration::from_secs(10),
        )
        .await
        .unwrap();
    assert_eq!(ids(&woken["result"]), vec!["e", "d"]);
    harness::settle_fanout(&server.engine, &client).await;
    let shots = client.results("zero");
    assert!(shots.len() >= 2, "{shots:?}");
    let last = shots.last().unwrap();
    assert!(last["result"].as_array().unwrap().is_empty(), "{last}");
    assert!(harness::as_i64(&last["commit"]) > zero_commit);
    assert_eq!(client.results("tag").len(), 1);
    server.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn tenant_only_list_without_take_keeps_5000_error() {
    let dir = scene_dir("list-cap");
    let server = TestServer::start(&dir, false).await.unwrap();
    let total = i32::try_from(vitral::limits::LIST_CAP).unwrap() + 10;
    sqlx::query(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) \
         SELECT 'items', 'i' || lpad(g::text, 5, '0'), 'A', \
                jsonb_build_object('id', 'i' || lpad(g::text, 5, '0'), 'tenantId', 'A'), 1 \
         FROM generate_series(1, $1) AS g",
    )
    .bind(total)
    .execute(server.pool())
    .await
    .unwrap();
    harness::seed(server.pool(), "items", "i99999", "B", json!({}))
        .await
        .unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let err = client
        .subscribe("all", "listItems", json!({"tenantId": "A"}))
        .await
        .unwrap();
    assert_eq!(err["type"], "error", "{err}");
    assert_eq!(err["message"], "the query exceeds 5000 documents; use take");
    let page = client
        .subscribe(
            "page",
            "listItems",
            json!({"tenantId": "A", "order": "desc", "take": 2}),
        )
        .await
        .unwrap();
    assert_eq!(page["type"], "result", "{page}");
    let n = vitral::limits::LIST_CAP + 10;
    assert_eq!(
        ids(&page["result"]),
        vec![format!("i{n:05}"), format!("i{:05}", n - 1)]
    );
    let first = client
        .subscribe("asc", "listItems", json!({"tenantId": "A", "take": 1}))
        .await
        .unwrap();
    assert_eq!(first["type"], "result", "{first}");
    assert_eq!(ids(&first["result"]), vec!["i00001".to_string()]);
    server.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

async fn index_valid(server: &TestServer, name: &str) -> Option<bool> {
    sqlx::query_scalar("SELECT i.indisvalid FROM pg_index i WHERE i.indexrelid = to_regclass($1)")
        .bind(name)
        .fetch_optional(server.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn tenant_list_comes_from_table_tenant_id_index_without_sort() {
    let dir = scene_dir("list-index");
    let server = TestServer::start(&dir, false).await.unwrap();
    assert_eq!(
        index_valid(&server, "documents_tenant_id").await,
        Some(true)
    );
    let columns: Vec<String> = sqlx::query_scalar(
        "SELECT a.attname::text FROM pg_index i \
         CROSS JOIN LATERAL unnest(i.indkey) WITH ORDINALITY AS k(attnum, ord) \
         JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = k.attnum \
         WHERE i.indexrelid = to_regclass('documents_tenant_id') ORDER BY k.ord",
    )
    .fetch_all(server.pool())
    .await
    .unwrap();
    assert_eq!(columns, vec!["table_name", "tenant_id", "id"]);

    for n in 0..200 {
        let tenant = if n % 2 == 0 { "A" } else { "B" };
        harness::seed(
            server.pool(),
            "items",
            &format!("i{n:05}"),
            tenant,
            json!({}),
        )
        .await
        .unwrap();
    }
    let mut tx = server.pool().begin().await.unwrap();
    sqlx::query("SET LOCAL enable_seqscan = off")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("ANALYZE documents")
        .execute(&mut *tx)
        .await
        .unwrap();
    let plan: Vec<String> = sqlx::query_scalar(
        "EXPLAIN SELECT id, tenant_id, data, version FROM documents \
         WHERE table_name = 'items' AND tenant_id = 'A' ORDER BY id DESC LIMIT 2",
    )
    .fetch_all(&mut *tx)
    .await
    .unwrap();
    let _ = tx.rollback().await;
    let plan = plan.join("\n");
    assert!(plan.contains("documents_tenant_id"), "{plan}");
    assert!(!plan.contains("Sort"), "{plan}");
    server.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn apply_schema_recreates_index_if_missing() {
    let dir = scene_dir("list-index-again");
    let server = TestServer::start(&dir, false).await.unwrap();
    sqlx::query("DROP INDEX documents_tenant_id")
        .execute(server.pool())
        .await
        .unwrap();
    assert_eq!(index_valid(&server, "documents_tenant_id").await, None);
    vitral::db::apply_schema(server.pool()).await.unwrap();
    assert_eq!(
        index_valid(&server, "documents_tenant_id").await,
        Some(true)
    );
    // Again on a complete schema: it neither fails nor duplicates.
    vitral::db::apply_schema(server.pool()).await.unwrap();
    assert_eq!(index_valid(&server, "effects_job").await, Some(true));
    server.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

const FILTER_SCENE: &str = r#"
query("byTag", {
  access: { public: "test: index reads and pagination" },
  args: { tag: v.string(), order: v.optional(v.string()), take: v.optional(v.number()) },
  handler: async (ctx, args) => {
    const q = ctx.db.query("items").where({ tag: args.tag });
    if (args.order === "desc") q.order("desc");
    if (typeof args.take === "number") q.take(args.take);
    return await q.list();
  },
});

query("byTenantTag", {
  access: { public: "test: index reads and pagination" },
  args: { tenantId: v.string(), tag: v.string(), take: v.optional(v.number()) },
  handler: async (ctx, args) => {
    const q = ctx.db.query("items").where({ tenantId: args.tenantId, tag: args.tag });
    if (typeof args.take === "number") q.take(args.take);
    return await q.list();
  },
});

query("byTenantN", {
  access: { public: "test: index reads and pagination" },
  args: { tenantId: v.string(), n: v.number() },
  handler: async (ctx, args) => {
    return await ctx.db.query("items").where({ tenantId: args.tenantId, n: args.n }).list();
  },
});
"#;

async fn seed_many(server: &TestServer, tenant: &str, prefix: &str, from: i32, to: i32, red_every: i32) {
    sqlx::query(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) \
         SELECT 'items', $1 || lpad(g::text, 5, '0'), $2, \
                jsonb_build_object('id', $1 || lpad(g::text, 5, '0'), 'tenantId', $2, 'n', g, \
                                   'tag', CASE WHEN g % $5 = 0 THEN 'red' ELSE 'blue' END), 1 \
         FROM generate_series($3, $4) AS g",
    )
    .bind(prefix)
    .bind(tenant)
    .bind(from)
    .bind(to)
    .bind(red_every)
    .execute(server.pool())
    .await
    .unwrap();
}

#[tokio::test]
async fn filtered_list_walks_pages_and_keeps_order_and_cap() {
    let dir = scene_dir("list-filter");
    std::fs::write(dir.join("list.ts"), FILTER_SCENE).unwrap();
    let server = TestServer::start(&dir, false).await.unwrap();
    // 2500 for A (red every 3rd) and 10 red for B, with ids that sort after A's.
    seed_many(&server, "A", "i", 1, 2500, 3).await;
    seed_many(&server, "B", "z", 1, 10, 1).await;
    let client = WsClient::connect(&server.url).await.unwrap();

    // Without tenantId: crosses tenants and comes from the end by id.
    let last = client
        .subscribe("last", "byTag", json!({"tag": "red", "order": "desc", "take": 3}))
        .await
        .unwrap();
    assert_eq!(last["type"], "result", "{last}");
    assert_eq!(ids(&last["result"]), vec!["z00010", "z00009", "z00008"]);
    let first = client
        .subscribe("first", "byTag", json!({"tag": "red", "take": 2}))
        .await
        .unwrap();
    assert_eq!(ids(&first["result"]), vec!["i00003", "i00006"]);

    // With tenantId and another field, no take: all of A's red items, in order.
    let all = client
        .subscribe("all", "byTenantTag", json!({"tenantId": "A", "tag": "red"}))
        .await
        .unwrap();
    assert_eq!(all["type"], "result", "{all}");
    let got = ids(&all["result"]);
    let want: Vec<String> = (1..=2500).filter(|g| g % 3 == 0).map(|g| format!("i{g:05}")).collect();
    assert_eq!(got, want);

    // A number isn't filtered in SQL: A's 2500 rows are walked in three pages and the match
    // turns up in the third.
    let n = client
        .subscribe("n", "byTenantN", json!({"tenantId": "A", "n": 2400}))
        .await
        .unwrap();
    assert_eq!(ids(&n["result"]), vec!["i02400"]);

    // A string with \0 is not sent to Postgres (jsonb rejects it): nothing is found.
    let nul = client
        .subscribe("nul", "byTag", json!({"tag": "re\0d", "take": 5}))
        .await
        .unwrap();
    assert_eq!(nul["type"], "result", "{nul}");
    assert!(nul["result"].as_array().unwrap().is_empty(), "{nul}");

    // Descending without take across several pages: 1250 red items for D plus the earlier ones.
    seed_many(&server, "D", "d", 1, 2500, 2).await;
    let desc = client
        .subscribe("desc", "byTag", json!({"tag": "red", "order": "desc"}))
        .await
        .unwrap();
    assert_eq!(desc["type"], "result", "{desc}");
    let mut want_desc: Vec<String> = (1..=2500).filter(|g| g % 3 == 0).map(|g| format!("i{g:05}")).collect();
    want_desc.extend((1..=2500).filter(|g| g % 2 == 0).map(|g| format!("d{g:05}")));
    want_desc.extend((1..=10).map(|g| format!("z{g:05}")));
    want_desc.sort();
    want_desc.reverse();
    assert_eq!(want_desc.len(), 833 + 1250 + 10);
    assert_eq!(ids(&desc["result"]), want_desc);

    // More than 5000 matches without take is still the usual error; with take it isn't.
    seed_many(&server, "C", "c", 1, i32::try_from(vitral::limits::LIST_CAP).unwrap() + 5, 1).await;
    let err = client
        .subscribe("cap", "byTenantTag", json!({"tenantId": "C", "tag": "red"}))
        .await
        .unwrap();
    assert_eq!(err["type"], "error", "{err}");
    assert_eq!(err["message"], "the query exceeds 5000 documents; use take");
    let some = client
        .subscribe("some", "byTenantTag", json!({"tenantId": "C", "tag": "red", "take": 2}))
        .await
        .unwrap();
    assert_eq!(ids(&some["result"]), vec!["c00001", "c00002"]);
    server.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}
