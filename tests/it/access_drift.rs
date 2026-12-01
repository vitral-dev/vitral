//! An `access` that depends on `process.env` changes with `vitral env set` without Rust validating it
//! again: the call fails closed (`access changed…`), and so does an idempotent replay. Sets
//! `VITRAL_MASTER_KEY` in the process, once and always to the same value; no other `it` module uses
//! native auth or `vitral env` (see `tests/it/main.rs`).

use std::path::PathBuf;

use serde_json::{Value, json};
use vitral::access::Mode;
use vitral::apikeys;
use vitral::harness::TestServer;
use vitral::jobs::JobTick;

const AUTH: &str = include_str!("../fixtures/auth/auth.config.json");

const SCENE: &str = r#"
const MODE = process.env.DRIFT === "strict" ? "project" : "member";
query("drift", { args: { tenantId: v.string() }, access: MODE, handler: async () => "ran" });
mutation("mdrift", { args: { tenantId: v.string() }, access: MODE, handler: async (ctx) => ({ id: ctx.newId() }) });
// The routes: Rust validates "project"; with `DRIFT=strict` the scene builds something else (open, or without `access`).
const STRICT = process.env.DRIFT === "strict";
httpAction({ path: "/drift-public", method: "POST", access: STRICT ? { public: "opened by drift" } : "project",
  handler: async () => ({ status: 200, headers: {}, body: "ran" }) });
httpAction({ path: "/drift-none", method: "POST", access: STRICT ? undefined : "project",
  handler: async () => ({ status: 200, headers: {}, body: "ran" }) });
mutation("seed", { args: { table: v.string(), doc: v.any() }, access: "project",
  handler: async (ctx, a) => { await ctx.db.insert(a.table, a.doc); return null; } });
"#;

fn token(sub: &str) -> String {
    let pem = include_bytes!("../fixtures/auth/test-key.pem");
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::ES256);
    header.kid = Some("k1".into());
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let claims = json!({"iss": "https://issuer.test", "aud": "vitral-test", "sub": sub, "exp": now + 3600, "iat": now});
    jsonwebtoken::encode(&header, &claims, &jsonwebtoken::EncodingKey::from_ec_pem(pem).unwrap()).unwrap()
}

async fn post(base: &str, path: &str, bearer: &str, body: Value) -> (u16, Value) {
    let res = reqwest::Client::new()
        .post(format!("{base}{path}"))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {bearer}"))
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    let status = res.status().as_u16();
    (status, serde_json::from_slice(&res.bytes().await.unwrap()).unwrap_or(Value::Null))
}

