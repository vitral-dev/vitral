//! Development hot reload: `POST /admin/deploy`, `POST /admin/codegen` (the dry run the npm CLI's
//! `vitral codegen` calls) and `GET /admin/functions` (development hot reload).
//!
//! Its own binary: it sets `VITRAL_ADMIN_TOKEN` for the whole process. The scenes source is never
//! read from the environment here: each server picks it (`TestServer::start_push` or `start`).
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};
use vitral::deploy::{MAX_BUNDLE_BYTES, ScenesSource, Units, sha256_hex};
use vitral::harness::{TestServer, WsClient};
use vitral::subscribe::Principal;

const ADMIN: &str = "admin-token-for-deploy-tests-0123456789";

/// Once, before any engine: process variables are shared by the whole binary.
fn init() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        std::env::set_var("VITRAL_ADMIN_TOKEN", ADMIN);
    });
}

/// v1 of a tiny app: a strict table, a mutation that writes it and a query that counts it.
const NOTES_V1: &str = r#"
defineTable("notes", { text: v.string() });

mutation("addNote", {
  access: { public: "deploy test fixture, open on purpose" },
  args: { text: v.string() },
  handler: async (ctx, args) => {
    await ctx.db.insert("notes", { id: ctx.newId(), tenantId: "t", text: args.text });
    return null;
  },
});

query("listNotes", {
  access: { public: "deploy test fixture, open on purpose" },
  args: {},
  handler: async (ctx) => {
    const rows = await ctx.db.query("notes").where({ tenantId: "t" }).collect();
    return { version: "v1", count: rows.length };
  },
});
"#;

