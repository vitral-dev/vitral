//! `scenes/members.ts` (docs/operations/members.md): who manages a tenant's members.
//! Only a project-wide key or an `admin` user of that tenant; nobody else (not even a scoped key,
//! not even for its own tenant). The members the scene creates are the ones `requireMember` reads
//! in another scene (`scenes/board.ts`), with a real JWT identity.

use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Value, json};
use vitral::apikeys;
use vitral::harness::{TestServer, WsClient};

static SEQ: AtomicUsize = AtomicUsize::new(0);

fn id() -> String {
    format!("m{}", SEQ.fetch_add(1, Ordering::SeqCst))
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
        "iss": "https://issuer.test",
        "aud": "vitral-test",
        "sub": sub,
        "exp": now + 3600,
        "iat": now,
    });
    jsonwebtoken::encode(
        &header,
        &claims,
        &jsonwebtoken::EncodingKey::from_ec_pem(pem).unwrap(),
    )
    .unwrap()
}

/// The `tokenIdentifier` the engine builds for the JWT of `sub`.
fn uid(sub: &str) -> String {
    format!("https://issuer.test|{sub}")
}

/// Callers with no identity or key: an anonymous httpAction and a job (action) call the public
/// mutation through `ctx.runMutation`; the job stores the error text in `probe_results`.
const PROBE: &str = r#"
httpAction({
  path: "/probe", method: "POST",
  access: { public: "test: anonymous webhook" },
  handler: async (ctx, req) => {
    try {
      await ctx.runMutation("memberAdd", await req.json());
      return { status: 200, body: { error: null } };
    } catch (e) {
      return { status: 200, body: { error: String(e && e.message) } };
    }
  },
});
mutation("probeStart", {
  access: { public: "test: starts the anonymous job" },
  args: { tenantId: v.string(), userId: v.string() },
  handler: async (ctx, args) => {
    await ctx.scheduler.runAt(ctx.now(), "probeJob", args, { idempotencyKey: "probe-1" });
  },
});
internalAction("probeJob", {
  args: { tenantId: v.string(), userId: v.string() },
  handler: async (ctx, args) => {
    let error = null;
    try { await ctx.runMutation("memberAdd", { ...args, role: "admin" }); }
    catch (e) { error = String(e && e.message); }
    await ctx.runMutation("probeRecord", { error });
  },
});
// Project-wide key only: writes a `members` row with the role as given, including a compound one
// like the one the console sync copies ("admin,member"), which `members.ts` never writes.
mutation("probeSeed", {
  access: { public: "test: seeds members; the handler requires the project key" },
  args: { tenantId: v.string(), userId: v.string(), role: v.string() },
  handler: async (ctx, args) => {
    const key = ctx.auth.serverKey();
    if (key === null || key.tenantId !== null) throw new Error("project key only");
    await ctx.db.insert("members", { id: "seed:" + args.userId, tenantId: args.tenantId, userId: args.userId, role: args.role });
  },
});
internalMutation("probeRecord", {
  args: { error: v.optional(v.string()) },
  handler: async (ctx, args) => {
    await ctx.db.insert("probe_results", { id: ctx.newId(), tenantId: "probe", error: args.error ?? null });
  },
});
"#;

fn http_base(ws: &str) -> String {
    ws.replacen("ws://", "http://", 1).trim_end_matches('/').to_string()
}

struct Env {
    server: TestServer,
    dir: std::path::PathBuf,
}