#[tokio::test]
async fn access_that_changes_with_env_fails_closed() {
    master_key();
    let (dir, _cleanup) = scene_dir("a", SCENE);
    let server = TestServer::start_with(&dir, false, Mode::Warn).await.unwrap();
    let base = server.url.replacen("ws://", "http://", 1).trim_end_matches('/').to_string();
    let project = apikeys::create(server.pool(), "proj").await.unwrap().plaintext;
    let ana = token("ana");
    let member = json!({"id": "T:ana", "tenantId": "T", "userId": "https://issuer.test|ana", "role": "member"});
    let (status, body) = post(&base, "/api/mutation", &project, json!({"path": "seed", "args": {"table": "members", "doc": member}})).await;
    assert_eq!(status, 200, "{body}");
    // The routes, before the drift: the project key passes, anonymous does not.
    for route in ["drift-public", "drift-none"] {
        let (status, body) = route_post(&base, route, Some(&project)).await;
        assert_eq!((status, body.as_str()), (200, "ran"), "{route}");
        let (status, body) = route_post(&base, route, None).await;
        assert_eq!(status, 401, "{route}: {body}");
    }
    let args = json!({"tenantId": "T"});
    let (status, body) = post(&base, "/api/query", &ana, json!({"path": "drift", "args": args})).await;
    assert_eq!((status, &body["value"]), (200, &json!("ran")), "{body}");
    let (status, first) = post(
        &base, "/api/mutation", &ana,
        json!({"path": "mdrift", "args": args, "idempotencyKey": "k1"}),
    )
    .await;
    assert_eq!(status, 200, "{first}");

    // `vitral env set DRIFT strict`: the `access` the scene builds is no longer the one Rust validated.
    vitral::envvars::set(server.pool(), "DRIFT", "strict").await.unwrap();
    // The table notification may have installed it already: it does not matter who gets there first.
    server.engine.reload_env().await.unwrap();
    for (kind, name, who) in [("query", "drift", &ana), ("query", "drift", &project), ("mutation", "mdrift", &ana)] {
        let (status, body) = post(&base, &format!("/api/{kind}"), who, json!({"path": name, "args": args})).await;
        assert_eq!(status, 400, "{name}: {body}");
        let text = body["errorMessage"].as_str().unwrap_or("");
        assert!(text.contains("access changed"), "{name}: {text}");
    }
    // Routes do not apply a policy Rust did not validate either: anonymous callers do not get in through
    // `public` (nor through the missing `access`, which `warn` lets through), and the handler runs for nobody.
    for route in ["drift-public", "drift-none"] {
        for bearer in [None, Some(project.as_str())] {
            let (status, body) = route_post(&base, route, bearer).await;
            assert_eq!(status, 500, "{route} {}: {body}", bearer.is_some());
            assert!(!body.contains("ran"), "{route}: {body}");
        }
    }
    // The replay of an already stored mutation is not delivered under a policy Rust did not validate either.
    let (status, replay) = post(
        &base, "/api/mutation", &ana,
        json!({"path": "mdrift", "args": args, "idempotencyKey": "k1"}),
    )
    .await;
    assert_eq!(status, 400, "{replay}");
    assert!(replay["errorMessage"].as_str().unwrap_or("").contains("access changed"), "{replay}");
    assert!(replay.get("replayed").is_none(), "{replay}");
    server.shutdown().await;
}

async fn route_post(base: &str, route: &str, bearer: Option<&str>) -> (u16, String) {
    let mut req = reqwest::Client::new().post(format!("{base}/http/{route}")).body("{}");
    if let Some(bearer) = bearer {
        req = req.header("authorization", format!("Bearer {bearer}"));
    }
    let res = req.send().await.unwrap();
    (res.status().as_u16(), res.text().await.unwrap())
}

/// Removes the directory on drop.
struct Cleanup(PathBuf);
impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn scopeguard(path: PathBuf) -> Cleanup {
    Cleanup(path)
}

/// `vitral env set` encrypts with this key: it is process-wide, the same for every test.
fn master_key() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        std::env::set_var("VITRAL_MASTER_KEY", "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff");
    });
}

