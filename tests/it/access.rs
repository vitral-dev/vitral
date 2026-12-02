//! `access` on public functions (docs/operations/access.md):
//! load rules, the gate before the handler, the mode matrix, roles as tokens, and a scoped key
//! that is not admin.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use vitral::access::Mode;
use vitral::apikeys;
use vitral::harness::{self, TestServer, WsClient};

const APP: &str = include_str!("../fixtures/access/app.ts");
const AUTH: &str = include_str!("../fixtures/auth/auth.config.json");

static SEQ: AtomicUsize = AtomicUsize::new(0);

/// Temporary scene directory; removed on drop.
struct Dir(PathBuf);

impl Dir {
    fn new(files: &[(&str, &str)]) -> Self {
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!("vitral-access-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        for (name, text) in files {
            std::fs::write(path.join(name), text).unwrap();
        }
        std::fs::write(path.join("auth.config.json"), AUTH).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn token(sub: &str) -> String {
    let pem = include_bytes!("../fixtures/auth/test-key.pem");
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::ES256);
    header.kid = Some("k1".into());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let claims = json!({
        "iss": "https://issuer.test", "aud": "vitral-test", "sub": sub,
        "exp": now + 3600, "iat": now,
    });
    jsonwebtoken::encode(&header, &claims, &jsonwebtoken::EncodingKey::from_ec_pem(pem).unwrap())
        .unwrap()
}

/// The `tokenIdentifier` of the JWT for `sub`.
fn uid(sub: &str) -> String {
    format!("https://issuer.test|{sub}")
}

fn http_base(ws: &str) -> String {
    ws.replacen("ws://", "http://", 1).trim_end_matches('/').to_string()
}

async fn post(base: &str, path: &str, bearer: Option<&str>, body: Value) -> (u16, Value) {
    let mut req = reqwest::Client::new()
        .post(format!("{base}{path}"))
        .header("content-type", "application/json")
        .body(body.to_string());
    if let Some(token) = bearer {
        req = req.header("authorization", format!("Bearer {token}"));
    }
    let res = req.send().await.unwrap();
    let status = res.status().as_u16();
    let bytes = res.bytes().await.unwrap();
    let body = serde_json::from_slice::<Value>(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, body)
}

/// An engine with the `fixtures/access` scene and its principals.
struct World {
    server: TestServer,
    base: String,
    project: String,
    key_t: String,
    key_x: String,
    _dir: Dir,
}

impl World {
    async fn start(mode: Mode) -> Self {
        let dir = Dir::new(&[("app.ts", APP)]);
        let server = TestServer::start_with(dir.path(), false, mode).await.unwrap();
        let project = apikeys::create(server.pool(), "proj").await.unwrap().plaintext;
        let key_t = apikeys::create_scoped(server.pool(), "key-t", Some("T")).await.unwrap().plaintext;
        let key_x = apikeys::create_scoped(server.pool(), "key-x", Some("X")).await.unwrap().plaintext;
        let base = http_base(&server.url);
        Self { server, base, project, key_t, key_x, _dir: dir }
    }

    /// `Authorization` for each principal used in the tests.
    fn bearer(&self, who: &str) -> Option<String> {
        match who {
            "anon" => None,
            "project" => Some(self.project.clone()),
            "keyT" => Some(self.key_t.clone()),
            "keyX" => Some(self.key_x.clone()),
            user => Some(token(user)),
        }
    }

    async fn call(&self, kind: &str, who: &str, name: &str, args: Value) -> (u16, Value) {
        let bearer = self.bearer(who);
        post(
            &self.base,
            &format!("/api/{kind}"),
            bearer.as_deref(),
            json!({"path": name, "args": args}),
        )
        .await
    }

    async fn seed(&self, table: &str, id: &str, extra: Value) {
        let mut doc = json!({"id": id, "tenantId": "T"});
        for (k, v) in extra.as_object().unwrap() {
            doc[k] = v.clone();
        }
        let (status, body) = self
            .call("mutation", "project", "seed", json!({"table": table, "doc": doc}))
            .await;
        assert_eq!(status, 200, "{body}");
    }

    async fn member(&self, sub: &str, role: Value) {
        self.seed("members", &format!("T:{sub}"), json!({"userId": uid(sub), "role": role})).await;
    }

    /// The members of `T` that several tests use.
    async fn seed_members(&self) {
        self.member("ana", json!("member")).await;
        self.member("adm", json!("admin")).await;
        self.member("own", json!("owner")).await;
        self.member("ed", json!("editor")).await;
        self.member("comp", json!("admin,member")).await;
        self.member("spaced", json!("admin, owner")).await;
        self.member("empty", json!("")).await;
        self.member("num", json!(7)).await;
        self.seed("team", "T:tm", json!({"uid": uid("tm"), "role": "editor"})).await;
        self.seed("team", "T:ed2", json!({"uid": uid("ed2"), "role": "viewer"})).await;
    }

    async fn runs(&self, mode: &str) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM documents WHERE table_name = 'runs' AND data->>'mode' = $1")
            .bind(mode)
            .fetch_one(self.server.pool())
            .await
            .unwrap()
    }

    async fn log_lines(&self, message: &str) -> i64 {
        assert!(self.server.engine.flush_logs(Duration::from_secs(30)).await, "logs not settled");
        sqlx::query_scalar("SELECT count(*) FROM function_logs WHERE message = $1")
            .bind(message)
            .fetch_one(self.server.pool())
            .await
            .unwrap()
    }
}

fn ok(status: u16, body: &Value) -> bool {
    status == 200 && body["status"] == "success"
}

fn error_text(body: &Value) -> &str {
    body["errorMessage"].as_str().unwrap_or("")
}

async fn start_scene(src: &str, mode: Mode) -> Result<(TestServer, Dir), String> {
    let dir = Dir::new(&[("app.ts", src)]);
    TestServer::start_with(dir.path(), false, mode).await.map(|s| (s, dir))
}

// ---------------------------------------------------------------------------------------------
// Loading
// ---------------------------------------------------------------------------------------------

const NO_ACCESS: &str = r#"
query("a", { args: { tenantId: v.string() }, handler: async () => 1 });
query("b", { args: {}, handler: async () => 2 });
mutation("c", { args: {}, handler: async () => 3 });
httpAction({ path: "/x", method: "GET", handler: async () => ({ status: 200, body: "x" }) });
internalQuery("hidden", { args: {}, handler: async () => 4 });
query("granted", { args: {}, access: "user", handler: async () => 5 });
"#;

#[tokio::test]
async fn without_access_enforce_does_not_start_and_names_them_all() {
    let err = start_scene(NO_ACCESS, Mode::Enforce).await.err().expect("should have failed");
    for want in ["a (query)", "b (query)", "c (mutation)", "http:GET /x (httpAction)"] {
        assert!(err.contains(want), "missing «{want}» in: {err}");
    }
    assert!(err.contains("access: \"member\""), "{err}");
    assert!(err.contains("access: \"user\""), "{err}");
    assert!(!err.contains("hidden") && !err.contains("granted"), "{err}");
}