impl Env {
    async fn start() -> Self {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("vitral-members-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("members.ts"), include_str!("../../scenes/members.ts")).unwrap();
        // Another scene that uses requireMember: what gets added here is what it accepts.
        std::fs::write(dir.join("board.ts"), include_str!("../../scenes/board.ts")).unwrap();
        std::fs::write(dir.join("probe.ts"), PROBE).unwrap();
        std::fs::write(
            dir.join("auth.config.json"),
            include_str!("../fixtures/auth/auth.config.json"),
        )
        .unwrap();
        let server = TestServer::start(&dir, false).await.unwrap();
        Self { server, dir }
    }

    /// Project-wide key (the harness one).
    async fn project(&self) -> WsClient {
        WsClient::connect(&self.server.url).await.unwrap()
    }

    async fn scoped(&self, name: &str, tenant: &str) -> WsClient {
        let key = apikeys::create_scoped(self.server.pool(), name, Some(tenant))
            .await
            .unwrap();
        let client = WsClient::connect_anonymous(&self.server.url).await.unwrap();
        client.authenticate(Some(&key.plaintext)).await.unwrap();
        client
    }

    async fn user(&self, sub: &str) -> WsClient {
        let client = WsClient::connect_anonymous(&self.server.url).await.unwrap();
        client.authenticate(Some(&token(sub))).await.unwrap();
        client
    }

    async fn rows(&self, tenant: &str) -> Vec<(String, Option<String>)> {
        let docs: Vec<sqlx::types::Json<Value>> = sqlx::query_scalar(
            "SELECT data FROM documents WHERE table_name = 'members' AND tenant_id = $1 \
             ORDER BY id",
        )
        .bind(tenant)
        .fetch_all(self.server.pool())
        .await
        .unwrap();
        docs.into_iter()
            .map(|d| {
                (
                    d.0["userId"].as_str().unwrap().to_string(),
                    d.0["role"].as_str().map(str::to_string),
                )
            })
            .collect()
    }

    async fn total(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*)::bigint FROM documents WHERE table_name = 'members'")
            .fetch_one(self.server.pool())
            .await
            .unwrap()
    }