fn scene_dir(tag: &str, scene: &str) -> (PathBuf, Cleanup) {
    let dir = std::env::temp_dir().join(format!("vitral-access-drift-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("app.ts"), scene).unwrap();
    std::fs::write(dir.join("auth.config.json"), AUTH).unwrap();
    (dir.clone(), scopeguard(dir))
}

const JOB_SCENE: &str = r#"
const JMODE = process.env.JDRIFT === "strict" ? "project" : "member";
mutation("jdrift", { args: { tenantId: v.string(), tag: v.string() }, access: JMODE,
  handler: async (ctx, a) => { await ctx.db.insert("ran", { id: ctx.newId(), tenantId: a.tenantId, tag: a.tag }); return null; } });
mutation("jplain", { args: { tenantId: v.string(), tag: v.string() }, access: "member",
  handler: async (ctx, a) => { await ctx.db.insert("ran", { id: ctx.newId(), tenantId: a.tenantId, tag: a.tag }); return null; } });
mutation("jschedule", { args: { tenantId: v.string(), fn: v.string(), tag: v.string() }, access: "project",
  handler: async (ctx, a) => {
    await ctx.scheduler.runAt(ctx.now(), a.fn, { tenantId: a.tenantId, tag: a.tag });
    return null;
  } });
cronJobs().interval("jcron", { hours: 1 }, "jdrift", { tenantId: "T", tag: "cron" });
"#;

async fn ran_tags(server: &TestServer) -> Vec<String> {
    let mut tags: Vec<String> = sqlx::query_scalar(
        "SELECT data->>'tag' FROM documents WHERE table_name = 'ran' ORDER BY 1",
    )
    .fetch_all(server.pool())
    .await
    .unwrap();
    tags.sort();
    tags
}

/// A due turn of the `jcron` cron: the same row `crons::sync` leaves and the same job
/// `crons::tick` enqueues.
async fn due_cron_turn(server: &TestServer) {
    sqlx::query(
        "INSERT INTO crons (name, schedule, fn, args, next_run) \
         VALUES ('jcron', '{\"kind\":\"interval\",\"ms\":3600000}', 'jdrift', \
                 '{\"tenantId\":\"T\",\"tag\":\"cron\"}', now() - interval '1 minute') \
         ON CONFLICT (name) DO UPDATE SET next_run = EXCLUDED.next_run",
    )
    .execute(server.pool())
    .await
    .unwrap();
    assert_eq!(vitral::crons::tick(server.pool()).await.unwrap(), 1);
}

#[tokio::test]
async fn job_and_cron_with_changed_access_fail_closed() {
    master_key();
    let (dir, _cleanup) = scene_dir("jobs", JOB_SCENE);
    let server = TestServer::start(&dir, false).await.unwrap();
    let base = server.url.replacen("ws://", "http://", 1).trim_end_matches('/').to_string();
    let project = apikeys::create(server.pool(), "proj").await.unwrap().plaintext;
    let schedule = |tag: &str, func: &str| {
        let (base, project) = (base.clone(), project.clone());
        let args = json!({"path": "jschedule", "args": {"tenantId": "T", "fn": func, "tag": tag}});
        async move {
            let (status, body) = post(&base, "/api/mutation", &project, args).await;
            assert_eq!(status, 200, "{body}");
        }
    };

    // With no changes, a job scheduled by the scene and a cron turn run as before.
    schedule("sched-ok", "jdrift").await;
    assert_eq!(server.tick_job().await.unwrap(), JobTick::Ran);
    due_cron_turn(&server).await;
    assert_eq!(server.tick_job().await.unwrap(), JobTick::Ran);
    assert_eq!(ran_tags(&server).await, ["cron", "sched-ok"]);

    // `vitral env set JDRIFT strict`: the `access` the scene builds is no longer the one Rust validated.
    vitral::envvars::set(server.pool(), "JDRIFT", "strict").await.unwrap();
    server.engine.reload_env().await.unwrap();
    schedule("sched-plain", "jplain").await;
    sqlx::query("SELECT pg_sleep(0.01)").execute(server.pool()).await.unwrap();
    schedule("sched-drift", "jdrift").await;
    assert_eq!(server.tick_job().await.unwrap(), JobTick::Ran, "a mutation without drift keeps running");
    assert_eq!(server.tick_job().await.unwrap(), JobTick::Failed);
    let (status, attempts, error): (String, i32, Option<String>) = sqlx::query_as(
        "SELECT status, attempts, last_error FROM jobs WHERE name = 'jdrift' AND idempotency_key IS NULL AND status <> 'done'",
    )
    .fetch_one(server.pool())
    .await
    .unwrap();
    // It fails the usual way: one attempt used and back in the queue with its backoff.
    assert_eq!((status.as_str(), attempts), ("pending", 1));
    assert!(error.unwrap_or_default().contains("access changed"), "the job does not say why");
    // The cron turn: the same failure.
    due_cron_turn(&server).await;
    assert_eq!(server.tick_job().await.unwrap(), JobTick::Failed);
    let error: Option<String> =
        sqlx::query_scalar("SELECT last_error FROM jobs WHERE idempotency_key LIKE 'cron:%' AND attempts > 0")
            .fetch_one(server.pool())
            .await
            .unwrap();
    assert!(error.unwrap_or_default().contains("access changed"), "the cron does not say why");
    assert_eq!(ran_tags(&server).await, ["cron", "sched-ok", "sched-plain"], "the handler did not run");

    // With the earlier policy back, the same retried job runs.
    vitral::envvars::set(server.pool(), "JDRIFT", "lax").await.unwrap();
    server.engine.reload_env().await.unwrap();
    sqlx::query("UPDATE jobs SET run_at = now() WHERE status = 'pending'")
        .execute(server.pool())
        .await
        .unwrap();
    assert_eq!(server.tick_job().await.unwrap(), JobTick::Ran);
    assert_eq!(server.tick_job().await.unwrap(), JobTick::Ran);
    assert_eq!(ran_tags(&server).await, ["cron", "cron", "sched-drift", "sched-ok", "sched-plain"]);
    server.shutdown().await;
}

const ROUTE_SCENE: &str = r#"
internalMutation("rmark", { args: { tag: v.string() },
  handler: async (ctx, a) => { await ctx.db.insert("ran", { id: ctx.newId(), tenantId: "T", tag: a.tag }); return null; } });
httpAction({ path: "/x", method: "POST", access: "project",
  handler: async (ctx) => { await ctx.runMutation("rmark", { tag: "route" }); return { status: 200, body: "ok" }; } });
"#;

#[tokio::test]
async fn old_row_naming_http_route_does_not_run_or_retry() {
    master_key();
    let (dir, _cleanup) = scene_dir("route", ROUTE_SCENE);
    let server = TestServer::start(&dir, false).await.unwrap();
    // A row from before the scheduler rejected `http:`, with a key (it runs as an action), and a
    // route that no longer exists.
    for (name, key) in [("http:POST /x", "old-1"), ("http:GET /no-longer-exists", "old-2")] {
        sqlx::query(
            "INSERT INTO jobs (id, name, args, idempotency_key, run_at, status, attempts) \
             VALUES ($1, $2, '{}', $3, now() - interval '1 minute', 'pending', 0)",
        )
        .bind(uuid::Uuid::new_v4())
        .bind(name)
        .bind(key)
        .execute(server.pool())
        .await
        .unwrap();
    }
    // And a cron turn (a hand-written `crons` row: `sync` no longer leaves one declared like this).
    sqlx::query(
        "INSERT INTO crons (name, schedule, fn, args, next_run) \
         VALUES ('old', '{\"kind\":\"interval\",\"ms\":3600000}', 'http:POST /x', '{}', now() - interval '1 minute')",
    )
    .execute(server.pool())
    .await
    .unwrap();
    assert_eq!(vitral::crons::tick(server.pool()).await.unwrap(), 1);
    for _ in 0..3 {
        assert_eq!(server.tick_job().await.unwrap(), JobTick::Failed);
    }
    assert_eq!(server.tick_job().await.unwrap(), JobTick::Empty, "nothing left to retry");
    let rows: Vec<(String, String, i32, Option<String>)> =
        sqlx::query_as("SELECT name, status, attempts, last_error FROM jobs ORDER BY idempotency_key")
            .fetch_all(server.pool())
            .await
            .unwrap();
    assert_eq!(rows.len(), 3);
    for (name, status, attempts, error) in rows {
        assert_eq!((status.as_str(), attempts), ("failed", 1), "{name}");
        assert!(error.unwrap_or_default().contains("an http route cannot be scheduled"), "{name}");
    }
    assert!(ran_tags(&server).await.is_empty(), "the route ran as system");
    let steps: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM effects").fetch_one(server.pool()).await.unwrap();
    assert_eq!(steps, 0);
    server.shutdown().await;
}
