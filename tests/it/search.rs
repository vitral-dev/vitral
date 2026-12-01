#![allow(non_snake_case)]
use std::time::Duration;

use vitral::harness::{self, TestServer, WsClient};
use vitral::registry::{IndexPlan, SearchLanguage};
use vitral::search::{self, BACKFILL_BATCH};
use serde_json::{Value, json};

fn titles(result: &Value) -> Vec<String> {
    result
        .as_array()
        .unwrap_or(&Vec::new())
        .iter()
        .filter_map(|doc| doc.get("title").and_then(Value::as_str).map(str::to_string))
        .collect()
}

#[tokio::test]
async fn word_appears_in_A() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let created = client
        .mutate(
            "m1",
            "addTask",
            json!({"tenantId": "A", "title": "Pagar al proveedor"}),
        )
        .await
        .unwrap();
    assert_eq!(created["type"], "mutation_ok", "{created}");
    let found = client
        .subscribe(
            "c1",
            "searchTasks",
            json!({"tenantId": "A", "text": "proveedor"}),
        )
        .await
        .unwrap();
    assert_eq!(found["type"], "result", "{found}");
    assert_eq!(
        titles(&found["result"]),
        vec!["Pagar al proveedor".to_string()]
    );
    server.shutdown().await;
}

#[tokio::test]
async fn same_word_in_B_does_not_appear() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let created_a = client
        .mutate(
            "ma",
            "addTask",
            json!({"tenantId": "A", "title": "Pagar al proveedor"}),
        )
        .await
        .unwrap();
    assert_eq!(created_a["type"], "mutation_ok", "{created_a}");
    let created_b = client
        .mutate(
            "mb",
            "addTask",
            json!({"tenantId": "B", "title": "Pagar al proveedor"}),
        )
        .await
        .unwrap();
    assert_eq!(created_b["type"], "mutation_ok", "{created_b}");
    let found = client
        .subscribe(
            "c1",
            "searchTasks",
            json!({"tenantId": "A", "text": "proveedor"}),
        )
        .await
        .unwrap();
    assert_eq!(found["type"], "result", "{found}");
    assert_eq!(
        titles(&found["result"]),
        vec!["Pagar al proveedor".to_string()]
    );
    assert_eq!(found["result"][0]["tenantId"], "A", "{found}");
    let found_b = client
        .subscribe(
            "c2",
            "searchTasks",
            json!({"tenantId": "B", "text": "proveedor"}),
        )
        .await
        .unwrap();
    assert_eq!(found_b["type"], "result", "{found_b}");
    assert_eq!(titles(&found_b["result"]).len(), 1, "{found_b}");
    server.shutdown().await;
}

#[tokio::test]
async fn document_without_word_does_not_appear() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let with_word = client
        .mutate(
            "m1",
            "addTask",
            json!({"tenantId": "A", "title": "Pagar al proveedor"}),
        )
        .await
        .unwrap();
    assert_eq!(with_word["type"], "mutation_ok", "{with_word}");
    let without = client
        .mutate(
            "m2",
            "addTask",
            json!({"tenantId": "A", "title": "Inventario del local"}),
        )
        .await
        .unwrap();
    assert_eq!(without["type"], "mutation_ok", "{without}");
    let found = client
        .subscribe(
            "c1",
            "searchTasks",
            json!({"tenantId": "A", "text": "proveedor"}),
        )
        .await
        .unwrap();
    assert_eq!(found["type"], "result", "{found}");
    assert_eq!(
        titles(&found["result"]),
        vec!["Pagar al proveedor".to_string()]
    );
    server.shutdown().await;
}

#[tokio::test]
async fn subscribed_search_wakes_on_insert_from_A_but_not_from_B() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let photo = client
        .subscribe(
            "c1",
            "searchTasks",
            json!({"tenantId": "A", "text": "proveedor"}),
        )
        .await
        .unwrap();
    assert_eq!(photo["type"], "result", "{photo}");
    assert!(titles(&photo["result"]).is_empty(), "{photo}");
    let before = harness::as_i64(&photo["commit"]);
    let created_b = client
        .mutate(
            "mb",
            "addTask",
            json!({"tenantId": "B", "title": "Pagar al proveedor"}),
        )
        .await
        .unwrap();
    assert_eq!(created_b["type"], "mutation_ok", "{created_b}");
    harness::settle_fanout(&server.engine, &client).await;
    assert_eq!(client.results("c1").len(), 1);
    let created_a = client
        .mutate(
            "ma",
            "addTask",
            json!({"tenantId": "A", "title": "Pagar al proveedor"}),
        )
        .await
        .unwrap();
    assert_eq!(created_a["type"], "mutation_ok", "{created_a}");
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
    assert_eq!(
        titles(&woken["result"]),
        vec!["Pagar al proveedor".to_string()]
    );
    assert!(harness::as_i64(&woken["commit"]) > before);
    server.shutdown().await;
}

