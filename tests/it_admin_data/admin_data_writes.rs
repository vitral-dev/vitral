//! `POST /admin/data/tables/{table}/writes` and `GET /admin/data/audit`.
//!
//! Runs in CI (Postgres 17). This binary shares the token, the semaphore and the env vars, so
//! the tests run serially.

use std::time::Duration;

use serde_json::{Value, json};
use vitral::harness::{TestServer, WsClient};
use crate::support::{ADMIN, init, lock};

const SECRET: &str = "VALOR-SECRETO-991";

fn dir() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/data_writes")
}

struct EnvSet {
    key: &'static str,
    prev: Option<String>,
}

impl EnvSet {
    fn set(key: &'static str, value: &str) -> Self {
        let prev = std::env::var(key).ok();
        unsafe { std::env::set_var(key, value) };
        Self { key, prev }
    }
}

impl Drop for EnvSet {
    fn drop(&mut self) {
        unsafe {
            match &self.prev {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }
}

fn http_base(server: &TestServer) -> String {
    server.url.replacen("ws://", "http://", 1).trim_end_matches('/').to_string()
}

fn client() -> reqwest::Client {
    reqwest::Client::builder().timeout(Duration::from_secs(60)).build().unwrap()
}

async fn body_of(res: reqwest::Response) -> (u16, Value) {
    let status = res.status().as_u16();
    let text = res.text().await.unwrap();
    let value = serde_json::from_str(&text).unwrap_or(Value::String(text));
    (status, value)
}

async fn post_auth(http: &reqwest::Client, url: &str, token: &str, body: &Value) -> (u16, Value) {
    body_of(
        http.post(url)
            .bearer_auth(token)
            .body(body.to_string())
            .send()
            .await
            .unwrap(),
    )
    .await
}

async fn post(http: &reqwest::Client, url: &str, body: &Value) -> (u16, Value) {
    post_auth(http, url, ADMIN, body).await
}

fn code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or("")
}

fn insert_body(title: &str, note: Option<&str>, status: &str) -> Value {
    let mut document = json!({ "tenantId": "acme", "title": title, "status": status });
    if let Some(note) = note {
        document["note"] = json!(note);
    }
    json!({ "ops": [{ "op": "insert", "document": document }] })
}

async fn start() -> TestServer {
    TestServer::start(&dir(), false).await.unwrap()
}

#[tokio::test]
async fn off_denies_and_catalog_does_not_advertise_writes() {
    let _guard = lock().lock().await;
    init();
    unsafe { std::env::remove_var("VITRAL_DATA_BROWSER_WRITES") };
    let server = start().await;
    let base = http_base(&server);
    let http = client();
    let (status, body) = post(&http, &format!("{base}/admin/data/tables/deals/writes"), &insert_body("a", None, "open")).await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(code(&body), "writes_disabled");
    let (status, catalog) = body_of(http.get(format!("{base}/admin/data/tables")).bearer_auth(ADMIN).send().await.unwrap()).await;
    assert_eq!(status, 200, "{catalog}");
    assert_eq!(catalog["capabilities"]["writes"], json!(false));
    assert_eq!(catalog["capabilities"]["writeOps"], json!([]));
    server.shutdown().await;
}

#[tokio::test]
async fn read_key_cannot_write_and_revoked_key_is_401() {
    let _guard = lock().lock().await;
    init();
    let _writes = EnvSet::set("VITRAL_DATA_BROWSER_WRITES", "1");
    let server = start().await;
    let base = http_base(&server);
    let http = client();
    let read = vitral::adminkeys::create(server.pool(), "reader", "data:read").await.unwrap();
    let url = format!("{base}/admin/data/tables/deals/writes");
    let (status, body) = post_auth(&http, &url, &read.plaintext, &insert_body("a", None, "open")).await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(code(&body), "read_only_key");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM documents WHERE table_name = 'deals'")
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(rows, 0);

    let write = vitral::adminkeys::create(server.pool(), "editor", "data:write").await.unwrap();
    vitral::adminkeys::revoke(server.pool(), &write.id).await.unwrap();
    let (status, body) = post_auth(&http, &url, &write.plaintext, &insert_body("a", None, "open")).await;
    assert_eq!(status, 401, "{body}");
    assert_eq!(code(&body), "unauthorized");
    server.shutdown().await;
}

#[tokio::test]
async fn insert_patch_replace_delete_leave_audit_without_values() {
    let _guard = lock().lock().await;
    init();
    let _writes = EnvSet::set("VITRAL_DATA_BROWSER_WRITES", "1");
    let server = start().await;
    let base = http_base(&server);
    let http = client();
    let url = format!("{base}/admin/data/tables/deals/writes");

    let (status, inserted) = post(&http, &url, &insert_body(SECRET, Some("secret-note"), "open")).await;
    assert_eq!(status, 200, "{inserted}");
    let id = inserted["results"][0]["id"].as_str().unwrap().to_string();
    assert_eq!(inserted["results"][0]["version"], json!(1));
    let audit_id = inserted["auditId"].as_str().unwrap().to_string();
    let commit = inserted["commit"].as_i64().unwrap();
    assert_audit(&server, &audit_id, "insert", &id, None, Some(1), &["tenantId", "title", "status", "note"], commit).await;
    assert_no_secret(&server, &audit_id).await;

    let patch = json!({
        "ops": [{
            "op": "patch",
            "id": id,
            "expectedVersion": 1,
            "set": { "status": "lost" },
            "unset": ["note"]
        }]
    });
    let (status, patched) = post(&http, &url, &patch).await;
    assert_eq!(status, 200, "{patched}");
    assert_eq!(patched["results"][0]["version"], json!(2));
    assert_audit(
        &server,
        patched["auditId"].as_str().unwrap(),
        "patch",
        &id,
        Some(1),
        Some(2),
        &["status", "note"],
        patched["commit"].as_i64().unwrap(),
    )
    .await;
    assert_no_secret(&server, patched["auditId"].as_str().unwrap()).await;

    let replace = json!({
        "ops": [{
            "op": "replace",
            "id": id,
            "expectedVersion": 2,
            "document": { "title": "limon", "status": "open" }
        }]
    });
    let (status, replaced) = post(&http, &url, &replace).await;
    assert_eq!(status, 200, "{replaced}");
    assert_eq!(replaced["results"][0]["version"], json!(3));
    assert_audit(
        &server,
        replaced["auditId"].as_str().unwrap(),
        "replace",
        &id,
        Some(2),
        Some(3),
        &["title", "status"],
        replaced["commit"].as_i64().unwrap(),
    )
    .await;

    let delete = json!({ "ops": [{ "op": "delete", "id": id, "expectedVersion": 3 }] });
    let (status, deleted) = post(&http, &url, &delete).await;
    assert_eq!(status, 200, "{deleted}");
    assert_eq!(deleted["results"][0]["version"], json!(3));
    assert_audit(
        &server,
        deleted["auditId"].as_str().unwrap(),
        "delete",
        &id,
        Some(3),
        None,
        &[],
        deleted["commit"].as_i64().unwrap(),
    )
    .await;
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM documents WHERE table_name = 'deals' AND id = $1")
        .bind(&id)
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(left, 0);
    server.shutdown().await;
}

async fn assert_audit(
    server: &TestServer,
    audit_id: &str,
    action: &str,
    doc_id: &str,
    before: Option<i64>,
    after: Option<i64>,
    fields: &[&str],
    public_commit: i64,
) {
    let row: (String, String, Option<i64>, Option<i64>, Vec<String>, i64, i64) = sqlx::query_as(
        "SELECT a.action, a.doc_id, a.version_before, a.version_after, a.fields, a.commit, c.num \
         FROM admin_audit a JOIN commits c ON c.id = a.commit WHERE a.id = $1",
    )
    .bind(audit_id)
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert_eq!(row.0, action);
    assert_eq!(row.1, doc_id);
    assert_eq!(row.2, before);
    assert_eq!(row.3, after);
    assert_eq!(row.4.len(), fields.len(), "{:?}", row.4);
    for name in fields {
        assert!(row.4.iter().any(|field| field == name), "missing {name} in {:?}", row.4);
    }
    assert_eq!(row.6, public_commit, "commits.num");
    let api = audit_commit(server, audit_id).await;
    assert_eq!(api, public_commit);
}

async fn audit_commit(server: &TestServer, audit_id: &str) -> i64 {
    let base = http_base(server);
    let http = client();
    let (status, page) = body_of(
        http.get(format!("{base}/admin/data/audit?table=deals"))
            .bearer_auth(ADMIN)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200, "{page}");
    page["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == audit_id)
        .unwrap_or_else(|| panic!("{audit_id} is missing from {page}"))["commit"]
        .as_i64()
        .unwrap()
}

async fn assert_no_secret(server: &TestServer, audit_id: &str) {
    let blob: String = sqlx::query_scalar("SELECT row_to_json(a)::text FROM admin_audit a WHERE id = $1")
        .bind(audit_id)
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert!(!blob.contains(SECRET), "{blob}");
    assert!(!blob.contains("secret-note"), "{blob}");
    assert!(!blob.contains("lost"), "{blob}");
}

#[tokio::test]
async fn second_version_conflicts_and_bad_batch_writes_nothing() {
    let _guard = lock().lock().await;
    init();
    let _writes = EnvSet::set("VITRAL_DATA_BROWSER_WRITES", "1");
    let server = start().await;
    let base = http_base(&server);
    let http = client();
    let url = format!("{base}/admin/data/tables/deals/writes");
    let (status, inserted) = post(&http, &url, &insert_body("one", None, "open")).await;
    assert_eq!(status, 200, "{inserted}");
    let id = inserted["results"][0]["id"].as_str().unwrap().to_string();
    let patch = json!({
        "ops": [{ "op": "patch", "id": id, "expectedVersion": 1, "set": { "status": "lost" } }]
    });
    let first = post(&http, &url, &patch);
    let second = post(&http, &url, &patch);
    let ((s1, b1), (s2, b2)) = tokio::join!(first, second);
    let wins = [(s1, &b1), (s2, &b2)].iter().filter(|(status, _)| *status == 200).count();
    let losses = [(s1, &b1), (s2, &b2)]
        .iter()
        .filter(|(status, body)| *status == 409 && code(body) == "version_conflict")
        .count();
    assert_eq!(wins, 1, "{b1} {b2}");
    assert_eq!(losses, 1, "{b1} {b2}");
    let loser = if s1 == 409 { &b1 } else { &b2 };
    assert_eq!(loser["error"]["opIndex"], json!(0));
    assert_eq!(loser["error"]["currentVersion"], json!(2));

    let (status, other) = post(&http, &url, &insert_body("two", None, "open")).await;
    assert_eq!(status, 200, "{other}");
    let other_id = other["results"][0]["id"].as_str().unwrap();
    let audits: i64 = sqlx::query_scalar("SELECT count(*) FROM admin_audit").fetch_one(server.pool()).await.unwrap();
    let commits: i64 = sqlx::query_scalar("SELECT count(*) FROM commits").fetch_one(server.pool()).await.unwrap();
    let bad = json!({
        "ops": [
            { "op": "patch", "id": id, "expectedVersion": 2, "set": { "title": "not-kept" } },
            { "op": "patch", "id": other_id, "expectedVersion": 99, "set": { "title": "also-not-kept" } }
        ]
    });
    let (status, body) = post(&http, &url, &bad).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(code(&body), "version_conflict");
    let title: String = sqlx::query_scalar("SELECT data->>'title' FROM documents WHERE id = $1")
        .bind(&id)
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_ne!(title, "not-kept");
    let audits_after: i64 = sqlx::query_scalar("SELECT count(*) FROM admin_audit").fetch_one(server.pool()).await.unwrap();
    let commits_after: i64 = sqlx::query_scalar("SELECT count(*) FROM commits").fetch_one(server.pool()).await.unwrap();
    assert_eq!(audits_after, audits);
    assert_eq!(commits_after, commits);
    server.shutdown().await;
}

#[tokio::test]
async fn indexes_search_and_subscriptions_follow_the_write() {
    let _guard = lock().lock().await;
    init();
    let _writes = EnvSet::set("VITRAL_DATA_BROWSER_WRITES", "1");
    let server = start().await;
    let base = http_base(&server);
    let http = client();
    let client_ws = WsClient::connect(&server.url).await.unwrap();
    let first = client_ws.subscribe("s", "listDeals", json!({ "status": "open" })).await.unwrap();
    assert_eq!(first["result"], json!([]), "{first}");
    let url = format!("{base}/admin/data/tables/deals/writes");
    let (status, inserted) = post(&http, &url, &insert_body("manzana", None, "open")).await;
    assert_eq!(status, 200, "{inserted}");
    let id = inserted["results"][0]["id"].as_str().unwrap().to_string();
    let commit = inserted["commit"].as_i64().unwrap();
    let seen = client_ws
        .wait_result(
            "s",
            |msg| msg["commit"].as_i64() == Some(commit) && msg["result"].as_array().is_some_and(|rows| !rows.is_empty()),
            Duration::from_secs(10),
        )
        .await
        .unwrap();
    assert_eq!(seen["result"][0]["title"], "manzana");
    assert!(search_hit(&server, &id, "manzana").await);
    let indexed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM index_entries WHERE table_name = 'deals' AND index_name = 'by_status' AND doc_id = $1",
    )
    .bind(&id)
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert_eq!(indexed, 1);

    let patch = json!({
        "ops": [{ "op": "patch", "id": id, "expectedVersion": 1, "set": { "title": "limon" } }]
    });
    let (status, patched) = post(&http, &url, &patch).await;
    assert_eq!(status, 200, "{patched}");
    assert!(search_hit(&server, &id, "limon").await);
    assert!(!search_hit(&server, &id, "manzana").await);

    let delete = json!({ "ops": [{ "op": "delete", "id": id, "expectedVersion": 2 }] });
    let (status, deleted) = post(&http, &url, &delete).await;
    assert_eq!(status, 200, "{deleted}");
    assert!(!search_hit(&server, &id, "limon").await);
    let indexed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM index_entries WHERE table_name = 'deals' AND doc_id = $1",
    )
    .bind(&id)
    .fetch_one(server.pool())
    .await
    .unwrap();
    let words: i64 = sqlx::query_scalar("SELECT count(*) FROM search_index WHERE table_name = 'deals' AND id = $1")
        .bind(&id)
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(indexed, 0);
    assert_eq!(words, 0);
    server.shutdown().await;
}