/// v2: the same query returns another version tag.
fn notes_v2() -> String {
    NOTES_V1.replace(r#"version: "v1""#, r#"version: "v2""#)
}

/// v3: v1 plus a new index and a query that uses it.
fn notes_v3() -> String {
    format!(
        "{NOTES_V1}\n{}",
        r#"
index("notes", "by_text", ["text"]);

query("notesByText", {
  access: { public: "deploy test fixture, open on purpose" },
  args: { text: v.string() },
  handler: async (ctx, args) => {
    const rows = await ctx.db
      .query("notes")
      .withIndex("by_text", (q) => q.eq("text", args.text))
      .collect();
    return { count: rows.length };
  },
});
"#
    )
}

/// v1 with `listNotes` turned into an `internalQuery`. `addNote` stays public.
fn notes_internal_query() -> String {
    let js = NOTES_V1.replace(
        r#"query("listNotes", {
  access: { public: "deploy test fixture, open on purpose" },
"#,
        "internalQuery(\"listNotes\", {\n",
    );
    assert_ne!(js, NOTES_V1);
    js
}

/// `notes_internal_query` with `addNote` turned into an `internalMutation` too.
fn notes_all_internal() -> String {
    let js = notes_internal_query().replace(
        r#"mutation("addNote", {
  access: { public: "deploy test fixture, open on purpose" },
"#,
        "internalMutation(\"addNote\", {\n",
    );
    assert_ne!(js, notes_internal_query());
    js
}

/// An empty directory: in push mode `SCENES_DIR` only holds `auth.config.json` and `limits.json`.
struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!("vitral-deploy-{label}-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn with_scene(label: &str, file: &str, source: &str) -> Self {
        let dir = Self::new(label);
        std::fs::write(dir.0.join(file), source).unwrap();
        dir
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn http_base(server: &TestServer) -> String {
    server.url.replacen("ws://", "http://", 1).trim_end_matches('/').to_string()
}

async fn read_json(res: reqwest::Response) -> (u16, Value) {
    let status = res.status().as_u16();
    let text = res.text().await.unwrap();
    (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
}

/// The request body: a list of units with the app unit alone.
fn app_body(js: &str) -> Value {
    json!({ "units": [{ "name": "app", "js": js }] })
}

/// The bundle hash of the app unit alone, computed here from the documented canonical form
/// (compact JSON, keys `js` then `name`) rather than through the engine's code.
fn app_sha(js: &str) -> String {
    let canonical = format!("[{{\"js\":{},\"name\":\"app\"}}]", serde_json::to_string(js).unwrap());
    let sha = sha256_hex(&canonical);
    assert_eq!(sha, Units::app(js).sha256());
    sha
}

async fn post_admin(server: &TestServer, route: &str, body: &Value) -> (u16, Value) {
    let res = reqwest::Client::new()
        .post(format!("{}/admin/{route}", http_base(server)))
        .bearer_auth(ADMIN)
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    read_json(res).await
}

async fn deploy(server: &TestServer, js: &str) -> (u16, Value) {
    post_admin(server, "deploy", &app_body(js)).await
}

async fn codegen(server: &TestServer, js: &str) -> (u16, Value) {
    post_admin(server, "codegen", &app_body(js)).await
}

async fn functions(server: &TestServer) -> Value {
    let res = reqwest::Client::new()
        .get(format!("{}/admin/functions", http_base(server)))
        .bearer_auth(ADMIN)
        .send()
        .await
        .unwrap();
    let (status, body) = read_json(res).await;
    assert_eq!(status, 200, "{body}");
    body
}

fn names(listed: &Value) -> Vec<String> {
    let mut out: Vec<String> = listed["functions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["name"].as_str().unwrap().to_string())
        .collect();
    out.sort();
    out
}

async fn stored_bundles(server: &TestServer) -> Vec<String> {
    sqlx::query_scalar("SELECT sha256 FROM scene_bundles ORDER BY id")
        .fetch_all(server.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn a_subscriber_gets_the_new_result_after_a_deploy_without_reconnecting() {
    init();
    let dir = TempDir::new("live");
    let server = TestServer::start_push(&dir.0, false).await.unwrap();

    // Push mode with nothing stored boots with an empty registry.
    let before = functions(&server).await;
    assert_eq!(before["source"], "push");
    assert_eq!(before["functions"], json!([]));
    assert_eq!(before["sha256"], app_sha(""));
    assert!(before["appliedAt"].is_null(), "{before}");
    assert_eq!(before["deployInProgress"], false);

    let (status, v1) = deploy(&server, NOTES_V1).await;
    assert_eq!(status, 200, "{v1}");
    assert_eq!(v1["sha256"], app_sha(NOTES_V1));
    assert!(v1["appliedAt"].is_string(), "{v1}");
    // The types come back in the response, from the registry that was just applied.
    let api = v1["api"].as_str().unwrap();
    assert!(api.contains("\"listNotes\"") && api.contains("\"addNote\""), "{api}");
    let data_model = v1["dataModel"].as_str().unwrap();
    assert!(data_model.contains("notes") && data_model.contains("text: string"), "{data_model}");
    assert_eq!(names(&v1), vec!["addNote", "listNotes"]);
    assert!(v1["functions"].as_array().unwrap().iter().all(|f| f["unit"] == "app"), "{v1}");
    assert_eq!(v1["tables"], json!(["notes"]));

    let ws = WsClient::connect(&server.url).await.unwrap();
    let first = ws.subscribe("s", "listNotes", json!({})).await.unwrap();
    assert_eq!(first["result"], json!({ "version": "v1", "count": 0 }), "{first}");

    let (status, v2) = deploy(&server, &notes_v2()).await;
    assert_eq!(status, 200, "{v2}");
    // Same socket, same subscription: the engine re-runs it with the new code.
    let pushed = ws
        .wait_result("s", |m| m["result"]["version"] == "v2", Duration::from_secs(15))
        .await
        .unwrap();
    assert_eq!(pushed["result"], json!({ "version": "v2", "count": 0 }));

    // Writes still reach it afterwards.
    let m = ws.mutate("m", "addNote", json!({ "text": "a" })).await.unwrap();
    assert_eq!(m["type"], "mutation_ok", "{m}");
    ws.wait_result("s", |m| m["result"] == json!({ "version": "v2", "count": 1 }), Duration::from_secs(15))
        .await
        .unwrap();

    let after = functions(&server).await;
    assert_eq!(after["sha256"], app_sha(&notes_v2()));
    assert_eq!(after["appliedAt"], v2["appliedAt"]);
    assert!(after["lastError"].is_null(), "{after}");
    let list = after["functions"].as_array().unwrap();
    let query = list.iter().find(|f| f["name"] == "listNotes").unwrap();
    assert_eq!(query["unit"], "app");
    assert_eq!(query["kind"], "query");
    assert_eq!(query["visibility"], "public");
    assert_eq!(query["access"], "public");
    assert_eq!(stored_bundles(&server).await, vec![app_sha(NOTES_V1), app_sha(&notes_v2())]);
    // The stored artifact is the units list; `js` repeats the app unit's script.
    let (units, js): (Value, String) =
        sqlx::query_as("SELECT units, js FROM scene_bundles ORDER BY id DESC LIMIT 1")
            .fetch_one(server.pool())
            .await
            .unwrap();
    assert_eq!(units, json!([{ "name": "app", "js": notes_v2() }]));
    assert_eq!(js, notes_v2());
    server.shutdown().await;
}

#[tokio::test]
async fn a_broken_bundle_is_rejected_and_the_old_code_keeps_serving() {
    init();
    let dir = TempDir::new("broken");
    let server = TestServer::start_push(&dir.0, false).await.unwrap();
    let (status, body) = deploy(&server, NOTES_V1).await;
    assert_eq!(status, 200, "{body}");
    let ws = WsClient::connect(&server.url).await.unwrap();
    let first = ws.subscribe("s", "listNotes", json!({})).await.unwrap();
    assert_eq!(first["result"], json!({ "version": "v1", "count": 0 }));

    // A syntax error.
    let syntax = format!("{}\nconst = ;\n", notes_v2());
    let (status, body) = deploy(&server, &syntax).await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["code"], "invalid_bundle");
    assert!(!body["error"].as_str().unwrap_or("").is_empty(), "{body}");

    // A public function without `access` (the server runs in `enforce`, like boot).
    let no_access = notes_v2().replace(
        r#"  access: { public: "deploy test fixture, open on purpose" },
  args: {},"#,
        "  args: {},",
    );
    assert_ne!(no_access, notes_v2());
    let (status, body) = deploy(&server, &no_access).await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["code"], "invalid_bundle");

    // A cron that names a function that does not exist.
    let bad_cron = format!("{}\ncronJobs().interval(\"tick\", {{ minutes: 5 }}, \"nope\", {{}});\n", notes_v2());
    let (status, body) = deploy(&server, &bad_cron).await;
    assert_eq!(status, 400, "{body}");

    // Too large: refused before evaluation.
    let huge = format!("//{}", "x".repeat(MAX_BUNDLE_BYTES));
    let (status, body) = deploy(&server, &huge).await;
    assert_eq!(status, 413, "{body}");
    assert_eq!(body["code"], "bundle_too_large");

    // Nothing changed: the same code, the same registry, only the first bundle stored.
    let listed = functions(&server).await;
    assert_eq!(listed["sha256"], app_sha(NOTES_V1));
    assert_eq!(names(&listed), vec!["addNote", "listNotes"]);
    assert!(listed["lastError"]["message"].is_string(), "{listed}");
    assert_eq!(stored_bundles(&server).await, vec![app_sha(NOTES_V1)]);

    // The live subscription still gets results computed by v1.
    let m = ws.mutate("m", "addNote", json!({ "text": "a" })).await.unwrap();
    assert_eq!(m["type"], "mutation_ok", "{m}");
    let got = ws
        .wait_result("s", |m| m["result"]["count"] == 1, Duration::from_secs(15))
        .await
        .unwrap();
    assert_eq!(got["result"], json!({ "version": "v1", "count": 1 }));
    assert!(
        ws.results("s").iter().all(|m| m["result"]["version"] == "v1"),
        "{:?}",
        ws.results("s")
    );

    // A good deploy afterwards clears the last error.
    let (status, body) = deploy(&server, &notes_v2()).await;
    assert_eq!(status, 200, "{body}");
    assert!(functions(&server).await["lastError"].is_null());
    server.shutdown().await;
}

#[tokio::test]
async fn an_index_declared_by_a_deploy_is_usable_right_away() {
    init();
    let dir = TempDir::new("index");
    let server = TestServer::start_push(&dir.0, false).await.unwrap();
    let (status, body) = deploy(&server, NOTES_V1).await;
    assert_eq!(status, 200, "{body}");
    let ws = WsClient::connect(&server.url).await.unwrap();
    for (id, text) in [("m1", "a"), ("m2", "b"), ("m3", "b")] {
        let m = ws.mutate(id, "addNote", json!({ "text": text })).await.unwrap();
        assert_eq!(m["type"], "mutation_ok", "{m}");
    }

    let (status, body) = deploy(&server, &notes_v3()).await;
    assert_eq!(status, 200, "{body}");
    // Documents written before the deploy are in the new index (built during the deploy).
    let first = ws.subscribe("idx", "notesByText", json!({ "text": "b" })).await.unwrap();
    assert_eq!(first["result"], json!({ "count": 2 }), "{first}");
    // Writes after the deploy keep it up to date and wake the subscription.
    let m = ws.mutate("m4", "addNote", json!({ "text": "b" })).await.unwrap();
    assert_eq!(m["type"], "mutation_ok", "{m}");
    ws.wait_result("idx", |m| m["result"]["count"] == 3, Duration::from_secs(15))
        .await
        .unwrap();
    server.shutdown().await;
}

#[tokio::test]
async fn a_restarted_push_engine_loads_the_last_applied_bundle() {
    init();
    let dir = TempDir::new("restart");
    let server = TestServer::start_push(&dir.0, false).await.unwrap();
    for js in [NOTES_V1.to_string(), notes_v2()] {
        let (status, body) = deploy(&server, &js).await;
        assert_eq!(status, 200, "{body}");
    }
    // A failed deploy afterwards does not become the latest bundle.
    let (status, _) = deploy(&server, "query(").await;
    assert_eq!(status, 400);
    server.engine.request_shutdown();

    let engine = server
        .boot_again(&dir.0, vitral::access::Mode::Enforce, ScenesSource::Push)
        .await
        .unwrap();
    let out = engine
        .query("listNotes", &json!({}), &Principal::Server(None))
        .await
        .map_err(|err| err.into_message())
        .unwrap();
    assert_eq!(out.result, json!({ "version": "v2", "count": 0 }));
    let status = engine.deploy_status();
    assert_eq!(status["source"], "push");
    assert_eq!(status["sha256"], app_sha(&notes_v2()));
    assert!(status["appliedAt"].is_string(), "{status}");
    assert!(status["lastError"].is_null(), "{status}");
    engine.request_shutdown();
    engine.pool().close().await;
    server.shutdown().await;
}

#[tokio::test]
async fn a_stored_bundle_that_no_longer_loads_boots_empty_and_says_why() {
    init();
    let dir = TempDir::new("stale");
    let server = TestServer::start_push(&dir.0, false).await.unwrap();
    // A bundle stored by hand that the engine cannot evaluate (as after an engine upgrade).
    sqlx::query("INSERT INTO scene_bundles (sha256, js) VALUES ($1, $2)")
        .bind(sha256_hex("query("))
        .bind("query(")
        .execute(server.pool())
        .await
        .unwrap();
    server.engine.request_shutdown();

    let engine = server
        .boot_again(&dir.0, vitral::access::Mode::Enforce, ScenesSource::Push)
        .await
        .expect("push mode still boots, so a fixed bundle can be pushed");
    assert!(engine.registry_snapshot().is_empty());
    let status = engine.deploy_status();
    assert!(
        status["lastError"]["message"].as_str().unwrap_or("").contains("did not load at boot"),
        "{status}"
    );
    engine.request_shutdown();
    engine.pool().close().await;
    server.shutdown().await;
}

#[tokio::test]
async fn a_push_engine_boots_an_old_row_without_units() {
    init();
    let dir = TempDir::new("old-row");
    let server = TestServer::start_push(&dir.0, false).await.unwrap();
    // A row as `POST /admin/deploy` stored it before the `units` column: `sha256` over the JS.
    sqlx::query("INSERT INTO scene_bundles (sha256, js) VALUES ($1, $2)")
        .bind(sha256_hex(&notes_v2()))
        .bind(notes_v2())
        .execute(server.pool())
        .await
        .unwrap();
    server.engine.request_shutdown();

    let engine = server
        .boot_again(&dir.0, vitral::access::Mode::Enforce, ScenesSource::Push)
        .await
        .unwrap();
    let out = engine
        .query("listNotes", &json!({}), &Principal::Server(None))
        .await
        .map_err(|err| err.into_message())
        .unwrap();
    assert_eq!(out.result, json!({ "version": "v2", "count": 0 }));
    let status = engine.deploy_status();
    // Read as the app unit alone, so it reports the hash a deploy of that unit stores.
    assert_eq!(status["sha256"], app_sha(&notes_v2()));
    assert!(status["appliedAt"].is_string(), "{status}");
    assert!(status["lastError"].is_null(), "{status}");
    engine.request_shutdown();
    engine.pool().close().await;
    server.shutdown().await;
}

#[tokio::test]
async fn a_stored_units_list_with_a_component_boots_empty_and_says_why() {
    init();
    let dir = TempDir::new("stored-component");
    let server = TestServer::start_push(&dir.0, false).await.unwrap();
    // As a newer engine with components might store it: this one only loads the app unit.
    let units = json!([{ "name": "app", "js": NOTES_V1 }, { "name": "auth", "js": "" }]);
    sqlx::query("INSERT INTO scene_bundles (sha256, js, units) VALUES ($1, $2, $3)")
        .bind("0".repeat(64))
        .bind(NOTES_V1)
        .bind(&units)
        .execute(server.pool())
        .await
        .unwrap();
    server.engine.request_shutdown();

    let engine = server
        .boot_again(&dir.0, vitral::access::Mode::Enforce, ScenesSource::Push)
        .await
        .expect("push mode still boots, so a supported bundle can be pushed");
    assert!(engine.registry_snapshot().is_empty());
    let status = engine.deploy_status();
    let message = status["lastError"]["message"].as_str().unwrap_or("");
    assert!(message.contains("did not load at boot") && message.contains("not supported yet"), "{status}");
    assert_eq!(status["sha256"], app_sha(""));
    engine.request_shutdown();
    engine.pool().close().await;
    server.shutdown().await;
}

#[tokio::test]
async fn the_old_body_and_unsupported_units_are_rejected_and_change_nothing() {
    init();
    let dir = TempDir::new("units");
    let server = TestServer::start_push(&dir.0, false).await.unwrap();
    let (status, body) = deploy(&server, NOTES_V1).await;
    assert_eq!(status, 200, "{body}");
    let before = functions(&server).await;

    let v2 = notes_v2();
    let cases = [
        // A top-level `js` body is refused, and the message names the new shape.
        (json!({ "js": v2 }), "bad_request"),
        (json!({ "units": [] }), "bad_request"),
        (json!({ "units": { "name": "app", "js": v2 } }), "bad_request"),
        (json!({ "units": [{ "name": "app" }] }), "bad_request"),
        (json!({ "units": [{ "js": v2 }] }), "bad_request"),
        (json!({ "units": [{ "name": "app", "js": 1 }] }), "bad_request"),
        // A component, alone or next to the app: not supported yet, never evaluated or stored.
        (json!({ "units": [{ "name": "auth", "js": v2 }] }), "components_unsupported"),
        (
            json!({ "units": [{ "name": "app", "js": v2 }, { "name": "auth", "js": v2 }] }),
            "components_unsupported",
        ),
        (
            json!({ "units": [{ "name": "app", "js": v2 }, { "name": "app", "js": v2 }] }),
            "components_unsupported",
        ),
    ];
    for route in ["deploy", "codegen"] {
        for (request, code) in &cases {
            let (status, body) = post_admin(&server, route, request).await;
            assert_eq!(status, 400, "{route} {request}: {body}");
            assert_eq!(body["code"], *code, "{route} {request}: {body}");
            let message = body["error"].as_str().unwrap_or("");
            assert!(message.contains("unit"), "{route} {request}: {body}");
        }
        let (_, legacy) = post_admin(&server, route, &json!({ "js": v2 })).await;
        let message = legacy["error"].as_str().unwrap();
        assert!(
            message.contains(r#"{"units": [{"name": "app", "js": "<bundle>"}]}"#),
            "the old body's error names the new shape: {message}"
        );
    }
    let (_, component) = post_admin(&server, "deploy", &json!({ "units": [{ "name": "auth", "js": v2 }] })).await;
    assert!(component["error"].as_str().unwrap().contains("components are not supported yet"), "{component}");

    // None of the rejected requests changed the live code, stored a bundle or counted as a failed
    // deploy.
    let unchanged = functions(&server).await;
    assert_eq!(unchanged["sha256"], app_sha(NOTES_V1));
    assert_eq!(unchanged["appliedAt"], before["appliedAt"]);
    assert_eq!(unchanged["api"], before["api"]);
    assert!(unchanged["lastError"].is_null(), "{unchanged}");
    assert_eq!(stored_bundles(&server).await, vec![app_sha(NOTES_V1)]);

    // Extra properties on the app unit are ignored, and not stored.
    let (status, body) =
        post_admin(&server, "deploy", &json!({ "units": [{ "name": "app", "js": v2, "version": "1.0.0" }] })).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["sha256"], app_sha(&v2));
    let after = functions(&server).await;
    assert_eq!(after["sha256"], app_sha(&v2));
    assert!(after["lastError"].is_null(), "{after}");
    assert_eq!(stored_bundles(&server).await, vec![app_sha(NOTES_V1), app_sha(&v2)]);
    let units: Value = sqlx::query_scalar("SELECT units FROM scene_bundles ORDER BY id DESC LIMIT 1")
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(units, json!([{ "name": "app", "js": v2 }]));
    server.shutdown().await;
}

#[tokio::test]
async fn dir_mode_rejects_deploys_and_still_loads_scenes_dir() {
    init();
    let dir = TempDir::with_scene("dir", "notes.ts", NOTES_V1);
    let server = TestServer::start(&dir.0, false).await.unwrap();

    let (status, body) = deploy(&server, &notes_v2()).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["code"], "push_mode_required");
    assert!(body["error"].as_str().unwrap().contains("VITRAL_SCENES_SOURCE=push"), "{body}");
    assert!(stored_bundles(&server).await.is_empty());

    let listed = functions(&server).await;
    assert_eq!(listed["source"], "dir");
    assert_eq!(names(&listed), vec!["addNote", "listNotes"]);
    assert!(listed["appliedAt"].is_null(), "{listed}");
    assert!(listed["lastError"].is_null(), "a refused deploy is not a failed one: {listed}");

    let ws = WsClient::connect(&server.url).await.unwrap();
    let first = ws.subscribe("s", "listNotes", json!({})).await.unwrap();
    assert_eq!(first["result"], json!({ "version": "v1", "count": 0 }));
    server.shutdown().await;
}

#[tokio::test]
async fn deploy_and_functions_need_the_admin_token() {
    init();
    let dir = TempDir::new("auth");
    let server = TestServer::start_push(&dir.0, false).await.unwrap();
    let base = http_base(&server);
    let http = reqwest::Client::new();
    let body = app_body(NOTES_V1).to_string();

    let none = http.post(format!("{base}/admin/deploy")).body(body.clone()).send().await.unwrap();
    assert_eq!(none.status(), 401);
    let wrong = http
        .post(format!("{base}/admin/deploy"))
        .bearer_auth("x".repeat(ADMIN.len()))
        .body(body.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), 401);
    // A server key is not an admin token.
    let key = vitral::apikeys::create(server.pool(), "not-admin").await.unwrap();
    let server_key = http
        .post(format!("{base}/admin/deploy"))
        .bearer_auth(&key.plaintext)
        .body(body.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(server_key.status(), 401);
    // The right token from something that looks like a browser.
    let browser = http
        .post(format!("{base}/admin/deploy"))
        .bearer_auth(ADMIN)
        .header("origin", "https://app.example.com")
        .body(body.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(browser.status(), 403);
    let bad_json = http
        .post(format!("{base}/admin/deploy"))
        .bearer_auth(ADMIN)
        .body("{\"code\": 1}")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_json.status(), 400);

    let list = http.get(format!("{base}/admin/functions")).send().await.unwrap();
    assert_eq!(list.status(), 401);

    // None of those deployed anything.
    assert!(stored_bundles(&server).await.is_empty());
    assert_eq!(functions(&server).await["functions"], json!([]));
    server.shutdown().await;
}

#[tokio::test]
async fn a_job_whose_function_was_removed_fails_with_a_clear_message() {
    init();
    let dir = TempDir::new("jobs");
    let server = TestServer::start_push(&dir.0, false).await.unwrap();
    let (status, body) = deploy(&server, NOTES_V1).await;
    assert_eq!(status, 200, "{body}");
    sqlx::query(
        "INSERT INTO jobs (id, name, args, run_at, status, attempts) \
         VALUES (gen_random_uuid(), 'removedByDeploy', '{}', now(), 'pending', 0)",
    )
    .execute(server.pool())
    .await
    .unwrap();
    assert_eq!(server.tick_job().await.unwrap(), vitral::jobs::JobTick::Failed);
    let error: Option<String> = sqlx::query_scalar("SELECT last_error FROM jobs WHERE name = 'removedByDeploy'")
        .fetch_one(server.pool())
        .await
        .unwrap();
    let error = error.unwrap_or_default();
    assert!(error.contains("function not registered") && error.contains("removedByDeploy"), "{error}");
    server.shutdown().await;
}

async fn api_call(server: &TestServer, key: &str, route: &str, body: Value) -> (u16, Value) {
    let res = reqwest::Client::new()
        .post(format!("{}/api/{route}", http_base(server)))
        .bearer_auth(key)
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    read_json(res).await
}

#[tokio::test]
async fn a_function_a_deploy_makes_internal_stops_answering_clients() {
    init();
    let dir = TempDir::new("internal");
    let server = TestServer::start_push(&dir.0, false).await.unwrap();
    let (status, body) = deploy(&server, NOTES_V1).await;
    assert_eq!(status, 200, "{body}");
    let ws = WsClient::connect(&server.url).await.unwrap();
    let first = ws.subscribe("s", "listNotes", json!({})).await.unwrap();
    assert_eq!(first["result"], json!({ "version": "v1", "count": 0 }), "{first}");

    // `listNotes` becomes an `internalQuery`. The re-run after the deploy must not deliver it.
    let (status, body) = deploy(&server, &notes_internal_query()).await;
    assert_eq!(status, 200, "{body}");
    let pushed = ws
        .wait_match(|m| m["id"] == "s", Duration::from_secs(15))
        .await
        .unwrap();
    assert_eq!(pushed["type"], "error", "the next push is the error, not a result: {pushed}");
    assert_eq!(pushed["message"], "function not registered: listNotes");

    // A write the old subscription read wakes it again: still the error, never data.
    // Do not use `wait_match` (its shared cursor can skip the "s" error if it arrives
    // before mutation_ok) or `sync` (`sync` is answered immediately and does not wait
    // for the drain). Scan the full log with a deadline, like `wait_result`.
    let before = ws.messages("s").len();
    let m = ws.mutate("m1", "addNote", json!({ "text": "a" })).await.unwrap();
    assert_eq!(m["type"], "mutation_ok", "{m}");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let later: Vec<_> = ws.messages("s").into_iter().skip(before).collect();
        if later.iter().any(|msg| {
            msg["type"] == "error" && msg["message"] == "function not registered: listNotes"
        }) {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("expected a not-registered error after the write, got {later:?}");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let results = ws.results("s");
    assert_eq!(results.len(), 1, "only the result from before the deploy: {results:?}");

    // A new client call fails the same way: a new subscription and the HTTP API.
    let fresh = ws.subscribe("s2", "listNotes", json!({})).await.unwrap();
    assert_eq!(fresh["type"], "error", "{fresh}");
    assert_eq!(fresh["message"], "function not registered: listNotes");
    let key = vitral::apikeys::create(server.pool(), "internal-flip").await.unwrap();
    let (status, body) = api_call(
        &server,
        &key.plaintext,
        "query",
        json!({ "path": "listNotes", "args": {}, "format": "json" }),
    )
    .await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["errorMessage"], "function not registered: listNotes");

    // Now `addNote` becomes an `internalMutation`: new client mutations fail the same way, with
    // and without an idempotency key, and nothing is written.
    let (status, body) = deploy(&server, &notes_all_internal()).await;
    assert_eq!(status, 200, "{body}");
    let m = ws.mutate("m2", "addNote", json!({ "text": "b" })).await.unwrap();
    assert_eq!(m["type"], "error", "{m}");
    assert_eq!(m["message"], "function not registered: addNote");
    for idempotency in [None, Some("flip-1")] {
        let mut call = json!({ "path": "addNote", "args": { "text": "c" }, "format": "json" });
        if let Some(k) = idempotency {
            call["idempotencyKey"] = json!(k);
        }
        let (status, body) = api_call(&server, &key.plaintext, "mutation", call).await;
        assert_eq!(status, 404, "{body}");
        assert_eq!(body["errorMessage"], "function not registered: addNote");
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM documents WHERE table_name = 'notes'")
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(count, 1, "only the write from before the second deploy");
    server.shutdown().await;
}

#[tokio::test]
async fn codegen_returns_the_types_of_a_bundle_without_applying_it() {
    init();
    let dir = TempDir::new("codegen");
    let server = TestServer::start_push(&dir.0, false).await.unwrap();
    let (status, body) = deploy(&server, NOTES_V1).await;
    assert_eq!(status, 200, "{body}");
    let ws = WsClient::connect(&server.url).await.unwrap();
    let first = ws.subscribe("s", "listNotes", json!({})).await.unwrap();
    assert_eq!(first["result"], json!({ "version": "v1", "count": 0 }), "{first}");
    // A document the v3 index would cover if the dry run reconciled it.
    let m = ws.mutate("m0", "addNote", json!({ "text": "a" })).await.unwrap();
    assert_eq!(m["type"], "mutation_ok", "{m}");
    let before = functions(&server).await;
    // `GET /admin/functions` carries the types of the live registry too.
    assert!(before["api"].as_str().unwrap().contains("\"listNotes\""), "{before}");
    assert!(!before["api"].as_str().unwrap().contains("notesByText"), "{before}");
    assert!(before["dataModel"].as_str().unwrap().contains("text: string"), "{before}");

    // v3 adds an index and a query: the dry run types it.
    let (status, typed) = codegen(&server, &notes_v3()).await;
    assert_eq!(status, 200, "{typed}");
    assert_eq!(typed["sha256"], app_sha(&notes_v3()));
    assert!(typed["appliedAt"].is_null(), "a dry run applies nothing: {typed}");
    assert_eq!(typed["warnings"], json!([]));
    assert!(typed["api"].as_str().unwrap().contains("\"notesByText\""), "{typed}");
    assert!(typed["dataModel"].as_str().unwrap().contains("text: string"), "{typed}");
    assert_eq!(names(&typed), vec!["addNote", "listNotes", "notesByText"]);
    assert_eq!(typed["tables"], json!(["notes"]));

    // Nothing changed: same live hash, registry, stored bundles and no index for v3.
    let after = functions(&server).await;
    assert_eq!(after["sha256"], app_sha(NOTES_V1));
    assert_eq!(after["appliedAt"], before["appliedAt"]);
    assert_eq!(after["api"], before["api"]);
    assert_eq!(names(&after), vec!["addNote", "listNotes"]);
    assert!(after["lastError"].is_null(), "{after}");
    assert_eq!(stored_bundles(&server).await, vec![app_sha(NOTES_V1)]);
    let entries: i64 = sqlx::query_scalar("SELECT count(*) FROM index_entries WHERE index_name = 'by_text'")
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(entries, 0, "a dry run reconciles no index");
    let fresh = ws.subscribe("s2", "notesByText", json!({ "text": "a" })).await.unwrap();
    assert_eq!(fresh["type"], "error", "the dry-run function is not live: {fresh}");

    // Writes and the open subscription still run v1.
    let m = ws.mutate("m", "addNote", json!({ "text": "a" })).await.unwrap();
    assert_eq!(m["type"], "mutation_ok", "{m}");
    let got = ws
        .wait_result("s", |m| m["result"]["count"] == 2, Duration::from_secs(15))
        .await
        .unwrap();
    assert_eq!(got["result"], json!({ "version": "v1", "count": 2 }));
    server.shutdown().await;
}

#[tokio::test]
async fn codegen_of_an_invalid_bundle_fails_like_a_deploy_and_applies_nothing() {
    init();
    let dir = TempDir::new("codegen-invalid");
    let server = TestServer::start_push(&dir.0, false).await.unwrap();
    let (status, body) = deploy(&server, NOTES_V1).await;
    assert_eq!(status, 200, "{body}");

    let syntax = format!("{}\nconst = ;\n", notes_v2());
    let (status, body) = codegen(&server, &syntax).await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["code"], "invalid_bundle");
    assert!(!body["error"].as_str().unwrap_or("").is_empty(), "{body}");

    // A public function without `access` (the server runs in `enforce`).
    let no_access = notes_v2().replace(
        r#"  access: { public: "deploy test fixture, open on purpose" },
  args: {},"#,
        "  args: {},",
    );
    assert_ne!(no_access, notes_v2());
    let (status, body) = codegen(&server, &no_access).await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["code"], "invalid_bundle");

    let huge = format!("//{}", "x".repeat(MAX_BUNDLE_BYTES));
    let (status, body) = codegen(&server, &huge).await;
    assert_eq!(status, 413, "{body}");
    assert_eq!(body["code"], "bundle_too_large");

    // A failed dry run is not a failed deploy: no `lastError`, the same live code.
    let listed = functions(&server).await;
    assert_eq!(listed["sha256"], app_sha(NOTES_V1));
    assert!(listed["lastError"].is_null(), "{listed}");
    assert_eq!(stored_bundles(&server).await, vec![app_sha(NOTES_V1)]);
    server.shutdown().await;
}

#[tokio::test]
async fn dir_mode_rejects_codegen_like_deploy() {
    init();
    let dir = TempDir::with_scene("codegen-dir", "notes.ts", NOTES_V1);
    let server = TestServer::start(&dir.0, false).await.unwrap();
    let (status, body) = codegen(&server, &notes_v2()).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["code"], "push_mode_required");
    assert!(body["error"].as_str().unwrap().contains("VITRAL_SCENES_SOURCE=push"), "{body}");
    // In dir mode `GET /admin/functions` still types the live registry.
    let listed = functions(&server).await;
    assert!(listed["api"].as_str().unwrap().contains("\"listNotes\""), "{listed}");
    server.shutdown().await;
}

#[tokio::test]
async fn codegen_needs_the_admin_token_and_refuses_a_browser() {
    init();
    let dir = TempDir::new("codegen-auth");
    let server = TestServer::start_push(&dir.0, false).await.unwrap();
    let base = http_base(&server);
    let http = reqwest::Client::new();
    let body = app_body(NOTES_V1).to_string();
    let url = format!("{base}/admin/codegen");

    let none = http.post(&url).body(body.clone()).send().await.unwrap();
    assert_eq!(none.status(), 401);
    let wrong = http.post(&url).bearer_auth("x".repeat(ADMIN.len())).body(body.clone()).send().await.unwrap();
    assert_eq!(wrong.status(), 401);
    let key = vitral::apikeys::create(server.pool(), "not-admin-codegen").await.unwrap();
    let server_key = http.post(&url).bearer_auth(&key.plaintext).body(body.clone()).send().await.unwrap();
    assert_eq!(server_key.status(), 401);
    for (name, value) in [("origin", "https://app.example.com"), ("sec-fetch-mode", "cors")] {
        let browser = http
            .post(&url)
            .bearer_auth(ADMIN)
            .header(name, value)
            .body(body.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(browser.status(), 403, "{name}");
    }
    let bad_json = http.post(&url).bearer_auth(ADMIN).body("{\"code\": 1}").send().await.unwrap();
    assert_eq!(bad_json.status(), 400);

    assert!(stored_bundles(&server).await.is_empty());
    assert_eq!(functions(&server).await["functions"], json!([]));
    server.shutdown().await;
}
