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

/// The value of `DEPLOY_TEST_PRESENT`, the variable a test component requires. Never returned by
/// `GET /admin/components`.
const PRESENT_VALUE: &str = "deploy-test-secret-value-7c1f";

/// Once, before any engine: process variables are shared by the whole binary.
fn init() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        std::env::set_var("VITRAL_ADMIN_TOKEN", ADMIN);
        std::env::set_var("VITRAL_ENV_DEPLOY_TEST_PRESENT", PRESENT_VALUE);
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
async fn a_stored_units_list_that_no_longer_parses_boots_empty_and_says_why() {
    init();
    let dir = TempDir::new("stored-component");
    let server = TestServer::start_push(&dir.0, false).await.unwrap();
    // A list this engine does not accept (a reserved component name, without a manifest).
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
    assert!(message.contains("did not load at boot") && message.contains("reserved"), "{status}");
    assert_eq!(status["sha256"], app_sha(""));
    assert!(engine.live_components().is_empty());
    engine.request_shutdown();
    engine.pool().close().await;
    server.shutdown().await;
}

#[tokio::test]
async fn the_old_body_and_malformed_units_are_rejected_and_change_nothing() {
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
        // A reserved component name, alone or next to the app; two app units; a manifest on the
        // app; a component without a manifest. Never evaluated or stored.
        (json!({ "units": [{ "name": "auth", "js": v2, "manifest": {} }] }), "bad_request"),
        (
            json!({ "units": [{ "name": "app", "js": v2 }, { "name": "auth", "js": v2, "manifest": {} }] }),
            "bad_request",
        ),
        (
            json!({ "units": [{ "name": "app", "js": v2 }, { "name": "app", "js": v2 }] }),
            "bad_request",
        ),
        (json!({ "units": [{ "name": "app", "js": v2, "manifest": orgs_manifest() }] }), "bad_request"),
        (
            json!({ "units": [{ "name": "app", "js": v2 }, { "name": "orgs", "js": ORGS_JS }] }),
            "invalid_manifest",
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
    let (_, component) =
        post_admin(&server, "deploy", &json!({ "units": [{ "name": "app", "js": v2 }, { "name": "orgs", "js": "" }] }))
            .await;
    assert!(component["error"].as_str().unwrap().contains("needs its \"manifest\""), "{component}");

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
    // `SCENES_DIR` is the app unit alone: no components, the capabilities still listed.
    let (listed, _) = components(&server).await;
    assert_eq!(listed, json!({ "components": [], "capabilities": ["components-v1"] }));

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
    let components = http.get(format!("{base}/admin/components")).send().await.unwrap();
    assert_eq!(components.status(), 401);
    let components = http
        .get(format!("{base}/admin/components"))
        .bearer_auth(&key.plaintext)
        .send()
        .await
        .unwrap();
    assert_eq!(components.status(), 401, "a server key is not an admin token");
    let data_key = vitral::adminkeys::create(server.pool(), "data-reader", "data:read").await.unwrap();
    let components = http
        .get(format!("{base}/admin/components"))
        .bearer_auth(&data_key.plaintext)
        .send()
        .await
        .unwrap();
    assert_eq!(components.status(), 401, "a data-browser key is not an admin token");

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

// Components: a component unit next to the app, the load-time rules, and restart.

/// A small library-mode component: its own table and index, the shared `members` table, a legacy
/// function name, a route, a cron, and a file-level `const` that the app declares too (each unit
/// is evaluated in its own block, so the two do not collide).
const ORGS_JS: &str = r#"
const LABEL = "orgs";
defineTable("orgs", { slug: v.string() });
defineTable("members", { userId: v.string(), role: v.string() });
index("orgs", "by_slug", ["slug"]);

mutation("orgs:create", {
  access: { public: "deploy test fixture, open on purpose" },
  args: { slug: v.string() },
  handler: async (ctx, args) => {
    await ctx.db.insert("orgs", { id: ctx.newId(), tenantId: "t", slug: args.slug });
    return LABEL;
  },
});

query("memberCount", {
  access: { public: "deploy test fixture, open on purpose" },
  args: {},
  handler: async (ctx) => (await ctx.db.query("members").where({ tenantId: "t" }).collect()).length,
});

internalMutation("orgs:sweep", { args: {}, handler: async () => null });
cronJobs().interval("orgs.sweep", { hours: 1 }, "orgs:sweep", {});

httpAction({
  path: "/orgs/ping",
  method: "GET",
  access: { public: "deploy test fixture, open on purpose" },
  handler: async () => ({ status: 200, body: LABEL }),
});
"#;

/// A public declaration's `access`, for the scripts the rule cases build.
const PUBLIC: &str = r#"access: { public: "deploy test fixture, open on purpose" }"#;

fn orgs_manifest() -> Value {
    json!({
        "name": "orgs",
        "package": "@vitral-dev/orgs",
        "version": "1.0.0",
        "schemaVersion": 1,
        "mode": "library",
        "engine": { "requires": ["components-v1"] },
        "env": [
            { "name": "DEPLOY_TEST_PRESENT", "required": true, "secret": true },
            { "pattern": "ORGS_*_URL" }
        ],
        "exports": ["orgs:sweep"],
        "hooks": [{
            "name": "sendInvitation",
            "kind": "internalAction",
            "args": { "tenantId": "string", "email": "string", "resend": "boolean?" }
        }],
        "conflicts": ["members"],
        "tables": { "members": "shared" },
        "legacyNames": ["memberCount"]
    })
}

/// The app next to the component: the notes app plus its own `LABEL` and the function the
/// component's `sendInvitation` hook is bound to (`orgs_options`).
fn app_with_label() -> String {
    let label = r#"
const LABEL = "app";
query("appLabel", {
  access: { public: "deploy test fixture, open on purpose" },
  args: {},
  handler: async () => LABEL,
});

internalAction("mail:sendInvitation", {
  args: { tenantId: v.string(), email: v.string(), resend: v.optional(v.boolean()) },
  handler: async () => null,
});
"#;
    format!("{NOTES_V1}\n{label}")
}

fn unit(name: &str, js: &str, manifest: Value) -> Value {
    json!({ "name": name, "js": js, "manifest": manifest })
}

/// The install options of the orgs unit: its hook bound to the app's function.
fn orgs_options() -> Value {
    json!({ "hooks": { "sendInvitation": "mail:sendInvitation" } })
}

/// `{"units": [orgs, app]}` with the given component script, manifest, options and app script.
fn with_orgs_options(orgs_js: &str, manifest: Value, options: Value, app_js: &str) -> Value {
    let mut orgs = unit("orgs", orgs_js, manifest);
    orgs["options"] = options;
    json!({ "units": [orgs, { "name": "app", "js": app_js }] })
}

/// `{"units": [orgs, app]}` with the given component script, manifest and app script, and the
/// hook bound (`orgs_options`).
fn with_orgs(orgs_js: &str, manifest: Value, app_js: &str) -> Value {
    with_orgs_options(orgs_js, manifest, orgs_options(), app_js)
}

fn component_body() -> Value {
    with_orgs(ORGS_JS, orgs_manifest(), &app_with_label())
}

fn units_sha(body: &Value) -> String {
    Units::parse(&body["units"]).unwrap().sha256()
}

async fn components(server: &TestServer) -> (Value, String) {
    let res = reqwest::Client::new()
        .get(format!("{}/admin/components", http_base(server)))
        .bearer_auth(ADMIN)
        .send()
        .await
        .unwrap();
    assert_eq!(res.headers().get("cache-control").unwrap(), "no-store");
    let (status, body) = read_json(res).await;
    assert_eq!(status, 200, "{body}");
    let text = body.to_string();
    (body, text)
}

fn unit_of(listed: &Value, name: &str) -> String {
    let found = listed["functions"].as_array().unwrap().iter().find(|f| f["name"] == name);
    let found = found.unwrap_or_else(|| panic!("{name} not listed: {listed}"));
    found["unit"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn a_component_deploys_next_to_the_app_and_every_declaration_has_its_unit() {
    init();
    let dir = TempDir::new("component");
    let server = TestServer::start_push(&dir.0, false).await.unwrap();

    let body = component_body();
    let (status, applied) = post_admin(&server, "deploy", &body).await;
    assert_eq!(status, 200, "{applied}");
    assert_eq!(applied["sha256"], units_sha(&body));
    let listed = functions(&server).await;
    assert_eq!(listed["sha256"], units_sha(&body));
    for (name, owner) in [
        ("orgs:create", "orgs"),
        ("memberCount", "orgs"),
        ("orgs:sweep", "orgs"),
        ("http:GET /orgs/ping", "orgs"),
        ("addNote", "app"),
        ("listNotes", "app"),
        ("appLabel", "app"),
    ] {
        assert_eq!(unit_of(&applied, name), owner, "{name}");
        assert_eq!(unit_of(&listed, name), owner, "{name}");
    }
    // Codegen still walks the whole registry: the component's public functions are typed too.
    assert!(listed["api"].as_str().unwrap().contains("\"orgs:create\""), "{listed}");

    // Both units run, and each sees its own `LABEL`.
    let ws = WsClient::connect(&server.url).await.unwrap();
    let m = ws.mutate("m", "orgs:create", json!({ "slug": "acme" })).await.unwrap();
    assert_eq!(m["type"], "mutation_ok", "{m}");
    assert_eq!(m["result"], "orgs");
    let label = ws.subscribe("s", "appLabel", json!({})).await.unwrap();
    assert_eq!(label["result"], "app", "{label}");
    let ping = reqwest::get(format!("{}/http/orgs/ping", http_base(&server))).await.unwrap();
    assert_eq!(ping.status(), 200);
    assert_eq!(ping.text().await.unwrap(), "orgs");

    // `GET /admin/components`: the manifest, which variables are set (never their values), the
    // engine capabilities, and when the component was installed.
    let (listed, text) = components(&server).await;
    assert!(!text.contains(PRESENT_VALUE), "a variable value leaked: {text}");
    assert_eq!(listed["capabilities"], json!(["components-v1"]));
    assert_eq!(listed["components"].as_array().unwrap().len(), 1, "{listed}");
    let orgs = &listed["components"][0];
    assert_eq!(orgs["name"], "orgs");
    assert_eq!(orgs["package"], "@vitral-dev/orgs");
    assert_eq!(orgs["version"], "1.0.0");
    assert_eq!(orgs["schemaVersion"], 1);
    assert_eq!(orgs["mode"], "library");
    assert_eq!(orgs["engineRequires"], json!(["components-v1"]));
    assert_eq!(
        orgs["env"],
        json!([
            { "name": "DEPLOY_TEST_PRESENT", "required": true, "secret": true, "set": true },
            { "pattern": "ORGS_*_URL", "required": false, "secret": false, "set": false }
        ])
    );
    assert_eq!(orgs["exports"], json!(["orgs:sweep"]));
    assert_eq!(orgs["conflicts"], json!(["members"]));
    assert_eq!(orgs["tables"], json!({ "members": "shared" }));
    assert_eq!(orgs["legacyNames"], json!(["memberCount"]));
    // Each declared hook with the app function the unit's options bind it to, and the options.
    assert_eq!(
        orgs["hooks"],
        json!([{
            "name": "sendInvitation", "kind": "internalAction", "optional": false,
            "args": { "tenantId": "string", "email": "string", "resend": "boolean?" },
            "target": "mail:sendInvitation"
        }])
    );
    assert_eq!(orgs["options"], orgs_options());
    assert_eq!(unit_of(&functions(&server).await, "mail:sendInvitation"), "app");
    let installed = orgs["installedAt"].as_str().unwrap().to_string();
    assert_eq!(orgs["updatedAt"], orgs["installedAt"]);

    // The stored artifact is the units list as sent, manifest included.
    let units: Value = sqlx::query_scalar("SELECT units FROM scene_bundles ORDER BY id DESC LIMIT 1")
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(units, body["units"]);

    // A new version keeps the install time and moves the update time; leaving the bundle removes it.
    let mut bumped = orgs_manifest();
    bumped["version"] = json!("1.1.0");
    let (status, out) = post_admin(&server, "deploy", &with_orgs(ORGS_JS, bumped, &app_with_label())).await;
    assert_eq!(status, 200, "{out}");
    let (listed, _) = components(&server).await;
    assert_eq!(listed["components"][0]["version"], "1.1.0");
    assert_eq!(listed["components"][0]["installedAt"], installed.as_str());
    assert_ne!(listed["components"][0]["updatedAt"], installed.as_str());
    let (status, out) = deploy(&server, NOTES_V1).await;
    assert_eq!(status, 200, "{out}");
    let (listed, _) = components(&server).await;
    assert_eq!(listed["components"], json!([]));
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM components").fetch_one(server.pool()).await.unwrap();
    assert_eq!(rows, 0);
    assert!(names(&functions(&server).await).iter().all(|n| !n.starts_with("orgs:")));
    server.shutdown().await;
}

#[tokio::test]
async fn an_optional_hook_left_unbound_deploys_and_lists_a_null_target() {
    init();
    let dir = TempDir::new("optional-hook");
    let server = TestServer::start_push(&dir.0, false).await.unwrap();

    // The required hook is bound (`orgs_options`); the optional one is not mentioned.
    let mut manifest = orgs_manifest();
    manifest["hooks"].as_array_mut().unwrap().push(json!({
        "name": "onMemberJoined", "kind": "internalMutation", "optional": true,
        "args": { "tenantId": "string" }
    }));
    let body = with_orgs(ORGS_JS, manifest.clone(), &app_with_label());
    let (status, applied) = post_admin(&server, "deploy", &body).await;
    assert_eq!(status, 200, "{applied}");
    let (listed, _) = components(&server).await;
    let orgs = &listed["components"][0];
    assert_eq!(
        orgs["hooks"],
        json!([
            { "name": "sendInvitation", "kind": "internalAction", "optional": false,
              "args": { "tenantId": "string", "email": "string", "resend": "boolean?" },
              "target": "mail:sendInvitation" },
            { "name": "onMemberJoined", "kind": "internalMutation", "optional": true,
              "args": { "tenantId": "string" }, "target": null }
        ]),
        "{listed}"
    );
    assert_eq!(orgs["options"], orgs_options());

    // `options.hooks: null` binds nothing, like an absent `hooks`: with only the optional hook
    // declared, the deploy passes and the hook is listed unbound, the options as sent.
    manifest["hooks"] = json!([{ "name": "onMemberJoined", "kind": "internalMutation", "optional": true }]);
    let options = json!({ "hooks": null });
    let body = with_orgs_options(ORGS_JS, manifest, options.clone(), &app_with_label());
    let (status, applied) = post_admin(&server, "deploy", &body).await;
    assert_eq!(status, 200, "{applied}");
    let (listed, _) = components(&server).await;
    let orgs = &listed["components"][0];
    assert_eq!(orgs["hooks"][0]["target"], Value::Null, "{listed}");
    assert_eq!(orgs["options"], options);
    server.shutdown().await;
}

/// One rejected request: what it is, the body, the expected `code` and texts of the error.
struct Case {
    label: &'static str,
    body: Value,
    code: &'static str,
    needles: Vec<&'static str>,
}

fn rule_cases() -> Vec<Case> {
    let app = app_with_label();
    let manifest_with = |key: &str, value: Value| {
        let mut m = orgs_manifest();
        m[key] = value;
        m
    };
    let members_manifest =
        json!({ "name": "members", "package": "@vitral-dev/members", "version": "1.0.0", "mode": "library" });
    let extra_query = format!("{ORGS_JS}\nquery(\"listOrgs\", {{ {PUBLIC}, args: {{}}, handler: async () => 1 }});");
    let extra_route =
        format!("{ORGS_JS}\nhttpAction({{ path: \"/hooks/x\", method: \"POST\", {PUBLIC}, handler: async () => null }});");
    let app_twin =
        format!("{app}\nmutation(\"orgs:create\", {{ {PUBLIC}, args: {{ slug: v.string() }}, handler: async () => null }});");
    let app_inside = format!(
        "{app}\ninternalAction(\"orgs:sendInvitation\", {{ args: {{}}, handler: async () => null }});\ndefineTable(\"orgs_extra\", {{}});"
    );
    // An index on the component's table and a route under /http/orgs/, both new.
    let app_inside_index_route = format!(
        "{app}\nindex(\"orgs\", \"by_owner\", [\"owner\"]);\nhttpAction({{ path: \"/orgs/extra\", method: \"POST\", {PUBLIC}, handler: async () => null }});"
    );
    // The same index and route the component already declares (`ORGS_JS`).
    let app_twin_index_route = format!(
        "{app}\nindex(\"orgs\", \"by_slug\", [\"slug\"]);\nhttpAction({{ path: \"/orgs/ping\", method: \"GET\", {PUBLIC}, handler: async () => null }});"
    );
    vec![
        Case {
            label: "component function outside its namespace",
            body: with_orgs(&extra_query, orgs_manifest(), &app),
            code: "component_load_error",
            needles: vec!["unit \"orgs\": function \"listOrgs\" is outside its namespace", "\"orgs:<name>\""],
        },
        Case {
            label: "component table outside its namespace",
            body: with_orgs(&format!("{ORGS_JS}\ndefineTable(\"teams\", {{}});"), orgs_manifest(), &app),
            code: "component_load_error",
            needles: vec!["unit \"orgs\": table \"teams\" is outside its namespace"],
        },
        Case {
            label: "component route outside /http/orgs/",
            body: with_orgs(&extra_route, orgs_manifest(), &app),
            code: "component_load_error",
            needles: vec!["unit \"orgs\": route POST /http/hooks/x is outside its namespace", "/http/orgs/"],
        },
        Case {
            label: "component cron without the dot prefix",
            body: with_orgs(
                &format!("{ORGS_JS}\ncronJobs().interval(\"sweep\", {{ hours: 2 }}, \"orgs:sweep\", {{}});"),
                orgs_manifest(),
                &app,
            ),
            code: "component_load_error",
            needles: vec!["unit \"orgs\": cron \"sweep\" is outside its namespace", "\"orgs.<name>\""],
        },
        Case {
            label: "the same function in two units",
            body: with_orgs(ORGS_JS, orgs_manifest(), &app_twin),
            code: "component_load_error",
            needles: vec!["function \"orgs:create\" is declared by unit \"orgs\" and by unit \"app\""],
        },
        Case {
            label: "the app inside the component's namespace",
            body: with_orgs(ORGS_JS, orgs_manifest(), &app_inside),
            code: "component_load_error",
            needles: vec![
                "unit \"app\": function \"orgs:sendInvitation\" is inside the namespace of component \"orgs\"",
                "unit \"app\": table \"orgs_extra\" is inside the namespace of component \"orgs\"",
            ],
        },
        Case {
            label: "the app's index and route inside the component's namespace",
            body: with_orgs(ORGS_JS, orgs_manifest(), &app_inside_index_route),
            code: "component_load_error",
            needles: vec![
                "unit \"app\": index \"by_owner\" on table \"orgs\" is inside the namespace of component \"orgs\"",
                "unit \"app\": route POST /http/orgs/extra is inside the namespace of component \"orgs\"",
            ],
        },
        Case {
            label: "the same index and route in two units",
            body: with_orgs(ORGS_JS, orgs_manifest(), &app_twin_index_route),
            code: "component_load_error",
            needles: vec![
                "index \"by_slug\" on table \"orgs\" is declared by unit \"orgs\" and by unit \"app\"",
                "route GET /http/orgs/ping is declared by unit \"orgs\" and by unit \"app\"",
            ],
        },
        Case {
            label: "conflicting components installed together",
            body: json!({ "units": [
                unit("orgs", ORGS_JS, orgs_manifest()),
                unit("members", "", members_manifest),
                { "name": "app", "js": app },
            ] }),
            code: "component_load_error",
            needles: vec!["unit \"orgs\": conflicts with component \"members\""],
        },
        Case {
            label: "a required variable is missing",
            body: with_orgs(
                ORGS_JS,
                manifest_with("env", json!([{ "name": "DEPLOY_TEST_MISSING", "required": true }])),
                &app,
            ),
            code: "component_load_error",
            needles: vec!["unit \"orgs\": required environment variable DEPLOY_TEST_MISSING is not set"],
        },
        Case {
            label: "a hook that is not bound",
            body: with_orgs_options(ORGS_JS, orgs_manifest(), json!({}), &app),
            code: "component_load_error",
            needles: vec![
                "unit \"orgs\": hook \"sendInvitation\" is not bound: set options.hooks.sendInvitation to a function of the app, an internalAction",
            ],
        },
        Case {
            label: "options.hooks null leaves a required hook unbound",
            body: with_orgs_options(ORGS_JS, orgs_manifest(), json!({ "hooks": null }), &app),
            code: "component_load_error",
            needles: vec!["unit \"orgs\": hook \"sendInvitation\" is not bound"],
        },
        Case {
            label: "a hook bound to a function the app does not declare",
            body: with_orgs_options(ORGS_JS, orgs_manifest(), json!({ "hooks": { "sendInvitation": "mail:missing" } }), &app),
            code: "component_load_error",
            needles: vec!["hook \"sendInvitation\" is bound to \"mail:missing\", which the app does not declare"],
        },
        Case {
            label: "a hook bound to a function of the wrong kind",
            body: with_orgs_options(
                ORGS_JS,
                orgs_manifest(),
                json!({ "hooks": { "sendInvitation": "mail:queue" } }),
                &format!("{app}\ninternalMutation(\"mail:queue\", {{ args: {{ tenantId: v.string(), email: v.string() }}, handler: async () => null }});"),
            ),
            code: "component_load_error",
            needles: vec!["is bound to \"mail:queue\", which is declared as internalMutation; the hook needs an internalAction"],
        },
        Case {
            label: "a hook bound inside the component's own namespace",
            body: with_orgs_options(ORGS_JS, orgs_manifest(), json!({ "hooks": { "sendInvitation": "orgs:sweep" } }), &app),
            code: "component_load_error",
            needles: vec!["is bound to \"orgs:sweep\", which is inside its own namespace"],
        },
        Case {
            label: "a hook whose target does not accept what it sends",
            body: with_orgs_options(
                ORGS_JS,
                orgs_manifest(),
                json!({ "hooks": { "sendInvitation": "mail:narrow" } }),
                &format!("{app}\ninternalAction(\"mail:narrow\", {{ args: {{ email: v.string(), resend: v.boolean() }}, handler: async () => null }});"),
            ),
            code: "component_load_error",
            needles: vec![
                "is bound to \"mail:narrow\", whose args do not accept what the hook sends",
                "it has no argument \"tenantId\"",
                "\"resend\" may be absent or null (boolean?) but it requires it",
            ],
        },
        Case {
            label: "options bind a hook the manifest does not declare",
            body: with_orgs_options(
                ORGS_JS,
                orgs_manifest(),
                json!({ "hooks": { "sendInvitation": "mail:sendInvitation", "sendInvite": "mail:sendInvitation" } }),
                &app,
            ),
            code: "component_load_error",
            needles: vec!["unit \"orgs\": options.hooks.sendInvite binds a hook its manifest does not declare (declared: sendInvitation)"],
        },
        Case {
            label: "an engine capability this engine does not announce",
            body: with_orgs(
                ORGS_JS,
                manifest_with("engine", json!({ "requires": ["components-v1", "protected-tables"] })),
                &app,
            ),
            code: "component_load_error",
            needles: vec!["unit \"orgs\": requires engine capability \"protected-tables\""],
        },
        Case {
            label: "a bad manifest",
            body: with_orgs(ORGS_JS, manifest_with("mode", json!("sandbox")), &app),
            code: "invalid_manifest",
            needles: vec!["unit \"orgs\": manifest: mode must be"],
        },
        Case {
            label: "two app units",
            body: json!({ "units": [
                unit("orgs", ORGS_JS, orgs_manifest()),
                { "name": "app", "js": app },
                { "name": "app", "js": app },
            ] }),
            code: "bad_request",
            needles: vec!["second unit named \"app\""],
        },
        Case {
            label: "the list-of-names hooks form",
            body: with_orgs(ORGS_JS, manifest_with("hooks", json!(["sendInvitation"])), &app),
            code: "invalid_manifest",
            needles: vec!["unit \"orgs\": manifest: hooks[0] is a bare name: the list-of-names form is not accepted"],
        },
        Case {
            label: "an internalQuery hook",
            body: with_orgs(
                ORGS_JS,
                manifest_with("hooks", json!([{ "name": "sendInvitation", "kind": "internalQuery" }])),
                &app,
            ),
            code: "invalid_manifest",
            needles: vec![
                "unit \"orgs\": manifest: hooks[0].kind \"internalQuery\" is not accepted: nothing can call an internal query yet",
            ],
        },
        Case {
            label: "options on the app unit",
            body: json!({ "units": [
                { "name": "orgs", "js": ORGS_JS, "manifest": orgs_manifest(), "options": orgs_options() },
                { "name": "app", "js": app, "options": orgs_options() },
            ] }),
            code: "bad_request",
            needles: vec!["the \"app\" unit has no options"],
        },
        Case {
            label: "options that are not an object",
            body: with_orgs_options(ORGS_JS, orgs_manifest(), json!(["mail:sendInvitation"]), &app),
            code: "bad_request",
            needles: vec!["units[0] (\"orgs\"): options must be a JSON object"],
        },
        Case {
            label: "a manifest on the app unit",
            body: json!({ "units": [
                unit("orgs", ORGS_JS, orgs_manifest()),
                { "name": "app", "js": app, "manifest": orgs_manifest() },
            ] }),
            code: "bad_request",
            needles: vec!["has no manifest"],
        },
    ]
}

#[tokio::test]
async fn component_rules_reject_the_whole_deploy_and_change_nothing() {
    init();
    let dir = TempDir::new("component-rules");
    let server = TestServer::start_push(&dir.0, false).await.unwrap();
    let good = component_body();
    let (status, body) = post_admin(&server, "deploy", &good).await;
    assert_eq!(status, 200, "{body}");
    let before = functions(&server).await;

    // The dry run applies the same rules; the deploy runs last so `lastError` is a deploy's.
    for route in ["codegen", "deploy"] {
        for case in rule_cases() {
            let (status, body) = post_admin(&server, route, &case.body).await;
            assert_eq!(status, 400, "{route} {}: {body}", case.label);
            assert_eq!(body["code"], case.code, "{route} {}: {body}", case.label);
            let message = body["error"].as_str().unwrap_or("");
            for needle in &case.needles {
                assert!(message.contains(needle), "{route} {}: {message} (expected {needle:?})", case.label);
            }
        }
    }

    // Nothing changed: the live hash, the registry, the stored bundles and the components.
    let after = functions(&server).await;
    assert_eq!(after["sha256"], units_sha(&good));
    assert_eq!(after["appliedAt"], before["appliedAt"]);
    assert_eq!(names(&after), names(&before));
    assert_eq!(after["api"], before["api"]);
    // A rejected component load counts as a failed deploy, like any load error; a rejected request
    // body (the last cases) does not.
    let message = after["lastError"]["message"].as_str().unwrap_or("");
    assert!(message.contains("protected-tables"), "{after}");
    assert_eq!(stored_bundles(&server).await, vec![units_sha(&good)]);
    let (listed, _) = components(&server).await;
    assert_eq!(listed["components"][0]["version"], "1.0.0");
    // The old code still serves.
    let ws = WsClient::connect(&server.url).await.unwrap();
    let m = ws.mutate("m", "orgs:create", json!({ "slug": "still" })).await.unwrap();
    assert_eq!(m["result"], "orgs", "{m}");
    server.shutdown().await;
}

#[tokio::test]
async fn a_restarted_push_engine_boots_the_stored_component_list() {
    init();
    let dir = TempDir::new("component-restart");
    let server = TestServer::start_push(&dir.0, false).await.unwrap();
    let body = component_body();
    let (status, out) = post_admin(&server, "deploy", &body).await;
    assert_eq!(status, 200, "{out}");
    server.engine.request_shutdown();

    let engine = server
        .boot_again(&dir.0, vitral::access::Mode::Enforce, ScenesSource::Push)
        .await
        .unwrap();
    for (name, expected) in [("appLabel", json!("app")), ("memberCount", json!(0))] {
        let out = engine
            .query(name, &json!({}), &Principal::Server(None))
            .await
            .map_err(|err| err.into_message())
            .unwrap();
        assert_eq!(out.result, expected, "{name}");
    }
    let registry = engine.registry_snapshot();
    assert_eq!(registry.func_unit("orgs:create"), "orgs");
    assert_eq!(registry.func_unit("listNotes"), "app");
    let status = engine.deploy_status();
    assert_eq!(status["sha256"], units_sha(&body));
    assert!(status["appliedAt"].is_string(), "{status}");
    assert!(status["lastError"].is_null(), "{status}");
    let live = engine.live_components();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].manifest.name, "orgs");
    assert_eq!(live[0].options, Some(orgs_options()));
    engine.request_shutdown();
    engine.pool().close().await;
    server.shutdown().await;
}

// ---- "use node" modules ----

/// What a bundled `"use node"` file exports: `args`, `returns` and `access` are the declarations
/// the engine reads from the worker.
const NODE_MODULE: &str = r#"
export const greet = {
  args: { tenantId: { t: "string" }, name: { t: "string" } },
  access: "server",
  returns: { t: "object", fields: { greeting: { t: "string" } } },
  handler: async (ctx, args) => ({ greeting: `hello ${args.name}` }),
};
export const badReturn = {
  args: {},
  access: "project",
  returns: { t: "object", fields: { n: { t: "number" } } },
  handler: async () => ({ n: "not a number" }),
};
export const notAnAction = 42;
"#;

fn node_body(module: &str) -> Value {
    json!({ "units": [{ "name": "app", "js": NOTES_V1, "node": { "js": module } }] })
}

/// A spawn-unsafe runtime, or `None` (and a note) where `node` is not on `PATH`.
fn node_runtime() -> Option<vitral::node::runtime::NodeRuntime> {
    use vitral::node::config::{Egress, Mode, NodeConfig};
    if vitral::node::resolve::resolve_node_from_env(None).is_err() {
        eprintln!("skipping: `node` is not on PATH");
        return None;
    }
    Some(vitral::node::runtime::NodeRuntime::from_config(&NodeConfig {
        mode: Mode::SpawnUnsafe,
        workers: 2,
        egress: Egress::Guarded,
        node_bin: None,
    }))
}

#[tokio::test]
async fn a_node_module_is_refused_when_node_is_off() {
    init();
    let dir = TempDir::new("node-off");
    let server = TestServer::start_push(&dir.0, false).await.unwrap();
    let (status, out) = post_admin(&server, "deploy", &node_body(NODE_MODULE)).await;
    assert_eq!(status, 409, "{out}");
    assert_eq!(out["code"], "node_runtime_unavailable", "{out}");
    assert!(out["error"].as_str().unwrap().contains("VITRAL_NODE"), "{out}");
    // Nothing changed: no bundle, no functions, no stored module.
    assert!(stored_bundles(&server).await.is_empty());
    assert!(names(&functions(&server).await).is_empty());
    let modules: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM node_artifacts")
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(modules, 0);
    // The dry run is refused the same way, and a deploy without a module is not affected.
    let (status, out) = post_admin(&server, "codegen", &node_body(NODE_MODULE)).await;
    assert_eq!((status, out["code"].as_str()), (409, Some("node_runtime_unavailable")), "{out}");
    let (status, out) = deploy(&server, NOTES_V1).await;
    assert_eq!(status, 200, "{out}");
    server.shutdown().await;
}

#[tokio::test]
async fn node_actions_are_registered_gated_run_and_kept_across_a_restart_without_node() {
    init();
    let Some(node) = node_runtime() else { return };
    let dir = TempDir::new("node-actions");
    let server = TestServer::start_node(&dir.0, false, node).await.unwrap();
    let (status, out) = post_admin(&server, "deploy", &node_body(NODE_MODULE)).await;
    assert_eq!(status, 200, "{out}");

    // The exports of the module are registered as public actions of the Node runtime; what is not
    // an action is not.
    let listed = functions(&server).await;
    let mine = |name: &str| listed["functions"].as_array().unwrap().iter().find(|f| f["name"] == name).cloned();
    let greet = mine("greet").expect("greet is registered");
    assert_eq!(
        (greet["kind"].as_str(), greet["runtime"].as_str(), greet["visibility"].as_str(), greet["access"].as_str()),
        (Some("action"), Some("node"), Some("public"), Some("server"))
    );
    assert_eq!(mine("listNotes").unwrap()["runtime"], "strict");
    assert!(mine("notAnAction").is_none());
    // The module is stored once, by hash, and the bundle refers to it.
    let stored: Vec<String> =
        sqlx::query_scalar("SELECT sha256 FROM node_artifacts").fetch_all(server.pool()).await.unwrap();
    assert_eq!(stored, vec![sha256_hex(NODE_MODULE)]);

    let project = Principal::Server(None);
    let args = json!({ "tenantId": "A", "name": "Ada" });
    // The gate runs before the handler, on the Node tier too: its own tenant passes, another does not.
    let (out, _) = server.engine.action_logged("greet", &args, &Principal::Server(Some("A".into()))).await;
    assert_eq!(out.map_err(|e| e.into_message()).unwrap(), json!({ "greeting": "hello Ada" }));
    let (out, _) = server.engine.action_logged("greet", &args, &Principal::Server(Some("B".into()))).await;
    assert_eq!(out.map_err(|e| e.into_message()).unwrap_err(), "no access");
    // `returns` is checked on the result, and the arguments before anything runs.
    let (out, _) = server.engine.action_logged("badReturn", &json!({}), &project).await;
    assert!(out.map_err(|e| e.into_message()).unwrap_err().starts_with("returns"));
    let (out, _) = server.engine.action_logged("greet", &json!({ "tenantId": "A" }), &project).await;
    assert!(out.is_err());

    // A restart without Node (this process has no `VITRAL_NODE`) still boots the stored bundle and
    // registers the actions; a call says what is missing.
    server.engine.request_shutdown();
    let again = server.boot_again(&dir.0, vitral::access::Mode::Enforce, ScenesSource::Push).await.unwrap();
    assert_eq!(again.registry_snapshot().get("greet").map(|f| f.tier), Some(vitral::registry::Tier::Node));
    let (out, _) = again.action_logged("greet", &args, &project).await;
    let err = out.unwrap_err();
    assert!(err.is_engine());
    assert_eq!(err.message(), "node_runtime_unavailable");
    again.request_shutdown();
    again.pool().close().await;
    server.shutdown().await;
}

/// A scene with a `members` table (written by `seedMember`) and Node actions that need membership.
const MEMBERS_APP: &str = r#"
mutation("seedMember", {
  access: "project",
  args: { doc: v.any() },
  handler: async (ctx, args) => {
    await ctx.db.insert("members", args.doc);
    return null;
  },
});
"#;

const MEMBER_MODULE: &str = r#"
export const sendMail = {
  args: { tenantId: { t: "string" } },
  access: "member",
  handler: async () => "sent",
};
export const adminOnly = {
  args: { tenantId: { t: "string" } },
  access: { role: ["admin"] },
  handler: async () => "done",
};
"#;

#[tokio::test]
async fn a_node_action_with_member_access_admits_members_and_scoped_keys() {
    use vitral::auth::Identity;

    init();
    let Some(node) = node_runtime() else { return };
    let dir = TempDir::new("node-member");
    let server = TestServer::start_node(&dir.0, false, node).await.unwrap();
    let body = json!({ "units": [{ "name": "app", "js": MEMBERS_APP, "node": { "js": MEMBER_MODULE } }] });
    let (status, out) = post_admin(&server, "deploy", &body).await;
    assert_eq!(status, 200, "{out}");

    let project = Principal::Server(None);
    for (id, user, role) in [("A:ana", "ana", "member"), ("A:adm", "adm", "admin")] {
        let doc = json!({ "id": id, "tenantId": "A", "userId": format!("https://issuer.test|{user}"), "role": role });
        let (out, _) = server.engine.mutation_logged("seedMember", &json!({ "doc": doc }), &project, None).await;
        assert!(out.is_ok());
    }
    let user = |sub: &str| {
        Principal::User(Identity {
            value: json!({ "tokenIdentifier": format!("https://issuer.test|{sub}"), "subject": sub, "issuer": "https://issuer.test" }),
            exp: u64::MAX / 2,
            sid: None,
        })
    };
    let call = |name: &'static str, who: Principal, tenant: &'static str| {
        let engine = server.engine.clone();
        async move {
            let (out, _) = engine.action_logged(name, &json!({ "tenantId": tenant }), &who).await;
            out.map_err(|e| e.into_message())
        }
    };

    // A member of the tenant, the project key and a key scoped to the tenant pass; a user who is not
    // a member of it, and a key scoped elsewhere, do not.
    assert_eq!(call("sendMail", user("ana"), "A").await.unwrap(), json!("sent"));
    assert_eq!(call("sendMail", project.clone(), "A").await.unwrap(), json!("sent"));
    assert_eq!(call("sendMail", Principal::Server(Some("A".into())), "A").await.unwrap(), json!("sent"));
    assert_eq!(call("sendMail", user("eve"), "A").await.unwrap_err(), "no access to this tenant");
    assert_eq!(call("sendMail", user("ana"), "B").await.unwrap_err(), "no access to this tenant");
    assert_eq!(call("sendMail", Principal::Server(Some("B".into())), "A").await.unwrap_err(), "no access to this tenant");
    // With `role`, the role is checked, and a scoped key is not an admin.
    assert_eq!(call("adminOnly", user("adm"), "A").await.unwrap(), json!("done"));
    assert_eq!(call("adminOnly", user("ana"), "A").await.unwrap_err(), "no access to this tenant");
    assert_eq!(call("adminOnly", Principal::Server(Some("A".into())), "A").await.unwrap_err(), "no access to this tenant");
    assert_eq!(call("adminOnly", project, "A").await.unwrap(), json!("done"));
    server.shutdown().await;
}

#[tokio::test]
async fn a_scheduled_node_action_runs_once_and_a_failure_is_final() {
    init();
    let Some(node) = node_runtime() else { return };
    let dir = TempDir::new("node-job");
    let server = TestServer::start_node(&dir.0, false, node).await.unwrap();
    let module = r#"
export const boom = { args: {}, access: "project", handler: async () => { throw new Error("boom"); } };
export const fine = { args: {}, access: "project", handler: async () => 1 };
"#;
    let (status, out) = post_admin(&server, "deploy", &node_body(module)).await;
    assert_eq!(status, 200, "{out}");
    for (name, key) in [("boom", "job:boom"), ("fine", "job:fine")] {
        sqlx::query(
            "INSERT INTO jobs (id, name, args, idempotency_key, run_at, status, attempts) \
             VALUES ($3, $1, '{}'::jsonb, $2, now(), 'pending', 0)",
        )
        .bind(name)
        .bind(key)
        .bind(uuid::Uuid::new_v4())
        .execute(server.pool())
        .await
        .unwrap();
    }
    for _ in 0..2 {
        server.tick_job().await.unwrap();
    }
    let rows: Vec<(String, String, i32)> =
        sqlx::query_as("SELECT name, status, attempts FROM jobs ORDER BY name").fetch_all(server.pool()).await.unwrap();
    // The failing one is `failed` after one attempt, not queued again; nothing was journaled.
    assert_eq!(rows, vec![("boom".into(), "failed".into(), 1), ("fine".into(), "done".into(), 0)]);
    let steps: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM effects").fetch_one(server.pool()).await.unwrap();
    assert_eq!(steps, 0);
    server.shutdown().await;
}

#[tokio::test]
async fn a_node_module_that_does_not_load_or_clashes_is_refused_without_changes() {
    init();
    let Some(node) = node_runtime() else { return };
    let dir = TempDir::new("node-bad");
    let server = TestServer::start_node(&dir.0, false, node).await.unwrap();
    let (status, out) = post_admin(&server, "deploy", &node_body("export const = ;")).await;
    assert_eq!((status, out["code"].as_str()), (400, Some("invalid_bundle")), "{out}");
    // A name a scene already uses.
    let clash = r#"export const listNotes = { args: {}, access: "user", handler: async () => 1 };"#;
    let (status, out) = post_admin(&server, "deploy", &node_body(clash)).await;
    assert_eq!((status, out["code"].as_str()), (400, Some("invalid_bundle")), "{out}");
    assert!(out["error"].as_str().unwrap().contains("listNotes"), "{out}");
    assert!(stored_bundles(&server).await.is_empty());
    server.shutdown().await;
}

// ---- ctx of a "use node" action: runQuery, runMutation, runAction, auth ----

/// The scene side: members, a `things` table, a strict action and an internal one for Node to call.
const CTX_APP: &str = r#"
defineTable("things", { name: v.string() });

mutation("addThing", {
  access: "member",
  args: { tenantId: v.string(), name: v.string() },
  handler: async (ctx, args) => {
    await ctx.db.insert("things", { id: ctx.newId(), tenantId: args.tenantId, name: args.name });
    return args.name;
  },
});

query("listThings", {
  access: "member",
  args: { tenantId: v.string() },
  handler: async (ctx, args) => {
    const rows = await ctx.db.query("things").where({ tenantId: args.tenantId }).collect();
    return rows.map((row) => row.name).sort();
  },
});

internalQuery("countThings", {
  args: { tenantId: v.string() },
  handler: async (ctx, args) => (await ctx.db.query("things").where({ tenantId: args.tenantId }).collect()).length,
});

action("strictEcho", {
  access: "member",
  args: { tenantId: v.string(), text: v.string() },
  handler: async (ctx, args) => ({ echo: args.text, kind: ctx.auth.kind }),
});

internalAction("hiddenEcho", {
  args: { text: v.string() },
  handler: async (ctx, args) => `hidden ${args.text}`,
});
"#;

const CTX_MODULE: &str = r#"
const tenantArgs = { tenantId: { t: "string" } };

// A query, a mutation, the strict action, an internal query and an internal action, as the caller.
export const flow = {
  args: { tenantId: { t: "string" }, name: { t: "string" } },
  access: "member",
  handler: async (ctx, args) => {
    const added = await ctx.runMutation("addThing", { tenantId: args.tenantId, name: args.name });
    const listed = await ctx.runQuery("listThings", { tenantId: args.tenantId });
    const count = await ctx.runQuery("countThings", { tenantId: args.tenantId });
    const echoed = await ctx.runAction("strictEcho", { tenantId: args.tenantId, text: args.name });
    const hidden = await ctx.runAction("hiddenEcho", { text: args.name });
    const me = await ctx.auth.getUserIdentity();
    return { added, listed, count, echoed, hidden, kind: ctx.auth.kind, who: me && me.tokenIdentifier, server: ctx.auth.serverKey() };
  },
};

// The target's own gate decides, for the caller: tenant `other` is not the caller's.
export const peek = {
  args: { tenantId: { t: "string" }, other: { t: "string" } },
  access: "member",
  handler: async (ctx, args) => {
    const out = {};
    for (const [key, call] of [
      ["query", () => ctx.runQuery("listThings", { tenantId: args.other })],
      ["mutation", () => ctx.runMutation("addThing", { tenantId: args.other, name: "x" })],
      ["action", () => ctx.runAction("strictEcho", { tenantId: args.other, text: "x" })],
    ]) {
      try { out[key] = await call(); } catch (e) { out[key] = "error: " + e.message; }
    }
    return out;
  },
};

export const whoAmI = {
  args: {},
  access: "user",
  handler: async (ctx) => ({ kind: ctx.auth.kind, id: (await ctx.auth.getUserIdentity())?.tokenIdentifier ?? null }),
};

// A nested Node action goes through its own gate ("user": a key scoped to a tenant is not a user).
export const viaNested = {
  args: tenantArgs,
  access: "server",
  handler: async (ctx) => {
    try { return await ctx.runAction("whoAmI", {}); } catch (e) { return { error: e.message }; }
  },
};

// What the engine refuses arrives as a message.
export const misuse = {
  args: {},
  access: "project",
  handler: async (ctx) => {
    const out = {};
    for (const [key, call] of [
      ["missingQuery", () => ctx.runQuery("nope", {})],
      ["queryOfAMutation", () => ctx.runQuery("addThing", { tenantId: "A", name: "x" })],
      ["actionOfAQuery", () => ctx.runAction("listThings", { tenantId: "A" })],
      ["badArgs", () => ctx.runQuery("listThings", { tenantId: 7 })],
      ["missingAction", () => ctx.runAction("nope", {})],
    ]) {
      try { out[key] = await call(); } catch (e) { out[key] = e.message; }
    }
    return out;
  },
};

// Seen from a job: system, no identity, and the internal query is there.
export const jobFlow = {
  args: tenantArgs,
  access: "project",
  handler: async (ctx, args) => {
    if (ctx.auth.kind !== "system" || (await ctx.auth.getUserIdentity()) !== null) throw new Error("not system");
    const before = await ctx.runQuery("countThings", { tenantId: args.tenantId });
    await ctx.runMutation("addThing", { tenantId: args.tenantId, name: "from-job" });
    return before;
  },
};

export const deep = {
  args: { n: { t: "number" } },
  access: "project",
  handler: (ctx, args) => ctx.runAction("deep", { n: args.n + 1 }),
};
"#;

/// `node_runtime` with `workers` worker processes.
fn node_runtime_with(workers: usize) -> Option<vitral::node::runtime::NodeRuntime> {
    use vitral::node::config::{Egress, Mode, NodeConfig};
    if vitral::node::resolve::resolve_node_from_env(None).is_err() {
        eprintln!("skipping: `node` is not on PATH");
        return None;
    }
    Some(vitral::node::runtime::NodeRuntime::from_config(
        &NodeConfig {
            mode: Mode::SpawnUnsafe,
            workers,
            egress: Egress::Guarded,
            node_bin: None,
        },
    ))
}

fn ctx_body() -> Value {
    json!({ "units": [{ "name": "app", "js": format!("{MEMBERS_APP}\n{CTX_APP}"), "node": { "js": CTX_MODULE } }] })
}

fn issuer_user(sub: &str) -> Principal {
    use vitral::auth::Identity;
    Principal::User(Identity {
        value: json!({ "tokenIdentifier": format!("https://issuer.test|{sub}"), "subject": sub, "issuer": "https://issuer.test" }),
        exp: u64::MAX / 2,
        sid: None,
    })
}

#[tokio::test]
async fn a_node_action_reaches_queries_mutations_actions_and_auth_as_its_caller() {
    init();
    // A client's call may hold half of the workers, nested calls included: its own call and the
    // nested Node action of `viaNested`.
    let Some(node) = node_runtime_with(4) else {
        return;
    };
    let dir = TempDir::new("node-ctx");
    let server = TestServer::start_node(&dir.0, false, node).await.unwrap();
    let (status, out) = post_admin(&server, "deploy", &ctx_body()).await;
    assert_eq!(status, 200, "{out}");

    let project = Principal::Server(None);
    let doc = json!({ "id": "A:ana", "tenantId": "A", "userId": "https://issuer.test|ana", "role": "member" });
    let (out, _) = server
        .engine
        .mutation_logged("seedMember", &json!({ "doc": doc }), &project, None)
        .await;
    assert!(out.is_ok());
    let call = |name: &'static str, who: Principal, args: Value| {
        let engine = server.engine.clone();
        async move {
            let (out, _) = engine.action_logged(name, &args, &who).await;
            out.map_err(|e| e.into_message())
        }
    };
    let ana = || issuer_user("ana");

    // A member: the mutation, the query, an internal query, the strict action, an internal action
    // and `ctx.auth` all see ana.
    let out = call("flow", ana(), json!({ "tenantId": "A", "name": "pen" }))
        .await
        .unwrap();
    assert_eq!(
        out,
        json!({
            "added": "pen",
            "listed": ["pen"],
            "count": 1,
            "echoed": { "echo": "pen", "kind": "user" },
            "hidden": "hidden pen",
            "kind": "user",
            "who": "https://issuer.test|ana",
            "server": null,
        })
    );
    // The same action as a key scoped to the tenant: a server, not a user.
    let out = call(
        "flow",
        Principal::Server(Some("A".into())),
        json!({ "tenantId": "A", "name": "ink" }),
    )
    .await
    .unwrap();
    assert_eq!(out["listed"], json!(["ink", "pen"]));
    assert_eq!(
        (&out["kind"], &out["who"], &out["server"]),
        (&json!("server"), &Value::Null, &json!({ "tenantId": "A" }))
    );
    assert_eq!(out["echoed"]["kind"], "server");
    // The project-wide key.
    let out = call(
        "flow",
        project.clone(),
        json!({ "tenantId": "A", "name": "cap" }),
    )
    .await
    .unwrap();
    assert_eq!(out["server"], json!({ "tenantId": null }));
    // A user who is not a member never gets the handler, so nothing was added for them.
    let err = call(
        "flow",
        issuer_user("eve"),
        json!({ "tenantId": "A", "name": "stolen" }),
    )
    .await
    .unwrap_err();
    assert_eq!(err, "no access to this tenant");
    let (listed, _) = server
        .engine
        .query_logged("listThings", &json!({ "tenantId": "A" }), &project)
        .await;
    assert_eq!(
        listed.map_err(|e| e.into_message()).unwrap().result,
        json!(["cap", "ink", "pen"])
    );

    // The gate of each target runs for the caller: tenant B is not ana's, and not the A key's.
    for who in [ana(), Principal::Server(Some("A".into()))] {
        let out = call("peek", who, json!({ "tenantId": "A", "other": "B" }))
            .await
            .unwrap();
        assert_eq!(
            out,
            json!({
                "query": "error: no access to this tenant",
                "mutation": "error: no access to this tenant",
                "action": "error: no access to this tenant",
            })
        );
    }
    // ... and the project key is allowed in B.
    let out = call(
        "peek",
        project.clone(),
        json!({ "tenantId": "A", "other": "B" }),
    )
    .await
    .unwrap();
    assert_eq!(out["query"], json!([]));
    assert_eq!(out["action"], json!({ "echo": "x", "kind": "server" }));

    // A nested Node action goes through its own gate: "user" admits the project key, not a scoped one.
    let out = call(
        "viaNested",
        Principal::Server(Some("A".into())),
        json!({ "tenantId": "A" }),
    )
    .await
    .unwrap();
    assert_eq!(out, json!({ "error": "no access" }));
    let out = call("viaNested", project.clone(), json!({ "tenantId": "A" }))
        .await
        .unwrap();
    assert_eq!(out, json!({ "kind": "server", "id": null }));
    assert_eq!(
        call("whoAmI", ana(), json!({})).await.unwrap(),
        json!({ "kind": "user", "id": "https://issuer.test|ana" })
    );

    // What the engine refuses comes back as a message for the handler to deal with.
    let out = call("misuse", project.clone(), json!({})).await.unwrap();
    assert_eq!(out["missingQuery"], "function not registered: nope");
    assert_eq!(out["missingAction"], "function not registered: nope");
    assert_eq!(out["queryOfAMutation"], "is not a query");
    assert_eq!(out["actionOfAQuery"], "it is not an action");
    assert!(
        out["badArgs"].as_str().unwrap().contains("tenantId"),
        "{out}"
    );
    // Internal functions do not exist for a client, only for an action.
    for name in ["countThings", "hiddenEcho"] {
        let err = call(
            name,
            project.clone(),
            json!({ "tenantId": "A", "text": "x" }),
        )
        .await
        .unwrap_err();
        assert_eq!(err, format!("function not registered: {name}"));
    }

    // A job runs the action as `system`: no identity, and the internal query and the mutation work.
    sqlx::query(
        "INSERT INTO jobs (id, name, args, idempotency_key, run_at, status, attempts) \
         VALUES ($1, 'jobFlow', '{\"tenantId\":\"A\"}'::jsonb, 'job:ctx', now(), 'pending', 0)",
    )
    .bind(uuid::Uuid::new_v4())
    .execute(server.pool())
    .await
    .unwrap();
    server.tick_job().await.unwrap();
    let status: String = sqlx::query_scalar("SELECT status FROM jobs WHERE name = 'jobFlow'")
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(status, "done");
    let (listed, _) = server
        .engine
        .query_logged("listThings", &json!({ "tenantId": "A" }), &project)
        .await;
    assert_eq!(
        listed.map_err(|e| e.into_message()).unwrap().result,
        json!(["cap", "from-job", "ink", "pen"])
    );
    server.shutdown().await;
}

#[tokio::test]
async fn nested_node_actions_stop_at_the_depth_limit_and_a_full_pool_is_server_busy() {
    init();
    let project = Principal::Server(None);
    // Workers for every level at once, and the client's half of them (workers / 2) is five, one for
    // each level: only the depth decides.
    let dir = TempDir::new("node-depth");
    let Some(node) = node_runtime_with(10) else {
        return;
    };
    let server = TestServer::start_node(&dir.0, false, node).await.unwrap();
    let (status, out) = post_admin(&server, "deploy", &ctx_body()).await;
    assert_eq!(status, 200, "{out}");
    let (out, _) = server
        .engine
        .action_logged("deep", &json!({ "n": 0 }), &project)
        .await;
    let err = out.unwrap_err();
    assert!(
        !err.is_engine(),
        "the chain is the action's error, not the engine's"
    );
    assert!(
        err.message().contains("levels deep at most"),
        "{}",
        err.message()
    );
    server.shutdown().await;

    // Two workers: a client may hold one, so the first nested call has no slot and does not wait
    // for one.
    let dir = TempDir::new("node-busy");
    let Some(node) = node_runtime_with(2) else {
        return;
    };
    let server = TestServer::start_node(&dir.0, false, node).await.unwrap();
    let (status, out) = post_admin(&server, "deploy", &ctx_body()).await;
    assert_eq!(status, 200, "{out}");
    let started = std::time::Instant::now();
    let (out, _) = server
        .engine
        .action_logged("deep", &json!({ "n": 0 }), &project)
        .await;
    let err = out.unwrap_err();
    assert_eq!(err.message(), "server busy");
    assert!(err.is_engine());
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "it must not wait for the 30 s limit"
    );
    server.shutdown().await;
}

/// `{ custom }` is accepted for a Node action, as for a strict one: the handler checks the caller.
#[tokio::test]
async fn a_node_action_with_custom_access_checks_the_caller_itself() {
    init();
    let Some(node) = node_runtime() else { return };
    let dir = TempDir::new("node-custom");
    let server = TestServer::start_node(&dir.0, false, node).await.unwrap();
    let module = r#"
export const mine = {
  args: {},
  access: { custom: "the handler checks the caller" },
  handler: async (ctx) => {
    const me = await ctx.auth.getUserIdentity();
    if (me === null) throw new Error("sign in first");
    return me.subject;
  },
};
"#;
    let (status, out) = post_admin(&server, "deploy", &node_body(module)).await;
    assert_eq!(status, 200, "{out}");
    let (out, _) = server
        .engine
        .action_logged("mine", &json!({}), &issuer_user("ana"))
        .await;
    assert_eq!(out.map_err(|e| e.into_message()).unwrap(), json!("ana"));
    let (out, _) = server
        .engine
        .action_logged("mine", &json!({}), &Principal::Server(None))
        .await;
    assert_eq!(
        out.map_err(|e| e.into_message()).unwrap_err(),
        "sign in first"
    );
    server.shutdown().await;
}