async fn search_hit(server: &TestServer, id: &str, word: &str) -> bool {
    sqlx::query_scalar(
        "SELECT coalesce(bool_or(tsv @@ plainto_tsquery('spanish', $2)), false) \
         FROM search_index WHERE table_name = 'deals' AND id = $1 AND field = 'title'",
    )
    .bind(id)
    .bind(word)
    .fetch_one(server.pool())
    .await
    .unwrap()
}

#[tokio::test]
async fn protected_tables_schemaless_vector_and_schema() {
    let _guard = lock().lock().await;
    init();
    let _writes = EnvSet::set("VITRAL_DATA_BROWSER_WRITES", "1");
    let server = start().await;
    let base = http_base(&server);
    let http = client();
    for table in ["members", "_authSessions", "_auth"] {
        let url = format!("{base}/admin/data/tables/{table}/writes");
        let (status, body) = post(&http, &url, &json!({ "ops": [{ "op": "delete", "id": "x" }] })).await;
        assert_eq!(status, 403, "{table} {body}");
        assert_eq!(code(&body), "protected_table");
    }
    let (status, body) = post(
        &http,
        &format!("{base}/admin/data/tables/_documents/writes"),
        &json!({ "ops": [{ "op": "delete", "id": "x" }] }),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(code(&body), "invalid_request");
    assert_eq!(body["error"]["message"], "cannot write to _documents");
    let (status, body) = post(
        &http,
        &format!("{base}/admin/data/tables/chunks/writes"),
        &json!({ "ops": [{ "op": "replace", "id": "c1", "expectedVersion": 1, "document": { "title": "a" } }] }),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(code(&body), "invalid_request");
    assert_eq!(
        body["error"]["message"],
        "replace is not available on a table with a vector index"
    );

    let (status, body) = post(
        &http,
        &format!("{base}/admin/data/tables/deals/writes"),
        &json!({ "ops": [{ "op": "insert", "document": { "tenantId": "acme", "status": "open" } }] }),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(code(&body), "schema_violation");
    assert_eq!(body["error"]["path"], json!("title"));

    sqlx::query(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) \
         VALUES ('legacy', 'old-1', 'acme', '{\"id\":\"old-1\",\"tenantId\":\"acme\"}'::jsonb, 1)",
    )
    .execute(server.pool())
    .await
    .unwrap();
    let legacy = format!("{base}/admin/data/tables/legacy/writes");
    let (status, body) = post(&http, &legacy, &json!({ "ops": [{ "op": "insert", "document": { "tenantId": "acme" } }] })).await;
    assert_eq!(status, 400, "{body}");
    let (status, body) = post(
        &http,
        &legacy,
        &json!({ "ops": [{ "op": "patch", "id": "old-1", "expectedVersion": 1, "set": { "title": "x" } }] }),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    let (status, body) = post(&http, &legacy, &json!({ "ops": [{ "op": "delete", "id": "old-1" }] })).await;
    assert_eq!(status, 200, "{body}");
    server.shutdown().await;
}

#[tokio::test]
async fn caps_id_race_audit_actor_and_injection() {
    let _guard = lock().lock().await;
    init();
    let _writes = EnvSet::set("VITRAL_DATA_BROWSER_WRITES", "1");
    let server = start().await;
    let base = http_base(&server);
    let http = client();
    let url = format!("{base}/admin/data/tables/deals/writes");

    let mut ops = Vec::new();
    for index in 0..501 {
        ops.push(json!({ "op": "delete", "id": format!("d{index}") }));
    }
    let (status, body) = post(&http, &url, &json!({ "ops": ops })).await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(code(&body), "too_many_ops");

    let big = "x".repeat(1024 * 1024 + 1);
    let (status, body) = body_of(http.post(&url).bearer_auth(ADMIN).body(big).send().await.unwrap()).await;
    assert_eq!(status, 400, "{body}");
    assert!(body["error"]["message"].as_str().unwrap_or("").contains("1 MiB"), "{body}");

    let (status, catalog) = body_of(http.get(format!("{base}/admin/data/tables")).bearer_auth(ADMIN).send().await.unwrap()).await;
    assert_eq!(status, 200, "{catalog}");
    assert_eq!(catalog["capabilities"]["writes"], json!(true));
    assert_eq!(catalog["capabilities"]["writeOps"].as_array().map(Vec::len), Some(4));

    {
        let _fixed = EnvSet::set("VITRAL_DATA_BROWSER_TEST_INSERT_ID", "race-id-1");
        let race = insert_body("race", None, "open");
        let one = post(&http, &url, &race);
        let two = post(&http, &url, &race);
        let ((s1, b1), (s2, b2)) = tokio::join!(one, two);
        let oks = [s1, s2].iter().filter(|status| **status == 200).count();
        let exists = [(s1, &b1), (s2, &b2)]
            .iter()
            .filter(|(status, body)| *status == 409 && code(body) == "already_exists")
            .count();
        assert_eq!(oks, 1, "{s1} {b1} {s2} {b2}");
        assert_eq!(exists, 1, "{s1} {b1} {s2} {b2}");
        assert_ne!(s1, 500);
        assert_ne!(s2, 500);
    }
    let raced: i64 = sqlx::query_scalar("SELECT count(*) FROM documents WHERE id = 'race-id-1'")
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(raced, 1);

    let actor = reqwest::header::HeaderValue::from_str("Ana\tLopez").unwrap();
    let (status, body) = body_of(
        http.post(&url)
            .bearer_auth(ADMIN)
            .header("x-vitral-actor", actor)
            .body(insert_body("actor", None, "open").to_string())
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let stored: Option<String> = sqlx::query_scalar("SELECT actor FROM admin_audit WHERE id = $1")
        .bind(body["auditId"].as_str().unwrap())
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(stored.as_deref(), Some("Ana_Lopez"));

    let long = "Z".repeat(90);
    let (status, body) = body_of(
        http.post(&url)
            .bearer_auth(ADMIN)
            .header("x-vitral-actor", &long)
            .body(insert_body("long", None, "open").to_string())
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let stored: String = sqlx::query_scalar("SELECT actor FROM admin_audit WHERE id = $1")
        .bind(body["auditId"].as_str().unwrap())
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(stored.chars().count(), 80);

    let (status, seeded) = post(&http, &url, &insert_body("sentinel", None, "open")).await;
    assert_eq!(status, 200, "{seeded}");
    let sentinel = seeded["results"][0]["id"].as_str().unwrap().to_string();
    injection(&http, &base, server.pool()).await;
    let still: i64 = sqlx::query_scalar("SELECT count(*) FROM documents WHERE id = $1")
        .bind(&sentinel)
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(still, 1);
    let alive: i64 = sqlx::query_scalar("SELECT count(*) FROM documents").fetch_one(server.pool()).await.unwrap();
    assert!(alive >= 1);

    page_audit(&http, &base).await;
    server.shutdown().await;
}

async fn injection(http: &reqwest::Client, base: &str, pool: &sqlx::PgPool) {
    let payloads = [
        "'",
        "';",
        "a'; DROP TABLE documents; --",
        "\0",
        "$$",
        "$1",
        "/*",
        "title",
        "--",
    ];
    for payload in payloads {
        let table_url = format!("{base}/admin/data/tables/{}/writes", path_seg(payload));
        let (status, body) = post(http, &table_url, &json!({ "ops": [{ "op": "delete", "id": "x" }] })).await;
        assert_4xx(status, &body);
        let mut document = serde_json::Map::new();
        document.insert("tenantId".into(), json!("acme"));
        document.insert("title".into(), json!("ok"));
        document.insert("status".into(), json!("open"));
        document.insert(payload.to_string(), json!("x"));
        let (status, body) = post(
            http,
            &format!("{base}/admin/data/tables/deals/writes"),
            &json!({ "ops": [{ "op": "insert", "document": document }] }),
        )
        .await;
        assert_4xx(status, &body);
        let (status, body) = post(
            http,
            &format!("{base}/admin/data/tables/deals/writes"),
            &json!({ "ops": [{ "op": "delete", "id": payload }] }),
        )
        .await;
        assert_4xx(status, &body);
        let (status, body) = post(
            http,
            &format!("{base}/admin/data/tables/deals/writes"),
            &json!({ "ops": [{ "op": "insert", "document": { "tenantId": payload, "title": "ok", "status": "open" } }] }),
        )
        .await;
        // `--` satisfies the tenant rule (1–64 of `[A-Za-z0-9_.-]`). It is stored as is.
        if vitral::databrowse_write::tenant_id_ok(payload) {
            assert_eq!(status, 200, "{payload:?} {body}");
            assert_no_engine_text(&body);
            let id = body["results"][0]["id"].as_str().unwrap();
            let row: (String, String, String, String) = sqlx::query_as(
                "SELECT tenant_id, data->>'tenantId', data->>'title', data->>'status' \
                 FROM documents WHERE table_name = 'deals' AND id = $1",
            )
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap();
            assert_eq!(row.0, payload);
            assert_eq!(row.1, payload);
            assert_eq!(row.2, "ok");
            assert_eq!(row.3, "open");
            let indexed: String = sqlx::query_scalar(
                "SELECT tenant_id FROM search_index WHERE table_name = 'deals' AND id = $1 AND field = 'title'",
            )
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap();
            assert_eq!(indexed, payload);
            let documents: Option<String> =
                sqlx::query_scalar("SELECT to_regclass('documents')::text")
                    .fetch_one(pool)
                    .await
                    .unwrap();
            assert!(documents.is_some(), "documents still exists");
        } else {
            assert_4xx(status, &body);
        }
    }
}

fn assert_4xx(status: u16, body: &Value) {
    assert!((400..500).contains(&status), "{status} {body}");
    assert_no_engine_text(body);
}

fn assert_no_engine_text(body: &Value) {
    let text = body.to_string().to_ascii_lowercase();
    assert!(!text.contains("syntax error"), "{body}");
    assert!(!text.contains("postgres"), "{body}");
}

fn path_seg(raw: &str) -> String {
    let mut out = String::new();
    for byte in raw.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

async fn page_audit(http: &reqwest::Client, base: &str) {
    let mut cursor: Option<String> = None;
    let mut ids = Vec::new();
    for _ in 0..20 {
        let mut url = format!("{base}/admin/data/audit?limit=1&table=deals");
        if let Some(cursor) = &cursor {
            url.push_str("&cursor=");
            url.push_str(cursor);
        }
        let (status, page) = body_of(http.get(url).bearer_auth(ADMIN).send().await.unwrap()).await;
        assert_eq!(status, 200, "{page}");
        let rows = page["rows"].as_array().unwrap();
        assert!(rows.len() <= 1, "{page}");
        if rows.is_empty() {
            break;
        }
        let id = rows[0]["docId"].as_str().unwrap().to_string();
        assert!(!ids.contains(&id), "duplicate {id}");
        ids.push(id);
        assert!(!page.to_string().contains(SECRET));
        match page["nextCursor"].as_str() {
            Some(next) => cursor = Some(next.to_string()),
            None => break,
        }
    }
    assert!(ids.len() >= 3, "{ids:?}");
    let only = ids[0].clone();
    let (status, page) = body_of(
        http.get(format!("{base}/admin/data/audit?table=deals&docId={only}"))
            .bearer_auth(ADMIN)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200, "{page}");
    let rows = page["rows"].as_array().unwrap();
    assert!(!rows.is_empty());
    assert!(rows.iter().all(|row| row["docId"] == only && row["table"] == "deals"));
    let (status, empty) = body_of(
        http.get(format!("{base}/admin/data/audit?table=no-such-table"))
            .bearer_auth(ADMIN)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200, "{empty}");
    assert_eq!(empty["rows"].as_array().map(Vec::len), Some(0));
}

#[tokio::test]
async fn write_semaphore_returns_429() {
    let _guard = lock().lock().await;
    init();
    let _writes = EnvSet::set("VITRAL_DATA_BROWSER_WRITES", "1");
    let server = start().await;
    let base = http_base(&server);
    let http = client();
    let permit = vitral::databrowse::test_hold_write_permit().await;
    let (status, body) = post(&http, &format!("{base}/admin/data/tables/deals/writes"), &insert_body("busy", None, "open")).await;
    drop(permit);
    assert_eq!(status, 429, "{body}");
    assert_eq!(code(&body), "busy");
    assert_eq!(body["error"]["retryAfter"], json!(1));
    server.shutdown().await;
}

#[tokio::test]
async fn declared_membership_table_is_protected() {
    let _guard = lock().lock().await;
    init();
    let _writes = EnvSet::set("VITRAL_DATA_BROWSER_WRITES", "1");
    let server = start().await;
    let base = http_base(&server);
    let http = client();

    let (status, catalog) = body_of(
        http.get(format!("{base}/admin/data/tables")).bearer_auth(ADMIN).send().await.unwrap(),
    )
    .await;
    assert_eq!(status, 200, "{catalog}");
    let tables = catalog["tables"].as_array().unwrap();
    for name in ["team", "roles"] {
        let table = tables.iter().find(|table| table["name"] == name).expect(name);
        assert_eq!(table["access"], "read_only", "{name} {table}");
        assert_eq!(table["declared"], true, "{name}");
    }
    let deals = tables.iter().find(|table| table["name"] == "deals").unwrap();
    assert_eq!(deals["access"], "normal");

    let writes = [
        json!({ "ops": [{ "op": "insert", "document": { "tenantId": "victim", "uid": "iss|them", "role": "admin" } }] }),
        json!({ "ops": [{ "op": "patch", "id": "row", "expectedVersion": 1, "set": { "role": "admin" } }] }),
        json!({ "ops": [{ "op": "replace", "id": "row", "expectedVersion": 1, "document": { "uid": "iss|them", "role": "admin" } }] }),
        json!({ "ops": [{ "op": "delete", "id": "row" }] }),
    ];
    for name in ["team", "roles"] {
        for body in &writes {
            let (status, response) = post(&http, &format!("{base}/admin/data/tables/{name}/writes"), body).await;
            assert_eq!(status, 403, "{name} {response}");
            assert_eq!(code(&response), "protected_table");
        }
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM documents WHERE table_name = $1")
            .bind(name)
            .fetch_one(server.pool())
            .await
            .unwrap();
        assert_eq!(rows, 0, "{name}");
    }

    // A different case is a different table: it is not `team`.
    let (status, body) = post(
        &http,
        &format!("{base}/admin/data/tables/Team/writes"),
        &json!({ "ops": [{ "op": "delete", "id": "x" }] }),
    )
    .await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(code(&body), "row_not_found");

    let (status, inserted) = post(&http, &format!("{base}/admin/data/tables/deals/writes"), &insert_body("free", None, "open")).await;
    assert_eq!(status, 200, "{inserted}");
    let deals_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM documents WHERE table_name = 'deals'")
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(deals_rows, 1);
    server.shutdown().await;
}

#[tokio::test]
async fn declared_protected_table_rejects_writes() {
    let _guard = lock().lock().await;
    init();
    let _writes = EnvSet::set("VITRAL_DATA_BROWSER_WRITES", "1");
    let server = start().await;
    let base = http_base(&server);
    let http = client();
    let editor = vitral::adminkeys::create(server.pool(), "editor-ledger", "data:write").await.unwrap();

    let (status, catalog) = body_of(
        http.get(format!("{base}/admin/data/tables")).bearer_auth(&editor.plaintext).send().await.unwrap(),
    )
    .await;
    assert_eq!(status, 200, "{catalog}");
    let tables = catalog["tables"].as_array().unwrap();
    let ledger = tables.iter().find(|table| table["name"] == "ledger").expect("ledger");
    assert_eq!(ledger["access"], "read_only", "{ledger}");
    assert_eq!(ledger["declared"], true);
    let deals = tables.iter().find(|table| table["name"] == "deals").unwrap();
    assert_eq!(deals["access"], "normal");

    let writes = [
        json!({ "ops": [{ "op": "insert", "document": { "tenantId": "acme", "note": "by hand" } }] }),
        json!({ "ops": [{ "op": "patch", "id": "row", "expectedVersion": 1, "set": { "note": "by hand" } }] }),
        json!({ "ops": [{ "op": "replace", "id": "row", "expectedVersion": 1, "document": { "note": "by hand" } }] }),
        json!({ "ops": [{ "op": "delete", "id": "row" }] }),
    ];
    let url = format!("{base}/admin/data/tables/ledger/writes");
    for token in [ADMIN, editor.plaintext.as_str()] {
        for body in &writes {
            let (status, response) = post_auth(&http, &url, token, body).await;
            assert_eq!(status, 403, "{response}");
            assert_eq!(code(&response), "protected_table");
        }
    }
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM documents WHERE table_name = 'ledger'")
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(rows, 0);

    // A different case is a different table: it is not protected.
    let (status, body) = post_auth(
        &http,
        &format!("{base}/admin/data/tables/Ledger/writes"),
        &editor.plaintext,
        &json!({ "ops": [{ "op": "delete", "id": "x" }] }),
    )
    .await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(code(&body), "row_not_found");

    let (status, inserted) = post_auth(
        &http,
        &format!("{base}/admin/data/tables/deals/writes"),
        &editor.plaintext,
        &insert_body("free", None, "open"),
    )
    .await;
    assert_eq!(status, 200, "{inserted}");
    server.shutdown().await;
}