// ---- `searchIndex(table, field, { language })` ----

fn language_dir() -> std::path::PathBuf {
    harness::fixtures_dir().join("language")
}

fn bodies(result: &Value) -> Vec<String> {
    result
        .as_array()
        .unwrap_or(&Vec::new())
        .iter()
        .filter_map(|b| b.as_str().map(str::to_string))
        .collect()
}

async fn add_note(client: &WsClient, id: &str, table: &str, body: Option<&str>) -> String {
    let mut args = json!({"table": table, "tenantId": "A"});
    if let Some(body) = body {
        args["body"] = json!(body);
    }
    let out = client.mutate(id, "addNote", args).await.unwrap();
    assert_eq!(out["type"], "mutation_ok", "{out}");
    out["result"].as_str().unwrap_or_default().to_string()
}

async fn search_notes(client: &WsClient, id: &str, table: &str, text: &str) -> Vec<String> {
    let found = client
        .subscribe(
            id,
            "searchNotes",
            json!({"table": table, "tenantId": "A", "text": text}),
        )
        .await
        .unwrap();
    assert_eq!(found["type"], "result", "{found}");
    bodies(&found["result"])
}

async fn rows(server: &TestServer, table: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM search_index WHERE table_name = $1")
        .bind(table)
        .fetch_one(server.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn stemming_in_spanish_english_and_portuguese() {
    let server = TestServer::start(&language_dir(), false).await.unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    add_note(&client, "m1", "notes_es", Some("Pagamos a los proveedores")).await;
    add_note(&client, "m2", "notes_en", Some("The runners are running")).await;
    add_note(&client, "m3", "notes_es", Some("The runners are running")).await;
    add_note(&client, "m4", "notes_en", Some("Pagamos a los proveedores")).await;
    add_note(&client, "m5", "notes_pt", Some("Os fornecedores pagaram")).await;

    // Spanish: «pagar» and «pagamos» share a stem.
    assert_eq!(
        search_notes(&client, "c1", "notes_es", "pagar").await,
        vec!["Pagamos a los proveedores".to_string()]
    );
    // English: «run» and «runs» find «running», and the query is analyzed in English too.
    assert_eq!(
        search_notes(&client, "c2", "notes_en", "run").await,
        vec!["The runners are running".to_string()]
    );
    assert_eq!(
        search_notes(&client, "c3", "notes_en", "runs").await,
        vec!["The runners are running".to_string()]
    );
    // The same text in another language does not share a stem.
    assert!(search_notes(&client, "c4", "notes_es", "run").await.is_empty());
    assert!(search_notes(&client, "c5", "notes_en", "pagar").await.is_empty());
    // Portuguese.
    assert_eq!(
        search_notes(&client, "c6", "notes_pt", "fornecedor").await,
        vec!["Os fornecedores pagaram".to_string()]
    );
    server.shutdown().await;
}

#[tokio::test]
async fn simple_does_not_apply_stemming() {
    let server = TestServer::start(&language_dir(), false).await.unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    add_note(&client, "m1", "notes_simple", Some("The runners are running")).await;
    assert!(search_notes(&client, "c1", "notes_simple", "run").await.is_empty());
    assert!(search_notes(&client, "c2", "notes_simple", "runner").await.is_empty());
    assert_eq!(
        search_notes(&client, "c3", "notes_simple", "running").await,
        vec!["The runners are running".to_string()]
    );
    // `simple` does not remove stop words either.
    assert_eq!(
        search_notes(&client, "c4", "notes_simple", "the").await,
        vec!["The runners are running".to_string()]
    );
    server.shutdown().await;
}

#[tokio::test]
async fn missing_or_empty_field_leaves_no_row() {
    let server = TestServer::start(&language_dir(), false).await.unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    add_note(&client, "m1", "notes_en", None).await;
    add_note(&client, "m2", "notes_en", Some("")).await;
    add_note(&client, "m3", "notes_en", Some("   ")).await;
    assert_eq!(rows(&server, "notes_en").await, 0);

    // A patch that gives it text leaves a row; one that empties it deletes the row.
    let id = add_note(&client, "m4", "notes_en", None).await;
    assert_eq!(rows(&server, "notes_en").await, 0);
    let out = client
        .mutate("m5", "setBody", json!({"table": "notes_en", "id": id, "body": "hello world"}))
        .await
        .unwrap();
    assert_eq!(out["type"], "mutation_ok", "{out}");
    assert_eq!(rows(&server, "notes_en").await, 1);
    let out = client
        .mutate("m6", "setBody", json!({"table": "notes_en", "id": id, "body": ""}))
        .await
        .unwrap();
    assert_eq!(out["type"], "mutation_ok", "{out}");
    assert_eq!(rows(&server, "notes_en").await, 0);

    // The backfill does not leave a row either, and it deletes the empty row an older engine left behind.
    sqlx::query(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) VALUES \
         ('articles', 'a1', 'A', '{\"id\":\"a1\",\"tenantId\":\"A\"}', 1), \
         ('articles', 'a2', 'A', '{\"id\":\"a2\",\"tenantId\":\"A\",\"body\":\"\"}', 1), \
         ('articles', 'a3', 'A', '{\"id\":\"a3\",\"tenantId\":\"A\",\"body\":\"text\"}', 1)",
    )
    .execute(server.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO search_index (table_name, id, tenant_id, field, tsv) \
         VALUES ('articles', 'a2', 'A', 'body', to_tsvector('spanish', ''))",
    )
    .execute(server.pool())
    .await
    .unwrap();
    search::prepare(server.pool(), &articles_plan(None)).await.unwrap();
    let ids: Vec<String> =
        sqlx::query_scalar("SELECT id FROM search_index WHERE table_name = 'articles' ORDER BY id")
            .fetch_all(server.pool())
            .await
            .unwrap();
    assert_eq!(ids, vec!["a3".to_string()]);
    server.shutdown().await;
}

/// A plan with only `articles.body` (a table the scene does not declare) in the given language.
fn articles_plan(language: Option<SearchLanguage>) -> IndexPlan {
    IndexPlan {
        searches: vec![("articles".to_string(), "body".to_string(), language.unwrap_or_default())],
        ..Default::default()
    }
}

async fn seed_articles(server: &TestServer, n: i64) {
    sqlx::query(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) \
         SELECT 'articles', id, 'A', jsonb_build_object('id', id, 'tenantId', 'A', \
                'body', 'the runners were running ' || g), 1 \
         FROM (SELECT g, 'd' || lpad(g::text, 8, '0') AS id FROM generate_series(1, $1) g) s",
    )
    .bind(n)
    .execute(server.pool())
    .await
    .unwrap();
}