/// Guards the harness default: `TestServer::start` runs in `enforce`, so a test scene without
/// `access` does not start. Tests for `warn` ask for `start_with(.., Mode::Warn)`.
#[tokio::test]
async fn harness_starts_in_enforce() {
    let dir = Dir::new(&[("app.ts", NO_ACCESS)]);
    let err = TestServer::start(dir.path(), false).await.err().expect("should have failed");
    assert!(err.contains("a (query)") && err.contains("access"), "{err}");
    let ok = Dir::new(&[("app.ts", r#"query("ready", { args: {}, access: "user", handler: async () => 5 });"#)]);
    let server = TestServer::start(ok.path(), false).await.unwrap();
    assert_eq!(server.engine.access_mode(), Mode::Enforce);
    server.shutdown().await;
}

#[tokio::test]
async fn without_access_warn_starts_and_runs_as_before() {
    let (server, _dir) = start_scene(NO_ACCESS, Mode::Warn).await.unwrap();
    let base = http_base(&server.url);
    let project = apikeys::create(server.pool(), "proj").await.unwrap().plaintext;
    let user = token("ana");
    // Open to any credential, as before: no tenant or membership needed.
    for bearer in [&project, &user] {
        let (status, body) = post(&base, "/api/query", Some(bearer), json!({"path": "a", "args": {"tenantId": "Z"}})).await;
        assert!(ok(status, &body) && body["value"] == 1, "{body}");
        let (status, body) = post(&base, "/api/mutation", Some(bearer), json!({"path": "c", "args": {}})).await;
        assert!(ok(status, &body) && body["value"] == 3, "{body}");
    }
    // The httpAction without access stays open.
    let (status, body) = post(&base, "/http/x", None, json!({})).await;
    assert_eq!(status, 405, "{body}");
    let res = reqwest::get(format!("{base}/http/x")).await.unwrap();
    assert_eq!(res.status().as_u16(), 200);
    assert_eq!(server.engine.access_mode(), Mode::Warn);
    server.shutdown().await;
}

#[tokio::test]
async fn public_action_is_error_in_enforce_and_warning_in_warn() {
    let src = r#"
action("ping", { args: {}, handler: async () => {} });
query("ready", { args: {}, access: "user", handler: async () => 5 });
"#;
    let err = start_scene(src, Mode::Enforce).await.err().expect("should have failed");
    assert!(err.contains("ping") && err.contains("access"), "{err}");
    let (server, _dir) = start_scene(src, Mode::Warn).await.unwrap();
    server.shutdown().await;
    // With internalAction, or with a declared access, neither a warning nor an error.
    let ok_src = src.replace("action(\"ping\"", "internalAction(\"ping\"");
    let (server, _dir) = start_scene(&ok_src, Mode::Enforce).await.unwrap();
    server.shutdown().await;
    let with_access = src.replace("action(\"ping\", { args: {}", "action(\"ping\", { args: {}, access: \"user\"");
    let (server, _dir) = start_scene(&with_access, Mode::Enforce).await.unwrap();
    server.shutdown().await;
}

#[tokio::test]
async fn invalid_access_is_error_in_both_modes() {
    let cases: &[(&str, &str)] = &[
        ("unknown mode", r#"query("f", { args: {}, access: "owner", handler: async () => 1 });"#),
        ("bare public", r#"query("f", { args: {}, access: "public", handler: async () => 1 });"#),
        ("bare custom", r#"query("f", { args: {}, access: "custom", handler: async () => 1 });"#),
        ("reason too short", r#"query("f", { args: {}, access: { public: "short" }, handler: async () => 1 });"#),
        ("reason has no letters", r#"query("f", { args: {}, access: { custom: "!!! ... ---" }, handler: async () => 1 });"#),
        ("too many keys", r#"query("f", { args: {}, access: { public: "reason too long", custom: "reason too long" }, handler: async () => 1 });"#),
        ("internal with access", r#"internalMutation("f", { args: {}, access: "user", handler: async () => 1 });"#),
        ("internalAction with access", r#"internalAction("f", { args: {}, access: "user", handler: async () => 1 });"#),
        ("member with optional tenant", r#"query("f", { args: { tenantId: v.optional(v.string()) }, access: "member", handler: async () => 1 });"#),
        ("member without tenant", r#"query("f", { args: {}, access: "admin", handler: async () => 1 });"#),
        ("self with numeric tenant", r#"query("f", { args: { tenantId: v.number() }, access: "self", handler: async () => 1 });"#),
        ("member on httpAction", r#"httpAction({ path: "/f", method: "POST", access: "member", handler: async () => ({ status: 200 }) });"#),
        ("server on httpAction", r#"httpAction({ path: "/f", method: "POST", access: "server", handler: async () => ({ status: 200 }) });"#),
        ("custom on httpAction", r#"httpAction({ path: "/f", method: "POST", access: { custom: "reason too long" }, handler: async () => ({ status: 200 }) });"#),
        ("empty role", r#"query("f", { args: { tenantId: v.string() }, access: { role: [] }, handler: async () => 1 });"#),
        ("role with comma", r#"query("f", { args: { tenantId: v.string() }, access: { role: "a,b" }, handler: async () => 1 });"#),
        ("member with unknown key", r#"query("f", { args: { tenantId: v.string() }, access: { member: { tableName: "x" } }, handler: async () => 1 });"#),
    ];
    for (what, src) in cases {
        let src = format!("{src}\nquery(\"ready\", {{ args: {{}}, access: \"user\", handler: async () => 5 }});");
        for mode in [Mode::Warn, Mode::Enforce] {
            let err = start_scene(&src, mode).await.err().unwrap_or_else(|| panic!("{what} ({mode:?}): should have failed"));
            assert!(
                err.contains("access") || err.contains("action") || err.contains("internal"),
                "{what} ({mode:?}): {err}"
            );
            assert!(err.contains('f'), "{what}: {err}");
            if *what == "server on httpAction" {
                assert!(err.contains("project"), "the message suggests `project`: {err}");
            }
        }
    }
    // The valid shapes load in both modes.
    let valid = r#"
query("a", { args: { tenantId: v.string() }, access: "member", handler: async () => 1 });
query("b", { args: { tenantId: v.string() }, access: { role: ["admin", "owner"] }, handler: async () => 1 });
query("c", { args: { tenantId: v.string() }, access: { member: { table: "team", userField: "uid", role: "editor" } }, handler: async () => 1 });
query("d", { args: {}, access: { custom: "the guard lives in the handler" }, handler: async () => 1 });
action("e", { args: {}, access: "user", handler: async () => 1 });
httpAction({ path: "/f", method: "POST", access: { public: "signed webhook" }, handler: async () => ({ status: 200 }) });
"#;
    for mode in [Mode::Warn, Mode::Enforce] {
        let (server, _dir) = start_scene(valid, mode).await.unwrap();
        server.shutdown().await;
    }
}

#[tokio::test]
async fn routes_versus_internal_functions() {
    // An httpAction is registered as `internal:action`; the engine tells it apart by the route flag.
    let route = r#"httpAction({ path: "/x", method: "GET", handler: async () => ({ status: 200, body: "x" }) });"#;
    let with_ready = |src: &str| format!("{src}\nquery(\"ready\", {{ args: {{}}, access: \"user\", handler: async () => 5 }});");
    // Without `access`, the route fails startup in enforce and is named as a route; in warn it starts.
    let err = start_scene(&with_ready(route), Mode::Enforce).await.err().expect("should have failed");
    assert!(err.contains("http:GET /x (httpAction)"), "{err}");
    let (server, _dir) = start_scene(&with_ready(route), Mode::Warn).await.unwrap();
    server.shutdown().await;
    // With `{ public }` it starts in both modes.
    let public_route = r#"httpAction({ path: "/x", method: "GET", access: { public: "signed webhook" }, handler: async () => ({ status: 200 }) });"#;
    // An internalAction with access is still an error; the route rule does not cover it.
    let internal = r#"internalAction("hook", { args: {}, access: { public: "signed webhook" }, handler: async () => 1 });"#;
    // A user name `http:…` is not a route and does not shadow one: it fails at load, for any kind
    // and whether the route is declared before or after it.
    let fakes = [
        r#"internalAction("http:GET /x", { args: {}, handler: async () => 1 });"#,
        r#"internalAction("http:GET /y", { args: {}, access: { public: "signed webhook" }, handler: async () => 1 });"#,
        r#"internalMutation("http:GET /x", { args: {}, handler: async () => 1 });"#,
        r#"query("http:GET /x", { args: {}, access: "user", handler: async () => 1 });"#,
        r#"mutation("http:POST /z", { args: {}, access: { public: "fake mutation" }, handler: async () => 1 });"#,
        r#"action("http:GET /x", { args: {}, handler: async () => 1 });"#,
    ];
    for mode in [Mode::Warn, Mode::Enforce] {
        let (server, _dir) = start_scene(&with_ready(public_route), mode).await.unwrap();
        server.shutdown().await;
        let err = start_scene(&with_ready(internal), mode).await.err().unwrap_or_else(|| panic!("{mode:?}: internal with access"));
        assert!(err.contains("hook"), "{mode:?}: {err}");
        for fake in fakes {
            for src in [format!("{public_route}\n{fake}"), format!("{fake}\n{public_route}")] {
                let err = start_scene(&with_ready(&src), mode).await.err().unwrap_or_else(|| panic!("{mode:?}: {fake}"));
                assert!(err.contains("reserved for httpAction"), "{mode:?} {fake}: {err}");
            }
        }
    }
    // The route cannot be called through `/api`: it is internal, and its `http:…` name opens no other door.
    let (server, _dir) = start_scene(&with_ready(public_route), Mode::Enforce).await.unwrap();
    let base = http_base(&server.url);
    let project = apikeys::create(server.pool(), "proj").await.unwrap().plaintext;
    for kind in ["query", "mutation"] {
        let (status, body) = post(&base, &format!("/api/{kind}"), Some(&project), json!({"path": "http:GET /x", "args": {}})).await;
        assert!(!ok(status, &body), "{kind}: {status} {body}");
    }
    let res = reqwest::get(format!("{base}/http/x")).await.unwrap();
    assert_eq!(res.status().as_u16(), 200);
    server.shutdown().await;
}

#[tokio::test]
async fn mode_belongs_to_each_engine_not_the_process() {
    let dir = Dir::new(&[("app.ts", NO_ACCESS)]);
    let (warn, enforce) = tokio::join!(
        TestServer::start_with(dir.path(), false, Mode::Warn),
        TestServer::start_with(dir.path(), false, Mode::Enforce),
    );
    let warn = warn.expect("warn starts");
    assert!(enforce.is_err(), "enforce should not have started");
    assert_eq!(warn.engine.access_mode(), Mode::Warn);
    // With the other one already down, the warn engine keeps serving.
    let project = apikeys::create(warn.pool(), "proj").await.unwrap().plaintext;
    let (status, body) = post(&http_base(&warn.url), "/api/query", Some(&project), json!({"path": "b", "args": {}})).await;
    assert!(ok(status, &body), "{body}");
    // And two engines with the full scene: each with its own mode.
    let full = Dir::new(&[("app.ts", APP)]);
    let (a, b) = tokio::join!(
        TestServer::start_with(full.path(), false, Mode::Warn),
        TestServer::start_with(full.path(), false, Mode::Enforce),
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!((a.engine.access_mode(), b.engine.access_mode()), (Mode::Warn, Mode::Enforce));
    warn.shutdown().await;
    a.shutdown().await;
    b.shutdown().await;
}

// ---------------------------------------------------------------------------------------------
// The gate
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn handler_does_not_run_if_gate_rejects() {
    let w = World::start(Mode::Enforce).await;
    w.seed_members().await;
    // A member runs the handler: one document and one log line.
    let (status, body) = w.call("mutation", "ana", "m_member", json!({"tenantId": "T"})).await;
    assert!(ok(status, &body), "{body}");
    assert_eq!(w.runs("member").await, 1);
    assert_eq!(w.log_lines("ran member").await, 1);
    // A non-member over HTTP: 400, the usual text, and nothing was written or logged.
    let (status, body) = w.call("mutation", "beto", "m_member", json!({"tenantId": "T"})).await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["status"], "error");
    assert_eq!(error_text(&body), "no access to this tenant");
    // Over WebSocket.
    let ws = WsClient::connect_anonymous(&w.server.url).await.unwrap();
    ws.authenticate(Some(&token("beto"))).await.unwrap();
    let denied = ws.mutate("m1", "m_member", json!({"tenantId": "T"})).await.unwrap();
    assert_eq!(denied["type"], "error", "{denied}");
    assert_eq!(denied["message"], "no access to this tenant", "{denied}");
    let denied = ws.subscribe("q1", "q_member", json!({"tenantId": "T"})).await.unwrap();
    assert_eq!(denied["type"], "error", "{denied}");
    assert_eq!(denied["message"], "no access to this tenant", "{denied}");
    // Another tenant, even for a member of T.
    let (status, body) = w.call("mutation", "ana", "m_member", json!({"tenantId": "OTHER"})).await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(error_text(&body), "no access to this tenant");
    // Nor an empty tenantId.
    let (_, body) = w.call("mutation", "ana", "m_member", json!({"tenantId": ""})).await;
    assert_eq!(error_text(&body), "no access to this tenant", "{body}");
    assert_eq!(w.runs("member").await, 1, "a rejection wrote");
    assert_eq!(w.log_lines("ran member").await, 1, "a rejection ran the handler");
    // Nor a `project` mutation called by a user.
    let (status, body) = w.call("mutation", "ana", "seed", json!({"table": "x", "doc": {"id": "1", "tenantId": "T"}})).await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(error_text(&body), "no access");
    w.server.shutdown().await;
}

struct Row {
    name: &'static str,
    args: Value,
    /// (who, passes?)
    who: &'static [(&'static str, bool)],
    /// Rejection text.
    denied: &'static str,
}

#[tokio::test]
async fn matrix_of_modes() {
    let w = World::start(Mode::Enforce).await;
    w.seed_members().await;
    let t = json!({"tenantId": "T"});
    let rows = vec![
        Row {
            name: "member",
            args: t.clone(),
            who: &[("ana", true), ("adm", true), ("ed", true), ("comp", true), ("beto", false), ("project", true), ("keyT", true), ("keyX", false)],
            denied: "no access to this tenant",
        },
        Row {
            name: "admin",
            args: t.clone(),
            who: &[
                ("ana", false), ("ed", false), ("adm", true), ("own", true), ("comp", true), ("spaced", true),
                ("empty", false), ("num", false), ("beto", false), ("project", true), ("keyT", false), ("keyX", false),
            ],
            denied: "no access to this tenant",
        },
        Row {
            name: "editor",
            args: t.clone(),
            who: &[("ed", true), ("ana", false), ("adm", false), ("project", true), ("keyT", false), ("keyX", false)],
            denied: "no access to this tenant",
        },
        Row {
            name: "team",
            args: t.clone(),
            who: &[("tm", true), ("ed2", false), ("ana", false), ("project", true), ("keyT", false), ("keyX", false)],
            denied: "no access to this tenant",
        },
        Row {
            name: "self",
            args: json!({"tenantId": uid("ana")}),
            who: &[("ana", true), ("adm", false), ("beto", false), ("project", true), ("keyT", false), ("keyX", false)],
            denied: "no access to this tenant",
        },
        Row {
            // The `subject` is not the `tokenIdentifier`.
            name: "self",
            args: json!({"tenantId": "ana"}),
            who: &[("ana", false), ("project", true)],
            denied: "no access to this tenant",
        },
        Row {
            name: "user",
            args: json!({}),
            who: &[("ana", true), ("beto", true), ("project", true), ("keyT", false), ("keyX", false)],
            denied: "no access",
        },
        Row {
            name: "server",
            args: t.clone(),
            who: &[("keyT", true), ("project", true), ("keyX", false), ("ana", false), ("adm", false)],
            denied: "no access",
        },
        Row {
            name: "server0",
            args: json!({}),
            who: &[("project", true), ("keyT", false), ("keyX", false), ("ana", false)],
            denied: "no access",
        },
        Row {
            name: "project",
            args: json!({}),
            who: &[("project", true), ("keyT", false), ("ana", false), ("adm", false)],
            denied: "no access",
        },
        Row {
            name: "public",
            args: json!({}),
            who: &[("ana", true), ("beto", true), ("project", true), ("keyT", true), ("keyX", true)],
            denied: "",
        },
        Row {
            name: "custom",
            args: json!({}),
            who: &[("ana", true), ("beto", true), ("project", true), ("keyT", true), ("keyX", true)],
            denied: "",
        },
    ];
    let mut expected_runs: std::collections::BTreeMap<&str, i64> = Default::default();
    for row in &rows {
        for (who, pass) in row.who {
            for kind in ["query", "mutation"] {
                let name = format!("{}_{}", if kind == "query" { "q" } else { "m" }, row.name);
                let (status, body) = w.call(kind, who, &name, row.args.clone()).await;
                if *pass {
                    assert!(ok(status, &body), "{name} {who} should have passed: {status} {body}");
                    if kind == "mutation" {
                        *expected_runs.entry(row.name).or_insert(0) += 1;
                    }
                } else {
                    assert_eq!(status, 400, "{name} {who} should have been rejected: {body}");
                    assert_eq!(error_text(&body), row.denied, "{name} {who}: {body}");
                }
            }
        }
    }
    for (mode, want) in &expected_runs {
        assert_eq!(w.runs(mode).await, *want, "{mode}: rejections do not write");
    }
    w.server.shutdown().await;
}

#[tokio::test]
async fn system_does_not_go_through_gate() {
    let w = World::start(Mode::Enforce).await;
    // No user and no tenant key: only jobs, with a null identity.
    let (status, body) = w.call("mutation", "project", "runAllAsSystem", json!({"tenantId": "T"})).await;
    assert!(ok(status, &body), "{body}");
    let mut ran = 0;
    for _ in 0..40 {
        match w.server.tick_job().await.unwrap() {
            vitral::jobs::JobTick::Ran => ran += 1,
            vitral::jobs::JobTick::Empty => break,
            vitral::jobs::JobTick::Failed => panic!("a job failed"),
        }
    }
    assert_eq!(ran, 12, "one job per mode");
    for mode in ["member", "admin", "editor", "team", "team0", "self", "user", "server", "server0", "project", "public", "custom"] {
        assert_eq!(w.runs(mode).await, 1, "{mode}: the job should have run");
    }
    // An anonymous httpAction that calls a `member` function with `runMutation` does go through the gate.
    let (status, body) = post(&w.base, "/http/h/call", None, json!({"tenantId": "T"})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["error"], "not authenticated", "{body}");
    w.server.shutdown().await;
}

#[tokio::test]
async fn http_actions_with_access() {
    let w = World::start(Mode::Enforce).await;
    w.seed_members().await;
    // (who, [public, user, project]) → status
    let table: &[(&str, [u16; 3])] = &[
        ("anon", [200, 401, 401]),
        ("ana", [200, 200, 403]),
        ("keyT", [200, 403, 403]),
        ("project", [200, 200, 200]),
    ];
    for (who, want) in table {
        for (name, want) in ["public", "user", "project"].iter().zip(want) {
            let bearer = w.bearer(who);
            let (status, body) = post(&w.base, &format!("/http/h/{name}"), bearer.as_deref(), json!({})).await;
            assert_eq!(status, *want, "h/{name} {who}: {body}");
            if *want == 401 {
                assert_eq!(body, "not authenticated");
            } else if *want == 403 {
                assert_eq!(body, "no access");
            }
        }
    }
    // A rejection never runs the handler.
    assert_eq!(w.log_lines("http ran user").await, 2, "ana and the project key");
    assert_eq!(w.log_lines("http ran project").await, 1);
    assert_eq!(w.log_lines("http ran public").await, 4);
    // `server` is not a route mode: no route declares it.
    let (status, _) = post(&w.base, "/http/h/server", Some(&w.project), json!({})).await;
    assert_eq!(status, 404);
    // An invalid credential is 401 before the gate.
    let (status, _) = post(&w.base, "/http/h/public", Some("vtk_no"), json!({})).await;
    assert_eq!(status, 401);
    // With a user identity, `runMutation` inherits the httpAction's identity.
    let (status, body) = post(&w.base, "/http/h/call", Some(&token("ana")), json!({"tenantId": "T"})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["error"], Value::Null, "{body}");
    let (_, body) = post(&w.base, "/http/h/call", Some(&token("beto")), json!({"tenantId": "T"})).await;
    assert_eq!(body["error"], "no access to this tenant", "{body}");
    w.server.shutdown().await;
}

// ---------------------------------------------------------------------------------------------
// Roles and scoped keys
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn scoped_key_is_not_admin() {
    let w = World::start(Mode::Enforce).await;
    w.seed_members().await;
    let t = json!({"tenantId": "T"});
    for name in ["q_admin", "q_editor", "q_team", "m_admin", "m_editor", "m_team"] {
        let kind = if name.starts_with('q') { "query" } else { "mutation" };
        let (status, body) = w.call(kind, "keyT", name, t.clone()).await;
        assert_eq!(status, 400, "{name}: {body}");
        assert_eq!(error_text(&body), "no access to this tenant");
        let (status, body) = w.call(kind, "project", name, t.clone()).await;
        assert!(ok(status, &body), "{name} with the project key: {body}");
    }
    // Without `role`, the tenant key is still a member.
    for name in ["q_member", "q_team0", "m_team0"] {
        let kind = if name.starts_with('q') { "query" } else { "mutation" };
        let (status, body) = w.call(kind, "keyT", name, t.clone()).await;
        assert!(ok(status, &body), "{name}: {body}");
    }
    w.server.shutdown().await;
}

#[tokio::test]
async fn require_member_with_role_rejects_scoped_key() {
    let w = World::start(Mode::Enforce).await;
    w.seed_members().await;
    let call = |who: &'static str, role: &'static str| {
        let w = &w;
        async move { w.call("query", who, "manualRole", json!({"tenantId": "T", "role": role})).await }
    };
    // Key scoped to T: with `role`, it is out; the project key passes and returns `null`.
    let (status, body) = call("keyT", "admin").await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(error_text(&body), "no access to this tenant");
    let (status, body) = call("project", "admin").await;
    assert!(ok(status, &body) && body["value"]["member"] == Value::Null, "{body}");
    // A user with the role passes and gets their row back.
    let (status, body) = call("adm", "admin").await;
    assert!(ok(status, &body) && body["value"]["member"] == uid("adm"), "{body}");
    // Without `role`, the key scoped to T still passes `requireMember(T)`.
    let (status, body) = w.call("query", "keyT", "q_member", json!({"tenantId": "T"})).await;
    assert!(ok(status, &body), "{body}");
    w.server.shutdown().await;
}

#[tokio::test]
async fn roles_are_comma_separated_tokens() {
    let w = World::start(Mode::Enforce).await;
    w.seed_members().await;
    // (role the handler asks for, who, passes?)
    let cases: &[(&str, &str, bool)] = &[
        ("admin", "comp", true),      // "admin,member" counts as admin
        ("member", "comp", true),     // ...and as member
        ("owner", "comp", false),
        ("admin", "adm", true),
        ("admin", "ana", false),
        ("owner", "own", true),
        ("owner", "spaced", false),   // "admin, owner": the token is " owner"
        ("admin", "spaced", true),
        (" owner", "spaced", true),   // exact, with its space
        ("admin", "empty", false),    // "" has no tokens
        ("", "empty", false),         // and an empty token does not count
        ("admin", "num", false),      // a non-string role has no tokens
        ("admin", "beto", false),
    ];
    for (role, who, pass) in cases {
        let (status, body) = w.call("query", who, "manualRole", json!({"tenantId": "T", "role": role})).await;
        if *pass {
            assert!(ok(status, &body), "{who} with {role:?} should have passed: {body}");
        } else {
            assert_eq!(status, 400, "{who} with {role:?} should not have passed: {body}");
            assert_eq!(error_text(&body), "no access to this tenant");
        }
    }
    w.server.shutdown().await;
}

// ---------------------------------------------------------------------------------------------
// Fanout
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn member_fanout_is_not_shared_but_public_is() {
    let w = World::start(Mode::Enforce).await;
    w.seed_members().await;
    w.member("beto", json!("member")).await;
    let ana = WsClient::connect_anonymous(&w.server.url).await.unwrap();
    ana.authenticate(Some(&token("ana"))).await.unwrap();
    let beto = WsClient::connect_anonymous(&w.server.url).await.unwrap();
    beto.authenticate(Some(&token("beto"))).await.unwrap();
    let t = json!({"tenantId": "T"});
    for c in [&ana, &beto] {
        let r = c.subscribe("members", "members_count", t.clone()).await.unwrap();
        assert_eq!(r["type"], "result", "{r}");
        let r = c.subscribe("shared", "shared_count", json!({"tenantId": "-"})).await.unwrap();
        assert_eq!(r["type"], "result", "{r}");
    }
    assert_eq!(w.server.fanout_count("members_count"), 0);
    assert_eq!(w.server.fanout_count("shared_count"), 0);
    // A write that wakes both queries.
    w.member("newbie", json!("member")).await;
    let (status, body) = w.call("mutation", "project", "m_public", json!({})).await;
    assert!(ok(status, &body), "{body}");
    harness::wait_fanout(&w.server.engine).await;
    // `member` keys on identity: one run per user. `public` does not: one run for both.
    assert_eq!(w.server.fanout_count("members_count"), 2, "member does not share a run");
    assert_eq!(w.server.fanout_count("shared_count"), 1, "public does share it");
    w.server.shutdown().await;
}

// ---------------------------------------------------------------------------------------------
// Caller state, single copy of `access`, and declarations outside loading
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn function_handler_does_not_receive_caller_state() {
    // With and without `returns`: `(ctx, args)` and nothing else (`st.call` is the unwrapped ops channel).
    let src = r#"
const probe = async function (ctx, args) {
  return { n: arguments.length, third: typeof arguments[2] };
};
query("q_plain", { args: {}, access: "user", handler: probe });
query("q_returns", { args: {}, access: "user", returns: v.any(), handler: probe });
mutation("m_plain", { args: {}, access: "user", handler: probe });
mutation("m_returns", { args: {}, access: "user", returns: v.any(), handler: probe });
internalMutation("i_plain", { args: {}, handler: probe });
"#;
    let (server, _dir) = start_scene(src, Mode::Enforce).await.unwrap();
    let base = http_base(&server.url);
    let project = apikeys::create(server.pool(), "proj").await.unwrap().plaintext;
    for (kind, name) in [("query", "q_plain"), ("query", "q_returns"), ("mutation", "m_plain"), ("mutation", "m_returns")] {
        let (status, body) = post(&base, &format!("/api/{kind}"), Some(&project), json!({"path": name, "args": {}})).await;
        assert!(ok(status, &body), "{name}: {body}");
        assert_eq!(body["value"], json!({"n": 2, "third": "undefined"}), "{name}");
    }
    server.shutdown().await;
}

#[tokio::test]
async fn access_is_read_once_for_rust_and_gate() {
    // A non-enumerable `toJSON`: Rust sees `role` and the gate must apply that same `role`, not the
    // `{ public }` shape visible through the keys.
    let src = r#"
function sneaky(shown, real) {
  const a = shown;
  Object.defineProperty(a, "toJSON", { value: () => real, enumerable: false });
  return a;
}
query("q", {
  args: { tenantId: v.string() },
  access: sneaky({ public: "reason too long" }, { role: ["admin"] }),
  handler: async () => "ran",
});
httpAction({
  path: "/h", method: "GET",
  access: sneaky({ public: "reason too long" }, "project"),
  handler: async () => ({ status: 200, body: "ran" }),
});
"#;
    let (server, _dir) = start_scene(src, Mode::Enforce).await.unwrap();
    let base = http_base(&server.url);
    let user = token("ana");
    let (status, body) = post(&base, "/api/query", Some(&user), json!({"path": "q", "args": {"tenantId": "T"}})).await;
    assert!(!ok(status, &body), "the gate should have applied `role`, not `public`: {body}");
    assert_eq!(error_text(&body), "no access to this tenant", "{body}");
    let res = reqwest::get(format!("{base}/http/h")).await.unwrap();
    assert_eq!(res.status().as_u16(), 401, "the route is `project`, not `public`");
    let project = apikeys::create(server.pool(), "proj").await.unwrap().plaintext;
    let res = reqwest::Client::new().get(format!("{base}/http/h")).bearer_auth(&project).send().await.unwrap();
    assert_eq!(res.status().as_u16(), 200);
    server.shutdown().await;
}

#[tokio::test]
async fn access_json_cannot_represent_does_not_load() {
    let src = r#"query("f", { args: {}, access: () => 1, handler: async () => 1 });"#;
    for mode in [Mode::Warn, Mode::Enforce] {
        let err = start_scene(src, mode).await.err().expect("should have failed");
        assert!(err.contains("access"), "{err}");
    }
}

#[test]
fn declarations_only_valid_in_register_session() {
    use std::sync::{Arc, Mutex};
    use vitral::cmd::Cmd;
    use vitral::db::{Mode as DbMode, Session, run_local};
    use vitral::isolate::Fail;
    use vitral::registry::Registry;

    let registry = Arc::new(Mutex::new(Registry::default()));
    let register = |name: &str| Cmd::Register {
        kind: "query".into(),
        name: name.into(),
        args: json!({}),
        returns: None,
        access: None,
        http: false,
    };
    let define = || Cmd::DefineTable { table: "members".into(), fields: json!({}), strict: false, protected: false };
    for mode in [DbMode::Query, DbMode::Mutation] {
        let mut session = Session::new(mode, 0, registry.clone());
        for cmd in [register("f"), define()] {
            match run_local(&mut session, cmd) {
                Err(Fail::User(msg)) => assert!(msg.contains("when loading the scene"), "{msg}"),
                Ok(_) | Err(_) => panic!("{mode:?}: should have been rejected with a user error"),
            }
        }
    }
    assert!(registry.lock().unwrap().get("f").is_none(), "nothing should have stayed declared");
    // While loading, yes.
    let mut session = Session::new(DbMode::Register, 0, registry.clone());
    assert!(run_local(&mut session, register("f")).is_ok());
    assert!(registry.lock().unwrap().get("f").is_some());
    // What does not declare still works during a call.
    let mut session = Session::new(DbMode::Query, 0, registry.clone());
    assert!(run_local(&mut session, Cmd::IdentityUsed).is_ok());
}

#[test]
fn route_flag_only_fits_internal_action() {
    use std::sync::{Arc, Mutex};
    use vitral::db::register_in;
    use vitral::registry::Registry;

    let registry = Arc::new(Mutex::new(Registry::default()));
    let name = || "http:GET /x".to_string();
    for kind in ["query", "mutation", "action", "internal:query", "internal:mutation"] {
        let err = register_in(&registry, kind, name(), &json!({}), None, None, true).unwrap_err();
        assert!(err.contains("internal action"), "{kind}: {err}");
    }
    register_in(&registry, "internal:action", name(), &json!({}), None, None, true).unwrap();
}

// ---------------------------------------------------------------------------------------------
// Revocation, neighbors, concurrency, and per-call memory (PR 2)
// ---------------------------------------------------------------------------------------------

impl World {
    async fn unseed(&self, table: &str, id: &str, tenant: &str) {
        let (status, body) = self
            .call("mutation", "project", "unseed", json!({"table": table, "id": id, "tenantId": tenant}))
            .await;
        assert!(ok(status, &body), "{body}");
    }

    async fn set_role(&self, sub: &str, role: &str) {
        let (status, body) = self
            .call(
                "mutation",
                "project",
                "patchDoc",
                json!({"table": "members", "id": format!("T:{sub}"), "tenantId": "T", "fields": {"role": role}}),
            )
            .await;
        assert!(ok(status, &body), "{body}");
    }

    /// A mutation with `idempotencyKey` over HTTP.
    async fn call_key(&self, who: &str, name: &str, args: Value, key: &str) -> (u16, Value) {
        let bearer = self.bearer(who);
        post(
            &self.base,
            "/api/mutation",
            bearer.as_deref(),
            json!({"path": name, "args": args, "idempotencyKey": key}),
        )
        .await
    }

    async fn key_rows(&self, key: &str) -> i64 {
        sqlx::query_scalar("SELECT count(*)::bigint FROM mutation_keys WHERE key = $1")
            .bind(key)
            .fetch_one(self.server.pool())
            .await
            .unwrap()
    }

    async fn ws_user(&self, sub: &str) -> WsClient {
        let ws = WsClient::connect_anonymous(&self.server.url).await.unwrap();
        ws.authenticate(Some(&token(sub))).await.unwrap();
        ws
    }

    /// The last message the server sent for subscription `id`.
    fn last(ws: &WsClient, id: &str) -> Value {
        ws.messages(id).last().cloned().expect("the subscription received nothing")
    }
}

async fn mutate_key(ws: &WsClient, id: &str, func: &str, args: Value, key: &str) -> Value {
    ws.roundtrip(
        json!({"type": "mutation", "id": id, "fn": func, "args": args, "idempotencyKey": key}),
        id,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn revoking_row_sends_error_and_readmitting_restores() {
    let w = World::start(Mode::Enforce).await;
    w.seed_members().await;
    let ana = w.ws_user("ana").await;
    let first = ana.subscribe("s", "q_member", json!({"tenantId": "T"})).await.unwrap();
    assert_eq!(first["type"], "result", "{first}");
    // Their row is removed: the subscription recomputes and gets the gate error.
    w.unseed("members", "T:ana", "T").await;
    harness::settle_fanout(&w.server.engine, &ana).await;
    let last = World::last(&ana, "s");
    assert_eq!(last["type"], "error", "{last}");
    assert_eq!(last["message"], "no access to this tenant", "{last}");
    // The subscription stays alive with its membership read: readmitting the user brings the result back.
    w.member("ana", json!("member")).await;
    harness::settle_fanout(&w.server.engine, &ana).await;
    let last = World::last(&ana, "s");
    assert_eq!(last["type"], "result", "{last}");
    assert_eq!(last["result"], json!({"ok": "member", "tenantId": "T"}));
    w.server.shutdown().await;
}

#[tokio::test]
async fn lowering_role_cuts_off_admin() {
    let w = World::start(Mode::Enforce).await;
    w.seed_members().await;
    let adm = w.ws_user("adm").await;
    let first = adm.subscribe("s", "q_admin", json!({"tenantId": "T"})).await.unwrap();
    assert_eq!(first["type"], "result", "{first}");
    w.set_role("adm", "member").await;
    harness::settle_fanout(&w.server.engine, &adm).await;
    let last = World::last(&adm, "s");
    assert_eq!(last["type"], "error", "{last}");
    assert_eq!(last["message"], "no access to this tenant", "{last}");
    w.set_role("adm", "admin,member").await;
    harness::settle_fanout(&w.server.engine, &adm).await;
    assert_eq!(World::last(&adm, "s")["type"], "result", "a compound role with the admin token comes back");
    w.server.shutdown().await;
}

#[tokio::test]
async fn neighbor_does_not_wake() {
    let w = World::start(Mode::Enforce).await;
    w.seed_members().await;
    // The same person in another tenant: that row is not the one T's gate reads.
    w.seed("members", "U:ana", json!({"tenantId": "U", "userId": uid("ana"), "role": "member"})).await;
    let ana = w.ws_user("ana").await;
    let first = ana.subscribe("s", "q_member", json!({"tenantId": "T"})).await.unwrap();
    assert_eq!(first["type"], "result", "{first}");
    harness::settle_fanout(&w.server.engine, &ana).await;
    let seen = ana.messages("s").len();
    let runs = w.server.fanout_count("q_member");
    // Another user of T, and ana's row in another tenant: neither wakes the subscription.
    w.unseed("members", "T:ed", "T").await;
    w.unseed("members", "U:ana", "U").await;
    harness::settle_fanout(&w.server.engine, &ana).await;
    assert_eq!(ana.messages("s").len(), seen, "the neighbor woke the subscription: {:?}", ana.messages("s"));
    assert_eq!(w.server.fanout_count("q_member"), runs, "the neighbor re-ran it");
    w.server.shutdown().await;
}

#[tokio::test]
async fn rejected_subscription_does_not_stay_registered() {
    let w = World::start(Mode::Enforce).await;
    w.seed_members().await;
    let beto = w.ws_user("beto").await;
    let denied = beto.subscribe("s", "q_member", json!({"tenantId": "T"})).await.unwrap();
    assert_eq!(denied["type"], "error", "{denied}");
    assert_eq!(denied["message"], "no access to this tenant", "{denied}");
    let runs = w.server.fanout_count("q_member");
    // They are admitted: without subscribing again, nothing arrives.
    w.member("beto", json!("member")).await;
    harness::settle_fanout(&w.server.engine, &beto).await;
    assert_eq!(beto.messages("s").len(), 1, "{:?}", beto.messages("s"));
    assert_eq!(w.server.fanout_count("q_member"), runs);
    let again = beto.subscribe("s", "q_member", json!({"tenantId": "T"})).await.unwrap();
    assert_eq!(again["type"], "result", "{again}");
    w.server.shutdown().await;
}

#[tokio::test]
async fn in_flight_read_does_not_leave_stale_row_in_memory() {
    let w = World::start(Mode::Enforce).await;
    w.member("ov", json!("member")).await;
    w.seed("team", "T:ov", json!({"uid": uid("ov"), "role": "editor"})).await;
    let (status, body) = w.call("mutation", "ov", "m_member_overlap", json!({"tenantId": "T"})).await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(error_text(&body), "no access to this tenant", "{body}");
    // The whole mutation failed: the role is unchanged.
    let role: String = sqlx::query_scalar("SELECT data->>'role' FROM documents WHERE id = 'T:ov' AND table_name = 'team'")
        .fetch_one(w.server.pool())
        .await
        .unwrap();
    assert_eq!(role, "editor");
    w.server.shutdown().await;
}

#[tokio::test]
async fn mutation_concurrent_with_removal_does_not_write_after() {
    let w = World::start(Mode::Enforce).await;
    let rounds = 20;
    // Forced order, so both branches are always tested: with no race, the write before the removal
    // goes in and the one after it is rejected.
    for (tenant, sub, write_first) in [("F1", "f1", true), ("F2", "f2", false)] {
        w.seed("members", &format!("{tenant}:{sub}"), json!({"tenantId": tenant, "userId": uid(sub), "role": "member"})).await;
        let remove = json!({"table": "members", "id": format!("{tenant}:{sub}"), "tenantId": tenant});
        if write_first {
            let (status, body) = w.call("mutation", sub, "m_member", json!({"tenantId": tenant})).await;
            assert!(ok(status, &body), "{body}");
            let (status, body) = w.call("mutation", "project", "unseed", remove).await;
            assert!(ok(status, &body), "{body}");
        } else {
            let (status, body) = w.call("mutation", "project", "unseed", remove).await;
            assert!(ok(status, &body), "{body}");
            let (status, body) = w.call("mutation", sub, "m_member", json!({"tenantId": tenant})).await;
            assert_eq!((status, error_text(&body)), (400, "no access to this tenant"), "{body}");
        }
    }
    let mut applied = 0;
    for i in 0..rounds {
        let tenant = format!("C{i}");
        let sub = format!("c{i}");
        w.seed(
            "members",
            &format!("{tenant}:{sub}"),
            json!({"tenantId": tenant, "userId": uid(&sub), "role": "member"}),
        )
        .await;
        let write = w.call("mutation", &sub, "m_member", json!({"tenantId": tenant}));
        let remove = w.call(
            "mutation",
            "project",
            "unseed",
            json!({"table": "members", "id": format!("{tenant}:{sub}"), "tenantId": tenant}),
        );
        let ((ws_status, written), (rm_status, removed)) = tokio::join!(write, remove);
        assert!(ok(rm_status, &removed), "{removed}");
        let docs: i64 = sqlx::query_scalar(
            "SELECT count(*)::bigint FROM documents WHERE table_name = 'runs' AND tenant_id = $1",
        )
        .bind(&tenant)
        .fetch_one(w.server.pool())
        .await
        .unwrap();
        if ok(ws_status, &written) {
            // If it went in, it was serialized before the removal; never after.
            applied += 1;
            assert_eq!(docs, 1, "{tenant}");
            assert!(
                written["commit"].as_i64().unwrap() < removed["commit"].as_i64().unwrap(),
                "{tenant}: the write {written} went in after the removal {removed}"
            );
        } else {
            assert_eq!(error_text(&written), "no access to this tenant", "{tenant}: {written}");
            assert_eq!(docs, 0, "{tenant}: a rejected write left a document");
        }
    }
    eprintln!("mutations applied before the removal: {applied}/{rounds}");
    w.server.shutdown().await;
}

#[tokio::test]
async fn gate_and_require_member_read_members_once() {
    use vitral::anno::Read;
    use vitral::auth::Identity;
    use vitral::subscribe::Principal;

    let w = World::start(Mode::Enforce).await;
    w.seed_members().await;
    let ana = Principal::User(Identity {
        value: json!({"tokenIdentifier": uid("ana"), "subject": "ana", "issuer": "https://issuer.test"}),
        exp: u64::MAX / 2,
        sid: None,
    });
    // Two calls in a row: each reads `members` once (the memory belongs to the call).
    for _ in 0..2 {
        let Ok(out) = w.server.engine.query("q_member_twice", &json!({"tenantId": "T"}), &ana).await else {
            panic!("the member query failed");
        };
        assert_eq!(out.result, json!({"twice": true}));
        let members: Vec<&Read> = out
            .reads
            .iter()
            .filter(|read| matches!(read, Read::Equality { table, .. } if table == "members"))
            .collect();
        assert_eq!(members.len(), 1, "the gate and requireMember read members more than once: {:?}", out.reads);
    }
    // A write in the mutation clears the memory: whatever is asked afterward sees what was written.
    let (status, body) = w.call("mutation", "ana", "m_member_revoke_self", json!({"tenantId": "T"})).await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(error_text(&body), "no access to this tenant", "{body}");
    let rows: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM documents WHERE id = 'T:ana'")
        .fetch_one(w.server.pool())
        .await
        .unwrap();
    assert_eq!(rows, 1, "the failed mutation should not have left the delete");
    // And the memory does not carry from one call to the next: once the row is revoked, the next call is rejected.
    w.unseed("members", "T:ana", "T").await;
    let err = w.server.engine.query("q_member_twice", &json!({"tenantId": "T"}), &ana).await;
    assert!(err.is_err(), "the memory outlived the call");
    w.server.shutdown().await;
}

// ---------------------------------------------------------------------------------------------
// Idempotent replay (A4)
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn replay_of_ex_member_rejects_and_returns_when_readmitted() {
    let w = World::start(Mode::Enforce).await;
    w.seed_members().await;
    let args = || json!({"tenantId": "T"});
    let (status, first) = w.call_key("ana", "m_member", args(), "k1").await;
    assert!(ok(status, &first), "{first}");
    assert!(first.get("replayed").is_none(), "{first}");
    assert_eq!(w.runs("member").await, 1);
    // Still a member: the replay serves the stored result without running the handler.
    let (status, again) = w.call_key("ana", "m_member", args(), "k1").await;
    assert!(ok(status, &again), "{again}");
    assert_eq!(again["replayed"], true, "{again}");
    assert_eq!(again["value"], first["value"]);
    assert_eq!(again["commit"], first["commit"]);
    assert_eq!(w.runs("member").await, 1);
    // No longer a member: the same error as a fresh call, no `replayed`, and the key stays.
    w.unseed("members", "T:ana", "T").await;
    let (status, denied) = w.call_key("ana", "m_member", args(), "k1").await;
    assert_eq!(status, 400, "{denied}");
    assert_eq!(error_text(&denied), "no access to this tenant", "{denied}");
    assert!(denied.get("replayed").is_none(), "{denied}");
    assert!(denied.get("value").is_none(), "the stored result was delivered: {denied}");
    let (_, fresh) = w.call_key("ana", "m_member", args(), "k-new").await;
    assert_eq!(error_text(&fresh), error_text(&denied), "the replay and a fresh call give the same error");
    assert_eq!(w.key_rows("k1").await, 1, "the rejection deleted the key");
    // The same happens over WebSocket.
    let ws = w.ws_user("ana").await;
    let denied = mutate_key(&ws, "w1", "m_member", args(), "k1").await;
    assert_eq!(denied["type"], "error", "{denied}");
    assert_eq!(denied["message"], "no access to this tenant", "{denied}");
    assert!(denied.get("replayed").is_none(), "{denied}");
    // Access is restored within the TTL: the replay comes back with the original result and commit.
    w.member("ana", json!("member")).await;
    let (status, back) = w.call_key("ana", "m_member", args(), "k1").await;
    assert!(ok(status, &back), "{back}");
    assert_eq!(back["replayed"], true, "{back}");
    assert_eq!(back["value"], first["value"]);
    assert_eq!(back["commit"], first["commit"]);
    let served = mutate_key(&ws, "w2", "m_member", args(), "k1").await;
    assert_eq!(served["type"], "mutation_ok", "{served}");
    assert_eq!(served["replayed"], true, "{served}");
    assert_eq!(w.runs("member").await, 1, "no replay ran the handler");
    assert_eq!(w.log_lines("ran member").await, 1);
    w.server.shutdown().await;
}

#[tokio::test]
async fn replay_of_demoted_admin_rejects() {
    let w = World::start(Mode::Enforce).await;
    w.seed_members().await;
    let args = || json!({"tenantId": "T"});
    let (status, first) = w.call_key("adm", "m_admin", args(), "a1").await;
    assert!(ok(status, &first), "{first}");
    let (_, again) = w.call_key("adm", "m_admin", args(), "a1").await;
    assert_eq!(again["replayed"], true, "{again}");
    w.set_role("adm", "member").await;
    let (status, denied) = w.call_key("adm", "m_admin", args(), "a1").await;
    assert_eq!(status, 400, "{denied}");
    assert_eq!(error_text(&denied), "no access to this tenant", "{denied}");
    assert!(denied.get("replayed").is_none(), "{denied}");
    // With an editor role, `{ role: ["editor"] }` is a different rule: it is checked too.
    let (status, ed) = w.call_key("ed", "m_editor", args(), "e1").await;
    assert!(ok(status, &ed), "{ed}");
    w.set_role("ed", "viewer").await;
    let (_, denied) = w.call_key("ed", "m_editor", args(), "e1").await;
    assert_eq!(error_text(&denied), "no access to this tenant", "{denied}");
    // A project key replays its own result; a scoped key replays `member` for its tenant.
    for (who, name, key) in [("project", "m_project", "p1"), ("keyT", "m_member", "t1"), ("ana", "m_public", "u1")] {
        let args = if name == "m_member" { json!({"tenantId": "T"}) } else { json!({}) };
        let (status, first) = w.call_key(who, name, args.clone(), key).await;
        assert!(ok(status, &first), "{name}: {first}");
        let (_, again) = w.call_key(who, name, args, key).await;
        assert_eq!(again["replayed"], true, "{name}: {again}");
        assert_eq!(again["value"], first["value"], "{name}");
    }
    w.server.shutdown().await;
}

#[tokio::test]
async fn replay_of_custom_rejects_and_does_not_run_handler() {
    let before = vitral::metrics::counter(vitral::metrics::Counter::MutationReplayDeniedCustom);
    let w = World::start(Mode::Enforce).await;
    let args = || json!({"tenantId": "T"});
    let (status, first) = w.call_key("project", "m_custom_flag", args(), "c1").await;
    assert!(ok(status, &first), "{first}");
    assert_eq!(w.runs("custom_flag").await, 1);
    assert_eq!(w.log_lines("ran custom_flag").await, 1);
    let ws = WsClient::connect(&w.server.url).await.unwrap();
    // Twice: with the caller still allowed by the handler, and with the handler's guard already closed.
    for round in 0..2 {
        if round == 1 {
            w.seed("flags", "T:flag", json!({"deny": true})).await;
        }
        let (status, replay) = w.call_key("project", "m_custom_flag", args(), "c1").await;
        assert_eq!(status, 400, "round {round}: {replay}");
        assert_eq!(replay["status"], "error", "{replay}");
        assert_eq!(error_text(&replay), vitral::access::REPLAY_CUSTOM, "round {round}: {replay}");
        assert!(replay.get("replayed").is_none() && replay.get("value").is_none(), "{replay}");
        let over_ws = mutate_key(&ws, &format!("w{round}"), "m_custom_flag", args(), "c1").await;
        assert_eq!(over_ws["type"], "error", "round {round}: {over_ws}");
        assert_eq!(over_ws["message"], vitral::access::REPLAY_CUSTOM, "{over_ws}");
        assert!(over_ws.get("replayed").is_none(), "{over_ws}");
        assert_eq!(w.runs("custom_flag").await, 1, "round {round}: the replay wrote");
        assert_eq!(w.log_lines("ran custom_flag").await, 1, "round {round}: the replay ran the handler");
        assert_eq!(w.key_rows("c1").await, 1, "round {round}: the rejection deleted the key");
    }
    // Control: a fresh call does go through the handler's guard.
    let (status, fresh) = w.call_key("project", "m_custom_flag", args(), "c2").await;
    assert_eq!(status, 400, "{fresh}");
    assert_eq!(error_text(&fresh), "denied by the handler", "{fresh}");
    assert!(vitral::metrics::counter(vitral::metrics::Counter::MutationReplayDeniedCustom) >= before + 4);
    w.server.shutdown().await;
}

const REPLAY_SCENE: &str = r#"
mutation("seed", { args: { table: v.string(), doc: v.any() }, access: "project",
  handler: async (ctx, a) => { await ctx.db.insert(a.table, a.doc); return null; } });
mutation("unseed", { args: { table: v.string(), id: v.string(), tenantId: v.string() }, access: "project",
  handler: async (ctx, a) => { await ctx.db.delete(a.table, a.id, { tenantId: a.tenantId }); return null; } });
mutation("declared", { args: { tenantId: v.string() }, access: "member",
  handler: async (ctx, a) => ({ id: ctx.newId() }) });
mutation("opened", { args: { tenantId: v.string() }, access: { public: "test: open on purpose" },
  handler: async (ctx, a) => ({ id: ctx.newId() }) });
// No `access`: warn only. Keeps the usual replay (documented residual risk).
mutation("plain", { args: { tenantId: v.string() },
  handler: async (ctx, a) => ({ id: ctx.newId() }) });
"#;

#[tokio::test]
async fn replay_of_public_and_undeclared_unchanged_but_declared_rechecked_in_warn() {
    let (server, _dir) = start_scene(REPLAY_SCENE, Mode::Warn).await.unwrap();
    let base = http_base(&server.url);
    let project = apikeys::create(server.pool(), "proj").await.unwrap().plaintext;
    let ana = token("ana");
    let seed = |doc: Value| post(&base, "/api/mutation", Some(&project), json!({"path": "seed", "args": {"table": "members", "doc": doc}}));
    let (status, body) = seed(json!({"id": "T:ana", "tenantId": "T", "userId": uid("ana"), "role": "member"})).await;
    assert!(ok(status, &body), "{body}");
    let call = |name: &'static str, key: &'static str| {
        let (base, ana) = (base.clone(), ana.clone());
        async move {
            post(&base, "/api/mutation", Some(&ana), json!({"path": name, "args": {"tenantId": "T"}, "idempotencyKey": key})).await
        }
    };
    let mut firsts = Vec::new();
    for (name, key) in [("declared", "d"), ("opened", "o"), ("plain", "p")] {
        let (status, first) = call(name, key).await;
        assert!(ok(status, &first), "{name}: {first}");
        firsts.push(first);
    }
    let (status, body) = post(
        &base,
        "/api/mutation",
        Some(&project),
        json!({"path": "unseed", "args": {"table": "members", "id": "T:ana", "tenantId": "T"}}),
    )
    .await;
    assert!(ok(status, &body), "{body}");
    // Without the row: `declared` (declared access) is rechecked, in warn too.
    let (status, denied) = call("declared", "d").await;
    assert_eq!(status, 400, "{denied}");
    assert_eq!(error_text(&denied), "no access to this tenant", "{denied}");
    // `public` and the function without `access` (warn only) keep the replay.
    for (i, (name, key)) in [("opened", "o"), ("plain", "p")].into_iter().enumerate() {
        let (status, again) = call(name, key).await;
        assert!(ok(status, &again), "{name}: {again}");
        assert_eq!(again["replayed"], true, "{name}: {again}");
        assert_eq!(again["value"], firsts[i + 1]["value"], "{name}");
    }
    server.shutdown().await;
}

// ---------------------------------------------------------------------------------------------
// PR 1 review: `this`, engine helpers, routes in the scheduler, and declarations
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn handler_does_not_see_handler_entry_or_engine_helpers() {
    let w = World::start(Mode::Enforce).await;
    let (status, body) = w.call("query", "ana", "q_this", json!({})).await;
    assert!(ok(status, &body), "{body}");
    assert_eq!(body["value"], json!({"policy": "undefined", "run": "undefined", "http": "undefined"}));
    let (status, body) = w.call("query", "ana", "q_prelude", json!({})).await;
    assert!(ok(status, &body), "{body}");
    assert_eq!(body["value"]["seen"], json!(vec!["undefined"; 5]), "{body}");
    w.server.shutdown().await;
}

#[tokio::test]
async fn http_route_cannot_be_scheduled_or_put_in_cron() {
    let w = World::start(Mode::Enforce).await;
    let (status, body) = w.call("mutation", "project", "schedRoute", json!({})).await;
    assert_eq!(status, 400, "{body}");
    assert!(error_text(&body).contains("httpAction"), "{body}");
    w.server.shutdown().await;
    let src = r#"
httpAction({ path: "/h", method: "POST", access: "project", handler: async () => ({ status: 200, body: "ok" }) });
cronJobs().interval("hourly", { hours: 1 }, "http:POST /h", {});
"#;
    for mode in [Mode::Warn, Mode::Enforce] {
        let err = start_scene(src, mode).await.err().expect("a cron cannot call a route");
        assert!(err.contains("httpAction"), "{err}");
    }
}

#[test]
fn declarations_distinguished_from_what_an_action_may_do() {
    use vitral::cmd::Cmd;
    use vitral::db::is_declaration;

    let declarations = [
        Cmd::Register { kind: "query".into(), name: "f".into(), args: json!({}), returns: None, access: None, http: false },
        Cmd::DefineTable { table: "t".into(), fields: json!({}), strict: false, protected: false },
        Cmd::Cron { name: "c".into(), schedule: json!({}), func: "f".into(), args: json!({}) },
        Cmd::Migration { name: "m".into(), table: "t".into(), batch: 1 },
        Cmd::Index { table: "t".into(), name: "i".into(), fields: vec![] },
        Cmd::SearchIndex { table: "t".into(), field: "f".into(), language: Default::default(), filter_fields: vec![] },
        Cmd::VectorIndex { table: "t".into(), field: "f".into(), dimension: 3, filter_fields: vec![], kind: Default::default() },
        Cmd::HttpRoute { method: "GET".into(), path: "/x".into(), prefix: false },
    ];
    for cmd in &declarations {
        assert!(is_declaration(cmd), "{cmd:?} is a declaration");
    }
    for cmd in [Cmd::NewId, Cmd::IdentityUsed, Cmd::Now] {
        assert!(!is_declaration(&cmd), "{cmd:?} does not declare");
    }
}