    async fn end(self) {
        self.server.shutdown().await;
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn call(c: &WsClient, func: &str, args: Value) -> Value {
    c.mutate(&id(), func, args).await.unwrap()
}

async fn ok(c: &WsClient, func: &str, args: Value) -> Value {
    let msg = call(c, func, args).await;
    assert_eq!(msg["type"], "mutation_ok", "{func}: {msg}");
    msg["result"].clone()
}

fn assert_denied(msg: &Value) {
    assert_eq!(msg["type"], "error", "expected a rejection: {msg}");
    let text = msg["message"].as_str().unwrap_or("");
    assert!(text.contains("no access"), "expected requireMember: {msg}");
}

async fn list(c: &WsClient, tenant: &str) -> Value {
    c.subscribe(&id(), "membersList", json!({"tenantId": tenant}))
        .await
        .unwrap()
}

/// A query from another scene (`scenes/board.ts`) that requires `requireMember`.
async fn completions(c: &WsClient, tenant: &str) -> Value {
    c.subscribe(&id(), "listTasks", json!({"tenantId": tenant}))
        .await
        .unwrap()
}

async fn add(c: &WsClient, tenant: &str, sub: &str, role: Option<&str>) -> Value {
    let mut args = json!({"tenantId": tenant, "userId": uid(sub)});
    if let Some(role) = role {
        args["role"] = json!(role);
    }
    call(c, "memberAdd", args).await
}

/// The project-wide key creates the first admin; that admin manages the rest.
#[tokio::test]
async fn key_creates_first_admin_and_admin_manages() {
    let env = Env::start().await;
    let key = env.project().await;
    let r = ok(&key, "memberAdd", json!({"tenantId": "A", "userId": uid("ana"), "role": "admin"})).await;
    assert_eq!(r["created"], true);
    assert_eq!(r["role"], "admin");
    assert_eq!(env.rows("A").await, vec![(uid("ana"), Some("admin".into()))]);

    let ana = env.user("ana").await;
    // No role: "member". Adding again without a role neither duplicates nor changes anything.
    let r = ok(&ana, "memberAdd", json!({"tenantId": "A", "userId": uid("beto")})).await;
    assert_eq!((r["created"].clone(), r["role"].clone()), (json!(true), json!("member")));
    let r = ok(&ana, "memberAdd", json!({"tenantId": "A", "userId": uid("beto")})).await;
    assert_eq!((r["created"].clone(), r["role"].clone()), (json!(false), json!("member")));
    assert_eq!(env.rows("A").await.len(), 2);
    // Adding again with a role updates the role; there is still a single row.
    let r = ok(&ana, "memberAdd", json!({"tenantId": "A", "userId": uid("beto"), "role": "editor"})).await;
    assert_eq!((r["created"].clone(), r["role"].clone()), (json!(false), json!("editor")));
    assert_eq!(
        env.rows("A").await,
        vec![(uid("ana"), Some("admin".into())), (uid("beto"), Some("editor".into()))]
    );
    // Role change.
    let r = ok(&ana, "memberSetRole", json!({"tenantId": "A", "userId": uid("beto"), "role": "viewer"})).await;
    assert_eq!(r["role"], "viewer");
    assert!(env.rows("A").await.contains(&(uid("beto"), Some("viewer".into()))));
    // Remove, and remove again (idempotent).
    let r = ok(&ana, "memberRemove", json!({"tenantId": "A", "userId": uid("beto")})).await;
    assert_eq!(r["removed"], true);
    let r = ok(&ana, "memberRemove", json!({"tenantId": "A", "userId": uid("beto")})).await;
    assert_eq!(r["removed"], false);
    assert_eq!(env.rows("A").await, vec![(uid("ana"), Some("admin".into()))]);
    // Changing the role of a non-member is an error, not an add.
    let msg = call(&ana, "memberSetRole", json!({"tenantId": "A", "userId": uid("zoe"), "role": "x"})).await;
    assert_eq!(msg["type"], "error", "{msg}");
    assert_eq!(env.rows("A").await.len(), 1);
    // An admin promotes another.
    ok(&ana, "memberAdd", json!({"tenantId": "A", "userId": uid("beto"), "role": "admin"})).await;
    assert!(env.rows("A").await.contains(&(uid("beto"), Some("admin".into()))));
    env.end().await;
}

/// A member without the admin role and a non-member manage nothing; the rejection writes nothing.
#[tokio::test]
async fn non_admin_member_and_outsider_cannot_manage() {
    let env = Env::start().await;
    let key = env.project().await;
    ok(&key, "memberAdd", json!({"tenantId": "A", "userId": uid("ana"), "role": "admin"})).await;
    ok(&key, "memberAdd", json!({"tenantId": "A", "userId": uid("beto"), "role": "member"})).await;
    ok(&key, "memberAdd", json!({"tenantId": "A", "userId": uid("dora")})).await;
    let before = env.rows("A").await;

    let beto = env.user("beto").await;
    let carlos = env.user("carlos").await;
    for c in [&beto, &carlos] {
        assert_denied(&add(c, "A", "eva", Some("member")).await);
        assert_denied(&add(c, "A", "eva", Some("admin")).await);
        assert_denied(&call(c, "memberSetRole", json!({"tenantId": "A", "userId": uid("dora"), "role": "admin"})).await);
        assert_denied(&call(c, "memberRemove", json!({"tenantId": "A", "userId": uid("dora")})).await);
        assert_denied(&call(c, "memberRemove", json!({"tenantId": "A", "userId": uid("ana")})).await);
    }
    assert_eq!(env.rows("A").await, before, "a rejection leaves nothing written");
    // A token with no membership anywhere can't manage an empty tenant either.
    assert_denied(&add(&carlos, "Z", "carlos", Some("admin")).await);
    assert!(env.rows("Z").await.is_empty());
    env.end().await;
}

/// Nobody adds or promotes themselves, or gets into a tenant they don't manage.
#[tokio::test]
async fn nobody_adds_themselves() {
    let env = Env::start().await;
    let key = env.project().await;
    ok(&key, "memberAdd", json!({"tenantId": "A", "userId": uid("ana"), "role": "admin"})).await;
    ok(&key, "memberAdd", json!({"tenantId": "A", "userId": uid("beto"), "role": "member"})).await;
    ok(&key, "memberAdd", json!({"tenantId": "B", "userId": uid("bruno"), "role": "admin"})).await;
    let (a, b) = (env.rows("A").await, env.rows("B").await);

    let carlos = env.user("carlos").await;
    let beto = env.user("beto").await;
    let ana = env.user("ana").await;
    // An outsider, in a tenant with an admin and in an empty one (bootstrap is not open).
    assert_denied(&add(&carlos, "A", "carlos", Some("admin")).await);
    assert_denied(&add(&carlos, "A", "carlos", None).await);
    assert_denied(&add(&carlos, "NEW", "carlos", Some("admin")).await);
    // A member raises their own role.
    assert_denied(&add(&beto, "A", "beto", Some("admin")).await);
    assert_denied(&call(&beto, "memberSetRole", json!({"tenantId": "A", "userId": uid("beto"), "role": "admin"})).await);
    // An admin of A in tenant B, on themselves and on someone else in B.
    assert_denied(&add(&ana, "B", "ana", Some("admin")).await);
    assert_denied(&add(&ana, "B", "carlos", None).await);
    assert_denied(&call(&ana, "memberRemove", json!({"tenantId": "B", "userId": uid("bruno")})).await);

    assert_eq!(env.rows("A").await, a);
    assert_eq!(env.rows("B").await, b);
    assert!(env.rows("NEW").await.is_empty());
    env.end().await;
}

/// A key scoped to a tenant doesn't manage members: neither another tenant's nor its own
/// tenant's (otherwise whoever holds it could appoint admins that outlive the key).
/// It does read its own tenant's list.
#[tokio::test]
async fn scoped_key_does_not_manage_members() {
    let env = Env::start().await;
    let key = env.project().await;
    ok(&key, "memberAdd", json!({"tenantId": "A", "userId": uid("ana"), "role": "admin"})).await;
    ok(&key, "memberAdd", json!({"tenantId": "B", "userId": uid("bruno"), "role": "admin"})).await;
    ok(&key, "memberAdd", json!({"tenantId": "B", "userId": uid("berta"), "role": "member"})).await;
    let (a, b) = (env.rows("A").await, env.rows("B").await);

    let only_b = env.scoped("only-b", "B").await;
    for tenant in ["A", "B"] {
        assert_denied(&add(&only_b, tenant, "carlos", Some("admin")).await);
        assert_denied(&add(&only_b, tenant, "carlos", None).await);
        assert_denied(&add(&only_b, tenant, "berta", Some("admin")).await);
        assert_denied(&call(&only_b, "memberSetRole", json!({"tenantId": tenant, "userId": uid("berta"), "role": "admin"})).await);
        assert_denied(&call(&only_b, "memberRemove", json!({"tenantId": tenant, "userId": uid("berta")})).await);
        // Nor can it remove the last admin (that exception is for the project key only).
        assert_denied(&call(&only_b, "memberRemove", json!({"tenantId": tenant, "userId": uid("bruno")})).await);
    }
    assert_eq!(env.rows("A").await, a);
    assert_eq!(env.rows("B").await, b);
    // Its own tenant's list yes; another's no.
    let listed = list(&only_b, "B").await;
    assert_eq!(listed["type"], "result", "{listed}");
    assert_eq!(listed["result"]["members"].as_array().unwrap().len(), 2);
    assert_denied(&list(&only_b, "A").await);
    env.end().await;
}

/// An httpAction without credentials and a job don't manage members: `not authenticated`, nothing
/// written. The project key does get through via `POST /api/mutation` (the bootstrap from the doc).
#[tokio::test]
async fn anonymous_and_job_cannot_manage_and_key_bootstraps_over_http() {
    let env = Env::start().await;
    let base = http_base(&env.server.url);
    let http = reqwest::Client::new();

    let body = json!({"tenantId": "A", "userId": uid("ana"), "role": "admin"});
    let res = http
        .post(format!("{base}/http/probe"))
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    let res: Value = serde_json::from_str(&res.text().await.unwrap()).unwrap();
    let err = res["error"].as_str().unwrap_or("");
    assert!(err.contains("not authenticated"), "{res}");
    assert_eq!(env.total().await, 0);

    let key = env.project().await;
    ok(&key, "probeStart", json!({"tenantId": "A", "userId": uid("ana")})).await;
    assert!(matches!(env.server.tick_job().await.unwrap(), vitral::jobs::JobTick::Ran));
    let recorded: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT data->>'error' FROM documents WHERE table_name = 'probe_results'",
    )
    .fetch_all(env.server.pool())
    .await
    .unwrap();
    assert_eq!(recorded.len(), 1);
    assert!(recorded[0].as_deref().unwrap_or("").contains("not authenticated"), "{recorded:?}");
    assert_eq!(env.total().await, 0);

    // Bootstrap: the app server, with a project key, over HTTP.
    let project = apikeys::create_scoped(env.server.pool(), "boot", None).await.unwrap();
    let res = http
        .post(format!("{base}/api/mutation"))
        .header("authorization", format!("Bearer {}", project.plaintext))
        .header("content-type", "application/json")
        .body(json!({"path": "memberAdd", "args": body}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 200);
    let res: Value = serde_json::from_str(&res.text().await.unwrap()).unwrap();
    assert_eq!(res["status"], "success", "{res}");
    assert_eq!(res["value"]["created"], true);
    assert_eq!(env.rows("A").await, vec![(uid("ana"), Some("admin".into()))]);
    env.end().await;
}

/// `membersList`: only that tenant's members, only for its members, and paginated.
#[tokio::test]
async fn list_is_per_tenant_and_only_for_its_members() {
    let env = Env::start().await;
    let key = env.project().await;
    ok(&key, "memberAdd", json!({"tenantId": "A", "userId": uid("ana"), "role": "admin"})).await;
    ok(&key, "memberAdd", json!({"tenantId": "A", "userId": uid("beto"), "role": "member"})).await;
    ok(&key, "memberAdd", json!({"tenantId": "A", "userId": uid("dora"), "role": "member"})).await;
    ok(&key, "memberAdd", json!({"tenantId": "B", "userId": uid("bruno"), "role": "admin"})).await;

    let users = |msg: &Value| -> Vec<String> {
        assert_eq!(msg["type"], "result", "{msg}");
        let mut out: Vec<String> = msg["result"]["members"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["userId"].as_str().unwrap().to_string())
            .collect();
        out.sort();
        out
    };
    let ana = env.user("ana").await;
    assert_eq!(users(&list(&ana, "A").await), vec![uid("ana"), uid("beto"), uid("dora")]);
    // A member without the admin role also sees it; a member of A doesn't see B; an outsider sees nothing.
    let beto = env.user("beto").await;
    assert_eq!(users(&list(&beto, "A").await), vec![uid("ana"), uid("beto"), uid("dora")]);
    assert_denied(&list(&beto, "B").await);
    assert_denied(&list(&env.user("carlos").await, "A").await);
    assert_eq!(users(&list(&key, "B").await), vec![uid("bruno")]);

    // Pages: two at a time, with no repeats or skips.
    let first = ana
        .subscribe(&id(), "membersList", json!({"tenantId": "A", "numItems": 2}))
        .await
        .unwrap();
    assert_eq!(first["result"]["isDone"], false, "{first}");
    let cursor = first["result"]["continueCursor"].as_str().unwrap().to_string();
    let second = ana
        .subscribe(&id(), "membersList", json!({"tenantId": "A", "numItems": 2, "cursor": cursor}))
        .await
        .unwrap();
    assert_eq!(second["result"]["isDone"], true, "{second}");
    let mut all = users(&first);
    all.extend(users(&second));
    all.sort();
    assert_eq!(all, vec![uid("ana"), uid("beto"), uid("dora")]);
    env.end().await;
}

/// What the scene adds is what another scene's `requireMember` accepts, with a real JWT;
/// removing the member revokes access.
#[tokio::test]
async fn added_member_passes_require_member_in_other_scene() {
    let env = Env::start().await;
    let key = env.project().await;
    ok(&key, "memberAdd", json!({"tenantId": "A", "userId": uid("ana"), "role": "admin"})).await;
    let ana = env.user("ana").await;
    let carlos = env.user("carlos").await;

    assert_denied(&completions(&carlos, "A").await);
    ok(&ana, "memberAdd", json!({"tenantId": "A", "userId": uid("carlos")})).await;
    let msg = completions(&carlos, "A").await;
    assert_eq!(msg["type"], "result", "{msg}");
    // Only in that tenant, and without being admin they can't manage.
    assert_denied(&completions(&carlos, "B").await);
    assert_denied(&add(&carlos, "A", "eva", None).await);
    // Promoted to admin, they can manage.
    ok(&ana, "memberSetRole", json!({"tenantId": "A", "userId": uid("carlos"), "role": "admin"})).await;
    ok(&carlos, "memberAdd", json!({"tenantId": "A", "userId": uid("eva")})).await;
    let eva = env.user("eva").await;
    assert_eq!(completions(&eva, "A").await["type"], "result");
    ok(&carlos, "memberRemove", json!({"tenantId": "A", "userId": uid("eva")})).await;
    assert_denied(&completions(&eva, "A").await);
    env.end().await;
}

/// A user can't leave the tenant without an admin; the project key can, and creates one again.
#[tokio::test]
async fn user_cannot_remove_or_demote_last_admin() {
    let env = Env::start().await;
    let key = env.project().await;
    ok(&key, "memberAdd", json!({"tenantId": "A", "userId": uid("ana"), "role": "admin"})).await;
    ok(&key, "memberAdd", json!({"tenantId": "A", "userId": uid("beto"), "role": "member"})).await;
    let ana = env.user("ana").await;
    let last_admin = |msg: &Value| {
        assert_eq!(msg["type"], "error", "{msg}");
        assert!(msg["message"].as_str().unwrap_or("").contains("last admin"), "{msg}");
    };
    last_admin(&call(&ana, "memberRemove", json!({"tenantId": "A", "userId": uid("ana")})).await);
    last_admin(&call(&ana, "memberSetRole", json!({"tenantId": "A", "userId": uid("ana"), "role": "member"})).await);
    last_admin(&add(&ana, "A", "ana", Some("member")).await);
    assert_eq!(
        env.rows("A").await,
        vec![(uid("ana"), Some("admin".into())), (uid("beto"), Some("member".into()))]
    );
    // With a second admin, ana can step down; then beto is the last.
    ok(&ana, "memberSetRole", json!({"tenantId": "A", "userId": uid("beto"), "role": "admin"})).await;
    ok(&ana, "memberSetRole", json!({"tenantId": "A", "userId": uid("ana"), "role": "member"})).await;
    let beto = env.user("beto").await;
    last_admin(&call(&beto, "memberRemove", json!({"tenantId": "A", "userId": uid("beto")})).await);
    // The key can leave it without an admin (tenant cleanup) and create one again.
    ok(&key, "memberRemove", json!({"tenantId": "A", "userId": uid("beto")})).await;
    assert_eq!(env.rows("A").await, vec![(uid("ana"), Some("member".into()))]);
    ok(&key, "memberAdd", json!({"tenantId": "A", "userId": uid("ana"), "role": "admin"})).await;
    assert_eq!(env.rows("A").await, vec![(uid("ana"), Some("admin".into()))]);
    env.end().await;
}

/// Invalid arguments fail with their message and write nothing; the positive control
/// shows they don't fail for some other reason.
#[tokio::test]
async fn invalid_args_do_not_write() {
    let env = Env::start().await;
    let key = env.project().await;
    let long = "x".repeat(300);
    let issuer_long = format!("https://issuer.test|{}", "x".repeat(600));
    // 200 × `é` (6 encoded characters each, ≈1200): the encoded id goes over 1024 even though userId is short.
    let encoded = format!("https://issuer.test|{}", "é".repeat(200));
    for (args, expected) in [
        (json!({"tenantId": "A", "userId": "ana", "role": "admin"}), "userId must be"),
        (json!({"tenantId": "A", "userId": " https://issuer.test|ana"}), "userId must be"),
        (json!({"tenantId": "A", "userId": issuer_long}), "userId must be"),
        (json!({"tenantId": "A", "userId": uid("ana"), "role": "ad min"}), "invalid role"),
        (json!({"tenantId": "A", "userId": uid("ana"), "role": ""}), "invalid role"),
        (json!({"tenantId": "A", "userId": 7}), "userId"),
        // The gate (`access: { role: ["admin"] }`) rejects an empty `tenantId` before the handler.
        (json!({"tenantId": "", "userId": uid("ana")}), "no access to this tenant"),
        (json!({"userId": uid("ana")}), "tenantId"),
        (json!({"tenantId": long, "userId": uid("ana")}), "tenantId too long"),
        (json!({"tenantId": "A", "userId": encoded}), "too long"),
    ] {
        let msg = call(&key, "memberAdd", args.clone()).await;
        assert_eq!(msg["type"], "error", "{args}: {msg}");
        let text = msg["message"].as_str().unwrap_or("");
        assert!(text.contains(expected), "{args}: expected “{expected}”, got {msg}");
    }
    assert_eq!(env.total().await, 0);
    // Positive control: the same tenant and user, well formed, do get added.
    let r = ok(&key, "memberAdd", json!({"tenantId": "A", "userId": uid("ana"), "role": "admin"})).await;
    assert_eq!(r["created"], true);
    assert_eq!(env.total().await, 1);
    env.end().await;
}

/// Two tenants with similar ids don't share a row: the id can't be forged with a `:`.
#[tokio::test]
async fn row_ids_do_not_clash_across_tenants() {
    let env = Env::start().await;
    let key = env.project().await;
    let user = "https://issuer.test|ana";
    ok(&key, "memberAdd", json!({"tenantId": "t1", "userId": user, "role": "admin"})).await;
    ok(&key, "memberAdd", json!({"tenantId": "t1:https", "userId": "//issuer.test|ana", "role": "member"})).await;
    assert_eq!(env.total().await, 2);
    assert_eq!(env.rows("t1").await.len(), 1);
    assert_eq!(env.rows("t1:https").await.len(), 1);
    env.end().await;
}

/// `role` is read as tokens: an admin with a compound role ("admin,member", from the console
/// sync) manages members and counts as another admin when the exact one is removed.
#[tokio::test]
async fn compound_admin_counts_as_another_admin() {
    let env = Env::start().await;
    let key = env.project().await;
    ok(&key, "memberAdd", json!({"tenantId": "A", "userId": uid("ana"), "role": "admin"})).await;
    ok(&key, "probeSeed", json!({"tenantId": "A", "userId": uid("comp"), "role": "admin,member"})).await;
    ok(&key, "probeSeed", json!({"tenantId": "A", "userId": uid("plain"), "role": "member,editor"})).await;

    // Removing the only exact `admin` works: the compound one is another admin.
    let ana = env.user("ana").await;
    let r = ok(&ana, "memberRemove", json!({"tenantId": "A", "userId": uid("ana")})).await;
    assert_eq!(r["removed"], true);
    // The compound one manages: it adds another member.
    let comp = env.user("comp").await;
    let r = ok(&comp, "memberAdd", json!({"tenantId": "A", "userId": uid("eva")})).await;
    assert_eq!(r["created"], true);
    // A token that isn't `admin` doesn't manage.
    let plain = env.user("plain").await;
    assert_denied(&add(&plain, "A", "zoe", None).await);
    // Now the compound one is the last admin: it can neither remove nor demote itself.
    let msg = call(&comp, "memberRemove", json!({"tenantId": "A", "userId": uid("comp")})).await;
    assert_eq!(msg["type"], "error", "{msg}");
    assert!(msg["message"].as_str().unwrap_or("").contains("last admin"), "{msg}");
    let msg = call(&comp, "memberSetRole", json!({"tenantId": "A", "userId": uid("comp"), "role": "member"})).await;
    assert_eq!(msg["type"], "error", "{msg}");
    assert!(msg["message"].as_str().unwrap_or("").contains("last admin"), "{msg}");
    assert!(env.rows("A").await.contains(&(uid("comp"), Some("admin,member".into()))));
    // The project key can.
    let r = ok(&key, "memberRemove", json!({"tenantId": "A", "userId": uid("comp")})).await;
    assert_eq!(r["removed"], true);
    env.end().await;
}