/// Rows of `articles` whose `tsv` was built in English (`running` → `run`).
async fn english_rows(server: &TestServer) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM search_index WHERE table_name = 'articles' \
         AND tsv @@ to_tsquery('simple', 'run')",
    )
    .fetch_one(server.pool())
    .await
    .unwrap()
}

async fn marker(server: &TestServer) -> (Option<String>, bool, Option<String>) {
    sqlx::query_as(
        "SELECT cursor, done, language FROM search_backfills \
         WHERE kind = 'search' AND table_name = 'articles' AND field = 'body'",
    )
    .fetch_one(server.pool())
    .await
    .unwrap()
}

#[tokio::test]
async fn changing_language_rebuilds_in_batches_and_interruption_resumes_from_cursor() {
    let server = TestServer::start(&language_dir(), false).await.unwrap();
    let n = BACKFILL_BATCH * 2 + 7;
    seed_articles(&server, n).await;
    let spanish = articles_plan(Some(SearchLanguage::Spanish));
    let english = articles_plan(Some(SearchLanguage::English));

    search::prepare(server.pool(), &spanish).await.unwrap();
    assert_eq!(rows(&server, "articles").await, n);
    assert_eq!(english_rows(&server).await, 0);
    assert_eq!(marker(&server).await.2.as_deref(), Some("spanish"));

    // Switch to English interrupted after the first batch: the marker already says `english` with its cursor.
    let cursor = format!("d{:08}", BACKFILL_BATCH);
    sqlx::query(
        "UPDATE search_backfills SET language = 'english', cursor = $1, done = false \
         WHERE table_name = 'articles'",
    )
    .bind(&cursor)
    .execute(server.pool())
    .await
    .unwrap();
    search::prepare(server.pool(), &english).await.unwrap();
    assert_eq!(
        english_rows(&server).await,
        n - BACKFILL_BATCH,
        "resumes from the cursor: what came before the interruption is not scanned again"
    );
    let (_, done, language) = marker(&server).await;
    assert!(done);
    assert_eq!(language.as_deref(), Some("english"));

    // A different language in the scene: starts from the beginning and rebuilds every row.
    search::prepare(server.pool(), &spanish).await.unwrap();
    assert_eq!(english_rows(&server).await, 0);
    search::prepare(server.pool(), &english).await.unwrap();
    assert_eq!(english_rows(&server).await, n);
    assert_eq!(rows(&server, "articles").await, n);

    // Same language and the marker set: a startup does not scan the table.
    sqlx::query("DELETE FROM search_index WHERE table_name = 'articles' AND id = 'd00000001'")
        .execute(server.pool())
        .await
        .unwrap();
    search::prepare(server.pool(), &english).await.unwrap();
    assert_eq!(rows(&server, "articles").await, n - 1);
    server.shutdown().await;
}

#[tokio::test]
async fn without_language_stays_spanish_on_an_older_deployment() {
    let server = TestServer::start(&language_dir(), false).await.unwrap();
    // The scene declares `notes_es` without `language`: its marker says `spanish`.
    let es: Option<String> = sqlx::query_scalar(
        "SELECT language FROM search_backfills WHERE table_name = 'notes_es' AND field = 'body'",
    )
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert_eq!(es.as_deref(), Some("spanish"));

    seed_articles(&server, 3).await;
    search::prepare(server.pool(), &articles_plan(None)).await.unwrap();
    // As an engine from before `language` left it: marker done and no language.
    sqlx::query("UPDATE search_backfills SET language = NULL WHERE table_name = 'articles'")
        .execute(server.pool())
        .await
        .unwrap();
    sqlx::query("DELETE FROM search_index WHERE table_name = 'articles' AND id = 'd00000001'")
        .execute(server.pool())
        .await
        .unwrap();
    // Without `language` (or with an explicit `spanish`): NULL is `spanish` and nothing is scanned.
    search::prepare(server.pool(), &articles_plan(None)).await.unwrap();
    search::prepare(server.pool(), &articles_plan(Some(SearchLanguage::Spanish)))
        .await
        .unwrap();
    assert_eq!(rows(&server, "articles").await, 2);
    assert_eq!(marker(&server).await.2, None);
    assert_eq!(english_rows(&server).await, 0);
    let spanish: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM search_index WHERE table_name = 'articles' \
         AND tsv @@ websearch_to_tsquery('spanish', 'runners')",
    )
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert_eq!(spanish, 2);
    // Switching to English does rebuild.
    search::prepare(server.pool(), &articles_plan(Some(SearchLanguage::English)))
        .await
        .unwrap();
    assert_eq!(english_rows(&server).await, 3);
    server.shutdown().await;
}

async fn load_error(scene: &str) -> String {
    let dir = std::env::temp_dir().join(format!("vitral-language-{}", ulid::Ulid::new()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("app.ts"), scene).unwrap();
    let out = TestServer::start(&dir, false).await;
    let _ = std::fs::remove_dir_all(&dir);
    match out {
        Ok(server) => {
            server.shutdown().await;
            panic!("the scene loaded: {scene}");
        }
        Err(err) => err,
    }
}

#[tokio::test]
async fn language_outside_list_or_unknown_option_does_not_load() {
    let err = load_error("searchIndex(\"t\", \"f\", { language: \"french\" });\n").await;
    assert!(err.contains("language unknown"), "{err}");
    let err = load_error("searchIndex(\"t\", \"f\", { lenguage: \"english\" });\n").await;
    assert!(err.contains("unknown option"), "{err}");
    let err = load_error(
        "searchIndex(\"t\", \"f\", { language: \"english\" });\nsearchIndex(\"t\", \"f\");\n",
    )
    .await;
    assert!(err.contains("different language"), "{err}");
}

/// `(tsv, filter, xmin)` of the document's `search_index` row.
async fn search_row(server: &TestServer, id: &str) -> (String, Value, String) {
    sqlx::query_as(
        "SELECT tsv::text, filter, xmin::text FROM search_index \
         WHERE table_name = 'pages' AND id = $1 AND field = 'title'",
    )
    .bind(id)
    .fetch_one(server.pool())
    .await
    .unwrap()
}

#[tokio::test]
async fn patch_of_filterFields_changes_filter_and_leaves_tsv_unchanged() {
    let dir = std::env::temp_dir().join(format!("vitral-search-write-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("app.ts"),
        r#"searchIndex("pages", "title", { filterFields: ["current"] });

mutation("pagesAdd", {
  args: { id: v.string(), title: v.string(), current: v.boolean() },
  access: "project",
  handler: async (ctx, args) => {
    await ctx.db.insert("pages", { id: args.id, tenantId: "tA", title: args.title, current: args.current, note: "x" });
    return null;
  },
});

mutation("pagesPatch", {
  args: {
    id: v.string(),
    title: v.optional(v.string()),
    current: v.optional(v.boolean()),
    note: v.optional(v.string()),
  },
  access: "project",
  handler: async (ctx, args) => {
    const fields = {};
    for (const name of ["title", "current", "note"]) {
      if (args[name] !== undefined) fields[name] = args[name];
    }
    await ctx.db.patch("pages", args.id, fields);
    return null;
  },
});
"#,
    )
    .unwrap();
    let server = TestServer::start(&dir, false).await;
    let _ = std::fs::remove_dir_all(&dir);
    let server = server.unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let mutate = |id: &'static str, func: &'static str, args: Value| {
        let client = &client;
        async move {
            let reply = client.mutate(id, func, args).await.unwrap();
            assert_eq!(reply["type"], "mutation_ok", "{reply}");
        }
    };
    mutate(
        "m1",
        "pagesAdd",
        json!({"id": "p1", "title": "Pagar al proveedor", "current": true}),
    )
    .await;
    let (tsv, filter, xmin) = search_row(&server, "p1").await;
    assert_eq!(filter, json!({"current": true}));

    mutate("m2", "pagesPatch", json!({"id": "p1", "current": false})).await;
    let (tsv2, filter2, xmin2) = search_row(&server, "p1").await;
    assert_eq!(tsv2, tsv, "tsv should not change");
    assert_eq!(filter2, json!({"current": false}));
    assert_ne!(xmin2, xmin, "the row should have been updated");

    // A field that is neither a filter nor the text: the row is not touched.
    mutate("m3", "pagesPatch", json!({"id": "p1", "note": "y"})).await;
    assert_eq!(
        search_row(&server, "p1").await,
        (tsv2.clone(), filter2.clone(), xmin2.clone())
    );

    // Changing the text rewrites `tsv` and keeps the projection.
    mutate(
        "m4",
        "pagesPatch",
        json!({"id": "p1", "title": "Cobrar al cliente"}),
    )
    .await;
    let (tsv3, filter3, _) = search_row(&server, "p1").await;
    assert_ne!(tsv3, tsv2);
    assert_eq!(filter3, filter2);
    server.shutdown().await;
}

// --- `filter` in `ctx.db.search` ---

async fn start_filter_scene(tag: &str) -> TestServer {
    let dir = std::env::temp_dir().join(format!("vitral-search-q-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("app.ts"),
        r#"searchIndex("pages", "title", { filterFields: ["current", "kind", "meta", "n"] });

mutation("pagesAddMany", {
  args: { tenantId: v.string(), docs: v.array(v.any()) },
  access: "project",
  handler: async (ctx, args) => {
    for (const doc of args.docs) await ctx.db.insert("pages", { ...doc, tenantId: args.tenantId });
    return null;
  },
});

query("pagesFind", {
  args: { tenantId: v.string(), text: v.string(), limit: v.optional(v.number()), filter: v.optional(v.any()) },
  access: "project",
  // Only ids: a document holding an integer ≥ 2^53 does not come back from V8 as a result (serde_v8).
  handler: async (ctx, args) =>
    (await ctx.db.search("pages", {
      tenantId: args.tenantId,
      field: "title",
      text: args.text,
      limit: args.limit,
      filter: args.filter,
    })).map((doc) => ({ id: doc.id })),
});

query("pagesWhereN", {
  args: { tenantId: v.string(), n: v.number() },
  access: "project",
  handler: async (ctx, args) =>
    (await ctx.db.query("pages").where({ tenantId: args.tenantId, n: args.n }).collect())
      .map((doc) => ({ id: doc.id })),
});
"#,
    )
    .unwrap();
    let server = TestServer::start(&dir, false).await;
    let _ = std::fs::remove_dir_all(&dir);
    server.unwrap()
}

async fn add_pages(client: &WsClient, tag: &str, tenant: &str, docs: Vec<Value>) {
    let reply = client
        .mutate(tag, "pagesAddMany", json!({"tenantId": tenant, "docs": docs}))
        .await
        .unwrap();
    assert_eq!(reply["type"], "mutation_ok", "{reply}");
}

fn page_ids(result: &Value) -> Vec<String> {
    let mut ids: Vec<String> = result
        .as_array()
        .unwrap_or_else(|| panic!("not an array: {result}"))
        .iter()
        .map(|doc| doc["id"].as_str().unwrap().to_string())
        .collect();
    ids.sort();
    ids
}

async fn find(client: &WsClient, sub: &str, args: Value) -> Value {
    let reply = client.subscribe(sub, "pagesFind", args).await.unwrap();
    assert_eq!(reply["type"], "result", "{reply}");
    reply["result"].clone()
}

/// 90 higher-ranked ones that fail on `kind`, 90 with `current: false`, and 10 that pass; the same 10
/// also in tenant B.
async fn seed_pages(client: &WsClient) -> Vec<String> {
    let mut docs = Vec::new();
    for i in 0..90 {
        docs.push(json!({"id": format!("other{i:02}"), "current": true, "kind": "other",
                         "title": "proveedor proveedor proveedor del mes"}));
        docs.push(json!({"id": format!("old{i:02}"), "current": false, "kind": "faq",
                         "title": "proveedor proveedor proveedor anterior"}));
    }
    let mut matching = Vec::new();
    for i in 0..10 {
        let id = format!("match{i:02}");
        docs.push(json!({"id": id, "current": true, "kind": "faq",
                         "meta": {"lang": if i % 2 == 0 { "es" } else { "en" }},
                         "title": format!("Pagar al proveedor número {i} con una nota larga")}));
        matching.push(id);
    }
    add_pages(client, "seed-a", "A", docs).await;
    let intruders: Vec<Value> = (0..10)
        .map(|i| json!({"id": format!("b{i:02}"), "current": true, "kind": "faq",
                        "meta": {"lang": "es"}, "title": "proveedor proveedor proveedor"}))
        .collect();
    add_pages(client, "seed-b", "B", intruders).await;
    matching
}

#[tokio::test]
async fn with_90_higher_ranked_failing_filter_limit_10_returns_the_10_that_pass() {
    let server = start_filter_scene("ninety").await;
    let client = WsClient::connect(&server.url).await.unwrap();
    let matching = seed_pages(&client).await;
    let found = find(
        &client,
        "c1",
        json!({"tenantId": "A", "text": "proveedor", "limit": 10,
               "filter": {"current": true, "kind": "faq"}}),
    )
    .await;
    assert_eq!(page_ids(&found), matching, "{found}");
    let unfiltered = find(
        &client,
        "c2",
        json!({"tenantId": "A", "text": "proveedor", "limit": 10}),
    )
    .await;
    assert!(page_ids(&unfiltered).iter().all(|id| !id.starts_with("match")), "{unfiltered}");
    server.shutdown().await;
}

#[tokio::test]
async fn search_list_OR_dotted_path_and_nothing_from_other_tenant() {
    let server = start_filter_scene("or").await;
    let client = WsClient::connect(&server.url).await.unwrap();
    let matching = seed_pages(&client).await;
    add_pages(
        &client,
        "doc",
        "A",
        vec![json!({"id": "doc0", "current": true, "kind": "doc", "title": "proveedor"})],
    )
    .await;
    let either = find(
        &client,
        "c1",
        json!({"tenantId": "A", "text": "proveedor", "limit": 100,
               "filter": {"current": true, "kind": ["faq", "doc"]}}),
    )
    .await;
    let mut expected = matching.clone();
    expected.insert(0, "doc0".into());
    assert_eq!(page_ids(&either), expected);
    let spanish = find(
        &client,
        "c2",
        json!({"tenantId": "A", "text": "proveedor", "limit": 100,
               "filter": {"meta.lang": "es"}}),
    )
    .await;
    assert_eq!(
        page_ids(&spanish),
        vec!["match00", "match02", "match04", "match06", "match08"]
    );
    for result in [&either, &spanish] {
        assert!(page_ids(result).iter().all(|id| !id.starts_with('b')), "{result}");
    }
    let wrong = client
        .subscribe(
            "c3",
            "pagesFind",
            json!({"tenantId": "A", "text": "proveedor", "filter": {"title": "x"}}),
        )
        .await
        .unwrap();
    assert_eq!(wrong["type"], "error", "{wrong}");
    assert!(
        wrong["message"].as_str().unwrap().contains("title is not in the index's filterFields"),
        "{wrong}"
    );
    server.shutdown().await;
}

/// Large integers a scene can store (V8 sends them as f64): 2^53, 2^53 + 2, 2^60,
/// 2^70 (outside i64: stays a float), and -2^63.
fn big_numbers() -> Vec<(&'static str, Value)> {
    vec![
        ("p53", json!(9007199254740992_i64)),
        ("p53b", json!(9007199254740994_i64)),
        ("p60", json!(1152921504606846976_i64)),
        ("p70", json!(2f64.powi(70))),
        ("neg63", json!(i64::MIN)),
        ("small", json!(2)),
    ]
}

/// Each value searched for and what must come back, the same by `where` and by `filter`. 2^53 + 1
/// reaches V8 as 2^53: both compare it as f64.
fn big_number_probes() -> Vec<(Value, Vec<String>)> {
    let one = |id: &str| vec![id.to_string()];
    vec![
        (json!(9007199254740992_i64), one("p53")),
        (json!(9007199254740993_i64), one("p53")),
        (json!(9007199254740994_i64), one("p53b")),
        (json!(1152921504606846976_i64), one("p60")),
        (json!(2f64.powi(70)), one("p70")),
        (json!(i64::MIN), one("neg63")),
        (json!(2.0), one("small")),
        (json!(1152921504606846977_i64 + 1000), vec![]),
    ]
}

#[tokio::test]
async fn search_large_integers_match_by_where_and_by_filter() {
    let server = start_filter_scene("bigint").await;
    let client = WsClient::connect(&server.url).await.unwrap();
    let docs: Vec<Value> = big_numbers()
        .into_iter()
        .map(|(id, n)| json!({"id": id, "n": n, "title": "proveedor"}))
        .collect();
    add_pages(&client, "m1", "A", docs).await;
    for (sub, (n, want)) in big_number_probes().into_iter().enumerate() {
        let by_where = client
            .subscribe(&format!("w{sub}"), "pagesWhereN", json!({"tenantId": "A", "n": n}))
            .await
            .unwrap();
        assert_eq!(by_where["type"], "result", "{by_where}");
        let by_filter = find(
            &client,
            &format!("f{sub}"),
            json!({"tenantId": "A", "text": "proveedor", "filter": {"n": n}}),
        )
        .await;
        assert_eq!(page_ids(&by_where["result"]), want, "where {n}");
        assert_eq!(page_ids(&by_filter), want, "filter {n}");
    }
    server.shutdown().await;
}

#[tokio::test]
async fn filtered_search_wakes_on_A_but_not_on_B() {
    let server = start_filter_scene("wake").await;
    let client = WsClient::connect(&server.url).await.unwrap();
    let photo = client
        .subscribe(
            "c1",
            "pagesFind",
            json!({"tenantId": "A", "text": "proveedor", "filter": {"current": true}}),
        )
        .await
        .unwrap();
    assert_eq!(photo["type"], "result", "{photo}");
    assert!(page_ids(&photo["result"]).is_empty(), "{photo}");
    let before = harness::as_i64(&photo["commit"]);
    add_pages(
        &client,
        "mb",
        "B",
        vec![json!({"id": "b1", "current": true, "title": "proveedor"})],
    )
    .await;
    harness::settle_fanout(&server.engine, &client).await;
    assert_eq!(client.results("c1").len(), 1, "B should not wake A's search");
    add_pages(
        &client,
        "ma",
        "A",
        vec![json!({"id": "a1", "current": true, "title": "proveedor"})],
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
    assert_eq!(page_ids(&woken["result"]), vec!["a1"]);
    server.shutdown().await;
}
