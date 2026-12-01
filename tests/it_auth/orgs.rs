//! `scenes/orgs/orgs.ts` (docs/operations/orgs.md): orgs, invitations and roles on top of `members`.
//! Every write in the scene lands its document, its `members` row and its `orgs_audit` row in a
//! single commit; if the audit fails, nothing remains. Runs against real Postgres with provider JWTs
//! (with `email` and `email_verified`); the native test uses native auth with refresh (E1).
//!
//! Every test takes the same lock: the native one sets `VITRAL_MASTER_KEY` in the process
//! environment, and no other test may read the environment meanwhile.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use vitral::apikeys;
use vitral::harness::{TestServer, WsClient};
use crate::support::env_lock as lock;

use crate::support as native;

static SEQ: AtomicUsize = AtomicUsize::new(0);

fn id() -> String {
    format!("o{}", SEQ.fetch_add(1, Ordering::SeqCst))
}

const ORGS: &str = include_str!("../../scenes/orgs/orgs.ts");
const BOARD: &str = include_str!("../../scenes/board.ts");
const MEMBERS: &str = include_str!("../../scenes/members.ts");
const AUTH_CONFIG: &str = include_str!("../fixtures/auth/auth.config.json");

/// The email hook the app defines: here it sends nothing.
const HOOK: &str = r#"
internalAction("orgs:sendInvitation", {
  args: {
    tenantId: v.string(), invitationId: v.string(), token: v.string(), email: v.string(),
    orgName: v.string(), inviterName: v.string(), role: v.string(), expiresAt: v.number(), resend: v.boolean(),
  },
  handler: async () => null,
});
"#;

/// Test helpers: `members` rows seeded with the project key (no audit, composite roles
/// allowed), many at once, and an anonymous webhook that calls `orgs:invite`.
const PROBE: &str = r#"
mutation("probeSeedMember", {
  access: "project",
  args: { tenantId: v.string(), userId: v.string(), role: v.string(), email: v.optional(v.string()) },
  handler: async (ctx, args) => {
    const row = { id: orgsMemberRowId(args.tenantId, args.userId), tenantId: args.tenantId, userId: args.userId, role: args.role };
    if (args.email !== undefined) row.email = args.email;
    await ctx.db.insert("members", row);
    return null;
  },
});
mutation("probeSeedMany", {
  access: "project",
  args: { tenantId: v.string(), n: v.number() },
  handler: async (ctx, args) => {
    for (let i = 0; i < args.n; i++) {
      const userId = "https://issuer.test|bulk" + i;
      await ctx.db.insert("members", { id: orgsMemberRowId(args.tenantId, userId), tenantId: args.tenantId, userId, role: "member" });
    }
    return null;
  },
});
httpAction({
  path: "/probe", method: "POST",
  access: { public: "test: anonymous webhook that invites" },
  handler: async (ctx, req) => {
    try {
      await ctx.runMutation("orgs:invite", await req.json());
      return { status: 200, body: { error: null } };
    } catch (e) {
      return { status: 200, body: { error: String(e && e.message) } };
    }
  },
});
"#;

/// Redefines `orgs_audit` (the last declaration wins): only the `setup` actor can write audit rows.
/// Every write by any other user fails on its last statement.
const FAIL_AUDIT: &str = r#"
defineTable("orgs_audit", {
  action: v.string(),
  actorUserId: v.literal("https://issuer.test|setup"),
  targetType: v.string(),
  targetId: v.string(),
  metadata: v.any(),
  createdAt: v.number(),
});
"#;

fn jwt(sub: &str, email: Option<&str>, verified: Option<Value>) -> String {
    let pem = include_bytes!("../fixtures/auth/test-key.pem");
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::ES256);
    header.kid = Some("k1".into());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut claims = json!({
        "iss": "https://issuer.test",
        "aud": "vitral-test",
        "sub": sub,
        "name": sub.to_uppercase(),
        "exp": now + 3600,
        "iat": now,
    });
    if let Some(email) = email {
        claims["email"] = json!(email);
    }
    if let Some(verified) = verified {
        claims["email_verified"] = verified;
    }
    jsonwebtoken::encode(
        &header,
        &claims,
        &jsonwebtoken::EncodingKey::from_ec_pem(pem).unwrap(),
    )
    .unwrap()
}

fn uid(sub: &str) -> String {
    format!("https://issuer.test|{sub}")
}

fn mail(sub: &str) -> String {
    format!("{sub}@example.test")
}

/// JS `encodeURIComponent`: keeps `A-Z a-z 0-9 - _ . ! ~ * ' ( )`.
fn uri_component(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

struct Env {
    server: TestServer,
    dir: std::path::PathBuf,
}

impl Env {
    fn dir() -> std::path::PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("vitral-orgs-{}-{n}-{}", std::process::id(), id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    async fn start_with(files: &[(&str, &str)]) -> Result<Self, String> {
        let dir = Self::dir();
        for (name, text) in files {
            std::fs::write(dir.join(name), text).unwrap();
        }
        match TestServer::start(&dir, false).await {
            Ok(server) => Ok(Self { server, dir }),
            Err(err) => {
                let _ = std::fs::remove_dir_all(&dir);
                Err(err)
            }
        }
    }

    /// The scene, another scene that uses `requireMember` (`board.ts`), the email hook and the probe.
    async fn start() -> Self {
        Self::start_with(&[
            ("orgs.ts", ORGS),
            ("board.ts", BOARD),
            ("orgs_hook.ts", HOOK),
            ("probe.ts", PROBE),
            ("auth.config.json", AUTH_CONFIG),
        ])
        .await
        .unwrap()
    }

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

    async fn with_token(&self, token: &str) -> WsClient {
        let client = WsClient::connect_anonymous(&self.server.url).await.unwrap();
        client.authenticate(Some(token)).await.unwrap();
        client
    }

    /// User with a verified `<sub>@example.test` email.
    async fn user(&self, sub: &str) -> WsClient {
        self.with_token(&jwt(sub, Some(&mail(sub)), Some(json!(true)))).await
    }

    async fn docs(&self, table: &str, tenant: &str) -> Vec<Value> {
        let docs: Vec<sqlx::types::Json<Value>> = sqlx::query_scalar(
            "SELECT data FROM documents WHERE table_name = $1 AND tenant_id = $2 ORDER BY id",
        )
        .bind(table)
        .bind(tenant)
        .fetch_all(self.server.pool())
        .await
        .unwrap();
        docs.into_iter().map(|d| d.0).collect()
    }

    async fn count(&self, sql: &str) -> i64 {
        sqlx::query_scalar::<_, i64>(sql).fetch_one(self.server.pool()).await.unwrap()
    }

    /// Rows of a document table, across the whole project.
    async fn total(&self, table: &str) -> i64 {
        sqlx::query_scalar("SELECT count(*)::bigint FROM documents WHERE table_name = $1")
            .bind(table)
            .fetch_one(self.server.pool())
            .await
            .unwrap()
    }

    /// The args of the `orgs:sendInvitation` jobs, in creation order.
    async fn mails(&self) -> Vec<Value> {
        let rows: Vec<sqlx::types::Json<Value>> = sqlx::query_scalar(
            "SELECT args FROM jobs WHERE name = 'orgs:sendInvitation' ORDER BY (args->>'expiresAt')::numeric, idempotency_key",
        )
        .fetch_all(self.server.pool())
        .await
        .unwrap();
        rows.into_iter().map(|r| r.0).collect()
    }

    /// The latest email for that invitation (the current token).
    async fn token_of(&self, invitation: &str) -> String {
        let keys: Vec<(String, sqlx::types::Json<Value>)> = sqlx::query_as(
            "SELECT idempotency_key, args FROM jobs WHERE name = 'orgs:sendInvitation' AND args->>'invitationId' = $1",
        )
        .bind(invitation)
        .fetch_all(self.server.pool())
        .await
        .unwrap();
        let (_, args) = keys
            .into_iter()
            .max_by_key(|(key, _)| key.rsplit(':').next().unwrap().parse::<u32>().unwrap())
            .expect("no email for the invitation");
        args.0["token"].as_str().unwrap().to_string()
    }

    /// (table, id) of each change in the commit.
    async fn changed(&self, commit: &Value) -> Vec<(String, String)> {
        let num = commit.as_i64().expect("numeric commit");
        let changed: Value = sqlx::query_scalar("SELECT changed FROM commits WHERE num = $1")
            .bind(num)
            .fetch_one(self.server.pool())
            .await
            .unwrap();
        let mut out: Vec<(String, String)> = changed
            .as_array()
            .unwrap()
            .iter()
            .map(|c| (c["table"].as_str().unwrap().to_string(), c["id"].as_str().unwrap().to_string()))
            .collect();
        out.sort();
        out
    }

    async fn end(self) {
        self.server.shutdown().await;
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn call(c: &WsClient, func: &str, args: Value) -> Value {
    c.mutate(&id(), func, args).await.unwrap()
}

/// The whole `mutation_ok` message (with `commit`).
async fn done(c: &WsClient, func: &str, args: Value) -> Value {
    let msg = call(c, func, args).await;
    assert_eq!(msg["type"], "mutation_ok", "{func}: {msg}");
    msg
}

async fn ok(c: &WsClient, func: &str, args: Value) -> Value {
    done(c, func, args).await["result"].clone()
}

async fn read(c: &WsClient, func: &str, args: Value) -> Value {
    c.subscribe(&id(), func, args).await.unwrap()
}

async fn read_ok(c: &WsClient, func: &str, args: Value) -> Value {
    let msg = read(c, func, args).await;
    assert_eq!(msg["type"], "result", "{func}: {msg}");
    msg["result"].clone()
}

fn fails_with(msg: &Value, text: &str) {
    assert_eq!(msg["type"], "error", "expected “{text}”: {msg}");
    let got = msg["message"].as_str().unwrap_or("");
    assert!(got.contains(text), "expected “{text}”, got {msg}");
}

fn tables(changed: &[(String, String)]) -> Vec<String> {
    let mut out: Vec<String> = changed.iter().map(|(t, _)| t.clone()).collect();
    out.sort();
    out
}

async fn create(c: &WsClient, name: &str, slug: &str) -> String {
    let r = ok(c, "orgs:create", json!({"name": name, "slug": slug})).await;
    r["orgId"].as_str().unwrap().to_string()
}

async fn invite(c: &WsClient, org: &str, email: &str, role: &str) -> String {
    let r = ok(c, "orgs:invite", json!({"tenantId": org, "email": email, "role": role})).await;
    r["invitationId"].as_str().unwrap().to_string()
}

async fn seed(key: &WsClient, org: &str, sub: &str, role: &str) {
    ok(key, "probeSeedMember", json!({"tenantId": org, "userId": uid(sub), "role": role, "email": mail(sub)})).await;
}

async fn role_of(env: &Env, org: &str, sub: &str) -> Option<String> {
    env.docs("members", org)
        .await
        .into_iter()
        .find(|d| d["userId"] == uid(sub))
        .map(|d| d["role"].as_str().unwrap_or("").to_string())
}

// ---------------------------------------------------------------------------------------------

/// Create, invite, accept, change role, transfer and delete: each is one commit with its
/// document, its `members` row and its `orgs_audit` row. The new member passes another
/// scene's `requireMember`.
#[tokio::test]
async fn each_write_and_its_audit_share_one_commit() {
    let _lock = lock().lock().await;
    let env = Env::start().await;
    let ana = env.user("ana").await;

    let msg = done(&ana, "orgs:create", json!({"name": "  Acme  ", "slug": "acme"})).await;
    let org = msg["result"]["orgId"].as_str().unwrap().to_string();
    assert!(org.starts_with("org_") && org.len() <= 64, "{org}");
    assert!(org.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'), "{org}");
    let row_id = format!("{}:{}", uri_component(&org), uri_component(&uid("ana")));
    assert_eq!(
        env.changed(&msg["commit"]).await,
        vec![
            ("members".to_string(), row_id.clone()),
            ("orgs".to_string(), org.clone()),
            ("orgs_audit".to_string(), env.docs("orgs_audit", &org).await[0]["id"].as_str().unwrap().to_string()),
        ]
    );
    let members = env.docs("members", &org).await;
    assert_eq!(members.len(), 1);
    assert_eq!(members[0]["id"], row_id.as_str(), "same id as members.ts");
    assert_eq!(members[0]["role"], "owner");
    assert_eq!(members[0]["email"], "ana@example.test");
    assert_eq!(members[0]["name"], "ANA");
    let orgs = env.docs("orgs", &org).await;
    assert_eq!(orgs[0]["name"], "Acme");
    assert_eq!(orgs[0]["slug"], "acme");
    let audit = env.docs("orgs_audit", &org).await;
    assert_eq!(audit[0]["action"], "organization.created");
    assert_eq!(audit[0]["actorUserId"], uid("ana"));
    assert_eq!(audit[0]["metadata"], json!({"slug": "acme"}));

    // Invite: the invitation, the job and the audit row in the same commit.
    let msg = done(&ana, "orgs:invite", json!({"tenantId": org, "email": "Beto@Example.test ", "role": "member"})).await;
    let inv = msg["result"]["invitationId"].as_str().unwrap().to_string();
    let changed = env.changed(&msg["commit"]).await;
    assert_eq!(tables(&changed), vec!["orgs_audit", "orgs_invitations"]);
    assert!(changed.contains(&("orgs_invitations".to_string(), inv.clone())));
    let mails = env.mails().await;
    assert_eq!(mails.len(), 1);
    assert_eq!(mails[0]["email"], "beto@example.test");
    assert_eq!(mails[0]["orgName"], "Acme");
    assert_eq!(mails[0]["inviterName"], "ANA");
    assert_eq!(mails[0]["role"], "member");
    assert_eq!(mails[0]["resend"], false);
    let token = env.token_of(&inv).await;
    assert_eq!(token.len(), 32);

    // Beto does not pass board.ts's `requireMember` yet.
    let beto = env.user("beto").await;
    fails_with(&read(&beto, "listTasks", json!({"tenantId": org})).await, "no access");

    // Accept: the invitation, the members row and the audit row.
    let msg = done(&beto, "orgs:acceptInvitation", json!({"tenantId": org, "invitationId": inv, "token": token})).await;
    assert_eq!(msg["result"], json!({"orgId": org, "role": "member"}));
    let beto_row = format!("{}:{}", uri_component(&org), uri_component(&uid("beto")));
    let changed = env.changed(&msg["commit"]).await;
    assert_eq!(tables(&changed), vec!["members", "orgs_audit", "orgs_invitations"]);
    assert!(changed.contains(&("members".to_string(), beto_row.clone())));
    assert!(changed.contains(&("orgs_invitations".to_string(), inv.clone())));
    assert_eq!(read(&beto, "listTasks", json!({"tenantId": org})).await["type"], "result");

    // Change the role.
    let msg = done(&ana, "orgs:setRole", json!({"tenantId": org, "userId": uid("beto"), "role": "admin"})).await;
    assert_eq!(msg["result"]["changed"], true);
    let changed = env.changed(&msg["commit"]).await;
    assert_eq!(tables(&changed), vec!["members", "orgs_audit"]);
    assert!(changed.contains(&("members".to_string(), beto_row.clone())));
    // Same role: no write and no audit.
    let before = env.total("orgs_audit").await;
    let r = ok(&ana, "orgs:setRole", json!({"tenantId": org, "userId": uid("beto"), "role": "admin"})).await;
    assert_eq!(r["changed"], false);
    assert_eq!(env.total("orgs_audit").await, before);

    // Transfer: two members rows and two audit rows.
    let msg = done(&ana, "orgs:transferOwnership", json!({"tenantId": org, "userId": uid("beto")})).await;
    let changed = env.changed(&msg["commit"]).await;
    assert_eq!(tables(&changed), vec!["members", "members", "orgs_audit", "orgs_audit"]);
    assert_eq!(role_of(&env, &org, "beto").await.as_deref(), Some("owner"));
    assert_eq!(role_of(&env, &org, "ana").await.as_deref(), Some("admin"));

    // Delete: the org, the members rows and the audit row; a pending invitation is revoked.
    let pending = invite(&beto, &org, "carla@example.test", "member").await;
    fails_with(&call(&ana, "orgs:delete", json!({"tenantId": org})).await, "no access");
    let msg = done(&beto, "orgs:delete", json!({"tenantId": org})).await;
    assert_eq!(msg["result"], json!({"deleted": true, "members": 2}));
    let changed = env.changed(&msg["commit"]).await;
    assert_eq!(tables(&changed), vec!["members", "members", "orgs", "orgs_audit", "orgs_invitations"]);
    assert!(env.docs("members", &org).await.is_empty());
    assert!(env.docs("orgs", &org).await.is_empty());
    let invs = env.docs("orgs_invitations", &org).await;
    let status = |id: &str| invs.iter().find(|d| d["id"] == id).unwrap()["status"].clone();
    assert_eq!(status(&pending), "revoked");
    assert_eq!(status(&inv), "accepted", "the history remains");
    let actions: Vec<String> = env
        .docs("orgs_audit", &org)
        .await
        .iter()
        .map(|d| d["action"].as_str().unwrap().to_string())
        .collect();
    for action in [
        "organization.created",
        "member.invited",
        "invitation.accepted",
        "member.role_changed",
        "organization.deleted",
    ] {
        assert!(actions.contains(&action.to_string()), "{action}: {actions:?}");
    }
    fails_with(&read(&beto, "listTasks", json!({"tenantId": org})).await, "no access");
    env.end().await;
}

/// If the audit row cannot be written, the whole mutation fails and nothing remains: no org,
/// no members row, no job, and no invitation status change.
#[tokio::test]
async fn failed_audit_leaves_nothing() {
    let _lock = lock().lock().await;
    let env = Env::start_with(&[
        ("orgs.ts", ORGS),
        ("orgs_hook.ts", HOOK),
        ("probe.ts", PROBE),
        ("zz_fail.ts", FAIL_AUDIT),
        ("auth.config.json", AUTH_CONFIG),
    ])
    .await
    .unwrap();
    let key = env.project().await;
    let setup = env.user("setup").await;
    let org = create(&setup, "Setup", "setup").await;
    let inv = invite(&setup, &org, "carla@example.test", "member").await;
    let token = env.token_of(&inv).await;
    seed(&key, &org, "ana", "owner").await;
    seed(&key, &org, "beto", "member").await;

    let snapshot = || async {
        (
            env.total("orgs").await,
            env.total("members").await,
            env.total("orgs_invitations").await,
            env.total("orgs_audit").await,
            env.count("SELECT count(*)::bigint FROM jobs").await,
        )
    };
    let before = snapshot().await;

    let ana = env.user("ana").await;
    let carla = env.user("carla").await;
    // Each one fails on its last statement: the `orgs_audit` insert.
    let audit_fails = "orgs_audit.actorUserId";
    fails_with(&call(&ana, "orgs:create", json!({"name": "Other", "slug": "other"})).await, audit_fails);
    fails_with(
        &call(&ana, "orgs:invite", json!({"tenantId": org, "email": "dora@example.test", "role": "member"})).await,
        audit_fails,
    );
    fails_with(
        &call(&carla, "orgs:acceptInvitation", json!({"tenantId": org, "invitationId": inv, "token": token})).await,
        audit_fails,
    );
    fails_with(
        &call(&ana, "orgs:setRole", json!({"tenantId": org, "userId": uid("beto"), "role": "admin"})).await,
        audit_fails,
    );

    assert_eq!(snapshot().await, before);
    let invs = env.docs("orgs_invitations", &org).await;
    assert_eq!(invs[0]["status"], "pending");
    assert!(invs[0].get("acceptedBy").is_none());
    assert_eq!(role_of(&env, &org, "beto").await.as_deref(), Some("member"));
    assert_eq!(role_of(&env, &org, "carla").await, None);
    assert!(env.count("SELECT count(*)::bigint FROM documents WHERE table_name = 'orgs' AND data->>'slug' = 'other'").await == 0);

    // Positive control: the actor that can write audit rows succeeds.
    ok(&setup, "orgs:setRole", json!({"tenantId": org, "userId": uid("beto"), "role": "admin"})).await;
    assert_eq!(role_of(&env, &org, "beto").await.as_deref(), Some("admin"));
    env.end().await;
}

/// Without the `orgs:sendInvitation` hook, inviting fails (`function not registered`) and writes nothing.
#[tokio::test]
async fn invite_without_email_hook_writes_nothing() {
    let _lock = lock().lock().await;
    let env = Env::start_with(&[("orgs.ts", ORGS), ("auth.config.json", AUTH_CONFIG)])
        .await
        .unwrap();
    let ana = env.user("ana").await;
    let org = create(&ana, "Acme", "acme").await;
    let audit = env.total("orgs_audit").await;
    let msg = call(&ana, "orgs:invite", json!({"tenantId": org, "email": "beto@example.test", "role": "member"})).await;
    fails_with(&msg, "function not registered");
    assert_eq!(env.total("orgs_invitations").await, 0);
    assert_eq!(env.total("orgs_audit").await, audit);
    assert_eq!(env.count("SELECT count(*)::bigint FROM jobs").await, 0);
    env.end().await;
}

/// `orgs.ts` alongside `members.ts` fails to start, in either file order.
#[tokio::test]
async fn orgs_does_not_load_with_members() {
    let _lock = lock().lock().await;
    for (first, second) in [("a_members.ts", "b_orgs.ts"), ("b_members.ts", "a_orgs.ts")] {
        let (members_name, orgs_name) = (first, second);
        let err = match Env::start_with(&[
            (members_name, MEMBERS),
            (orgs_name, ORGS),
            ("auth.config.json", AUTH_CONFIG),
        ])
        .await
        {
            Ok(env) => {
                env.end().await;
                panic!("started with both members.ts and orgs.ts");
            }
            Err(err) => err,
        };
        assert!(err.contains("orgs.ts replaces members.ts"), "{err}");
    }
}

/// The role matrix: who can change whose role, to what, and who can remove whom. Each allowed
/// change is undone with the project key before the next case.
#[tokio::test]
async fn permission_matrix() {
    let _lock = lock().lock().await;
    let env = Env::start().await;
    let key = env.project().await;
    let ana = env.user("ana").await;
    let org = create(&ana, "Acme", "acme").await;
    // Actors: ana (owner), alba (admin), mia (member). Targets: olga (owner), adri (admin), memo (member).
    for (sub, role) in [("alba", "admin"), ("mia", "member"), ("olga", "owner"), ("adri", "admin"), ("memo", "member")] {
        seed(&key, &org, sub, role).await;
    }
    let actors = [("ana", "owner", env.user("ana").await), ("alba", "admin", env.user("alba").await), ("mia", "member", env.user("mia").await)];
    let targets = [("olga", "owner"), ("adri", "admin"), ("memo", "member")];
    let roles = ["owner", "admin", "member"];

    for (actor, actor_role, client) in &actors {
        for (target, target_role) in targets {
            for new_role in roles {
                let allowed = match *actor_role {
                    "owner" => true,
                    "admin" => target_role != "owner" && new_role != "owner",
                    _ => false,
                };
                let msg = call(client, "orgs:setRole", json!({"tenantId": org, "userId": uid(target), "role": new_role})).await;
                let case = format!("{actor}({actor_role}) {target}({target_role}) → {new_role}");
                if allowed {
                    assert_eq!(msg["type"], "mutation_ok", "{case}: {msg}");
                    assert_eq!(role_of(&env, &org, target).await.as_deref(), Some(new_role), "{case}");
                    ok(&key, "orgs:setRole", json!({"tenantId": org, "userId": uid(target), "role": target_role})).await;
                } else {
                    assert_eq!(msg["type"], "error", "{case}: {msg}");
                    let text = msg["message"].as_str().unwrap_or("");
                    if *actor_role == "member" {
                        assert!(text.contains("no access"), "{case}: {msg}");
                    } else {
                        assert!(text.contains("only an owner"), "{case}: {msg}");
                    }
                    assert_eq!(role_of(&env, &org, target).await.as_deref(), Some(target_role), "{case}");
                }
            }
            let allowed = match *actor_role {
                "owner" => true,
                "admin" => target_role != "owner",
                _ => false,
            };
            let msg = call(client, "orgs:removeMember", json!({"tenantId": org, "userId": uid(target)})).await;
            let case = format!("{actor}({actor_role}) removes {target}({target_role})");
            if allowed {
                assert_eq!(msg["type"], "mutation_ok", "{case}: {msg}");
                assert_eq!(role_of(&env, &org, target).await, None, "{case}");
                seed(&key, &org, target, target_role).await;
            } else {
                assert_eq!(msg["type"], "error", "{case}: {msg}");
                assert_eq!(role_of(&env, &org, target).await.as_deref(), Some(target_role), "{case}");
            }
        }
        // Invite: only an owner can grant the owner role; a member cannot invite.
        for role in roles {
            let email = format!("{actor}-{role}@example.test");
            let msg = call(client, "orgs:invite", json!({"tenantId": org, "email": email, "role": role})).await;
            let allowed = match *actor_role {
                "owner" => true,
                "admin" => role != "owner",
                _ => false,
            };
            assert_eq!(msg["type"] == "mutation_ok", allowed, "{actor} invites {role}: {msg}");
        }
        // Org reads and writes by role.
        let get = read(client, "orgs:get", json!({"tenantId": org})).await;
        assert_eq!(get["result"]["role"], *actor_role, "{get}");
        let perms = read_ok(client, "orgs:myPermissions", json!({"tenantId": org})).await;
        assert_eq!(perms["role"], *actor_role);
        let expected_assignable = match *actor_role {
            "owner" => json!(["owner", "admin", "member"]),
            "admin" => json!(["admin", "member"]),
            _ => json!([]),
        };
        assert_eq!(perms["assignable"], expected_assignable);
        assert_eq!(perms["permissions"].as_array().unwrap().iter().any(|p| p == "organization:delete"), *actor_role == "owner");
        let admin_or_owner = *actor_role != "member";
        assert_eq!(read(client, "orgs:audit", json!({"tenantId": org})).await["type"] == "result", admin_or_owner);
        assert_eq!(read(client, "orgs:invitations", json!({"tenantId": org})).await["type"] == "result", admin_or_owner);
        assert_eq!(read(client, "orgs:members", json!({"tenantId": org})).await["type"], "result");
        let msg = call(client, "orgs:update", json!({"tenantId": org, "name": format!("Acme {actor}")})).await;
        assert_eq!(msg["type"] == "mutation_ok", admin_or_owner, "{msg}");
        let msg = call(client, "orgs:transferOwnership", json!({"tenantId": org, "userId": uid("memo")})).await;
        if *actor_role != "owner" {
            fails_with(&msg, "no access");
        } else {
            assert_eq!(msg["type"], "mutation_ok", "{msg}");
            assert_eq!(role_of(&env, &org, "memo").await.as_deref(), Some("owner"));
            assert_eq!(role_of(&env, &org, "ana").await.as_deref(), Some("admin"));
            // Undo: memo goes back to member and ana to owner.
            ok(&key, "orgs:setRole", json!({"tenantId": org, "userId": uid("memo"), "role": "member"})).await;
            ok(&key, "orgs:setRole", json!({"tenantId": org, "userId": uid("ana"), "role": "owner"})).await;
        }
    }
    // An admin cannot delete the org.
    fails_with(&call(&actors[1].2, "orgs:delete", json!({"tenantId": org})).await, "no access");

    // A key scoped to the org reads as a member and cannot write.
    let scoped = env.scoped("org-only", &org).await;
    assert_eq!(read_ok(&scoped, "orgs:get", json!({"tenantId": org})).await["role"], "member");
    assert_eq!(read(&scoped, "orgs:members", json!({"tenantId": org})).await["type"], "result");
    fails_with(&read(&scoped, "orgs:invitations", json!({"tenantId": org})).await, "no access");
    fails_with(&read(&scoped, "orgs:audit", json!({"tenantId": org})).await, "no access");
    fails_with(&call(&scoped, "orgs:invite", json!({"tenantId": org, "email": "x@example.test", "role": "member"})).await, "no access");
    fails_with(&call(&scoped, "orgs:setRole", json!({"tenantId": org, "userId": uid("memo"), "role": "admin"})).await, "no access");
    fails_with(&call(&scoped, "orgs:leave", json!({"tenantId": org})).await, "a user is required");
    fails_with(&call(&scoped, "orgs:create", json!({"name": "K", "slug": "k"})).await, "no access");
    // The project key acts as owner with actor `server`; it cannot create orgs.
    let r = ok(&key, "orgs:invite", json!({"tenantId": org, "email": "srv@example.test", "role": "owner"})).await;
    let inv = r["invitationId"].as_str().unwrap();
    let audit = env.docs("orgs_audit", &org).await;
    let row = audit.iter().find(|d| d["targetId"] == inv).unwrap();
    assert_eq!(row["actorUserId"], "server");
    fails_with(&call(&key, "orgs:create", json!({"name": "K", "slug": "k"})).await, "a user is required");
    // An outsider can neither read nor write anything.
    let zoe = env.user("zoe").await;
    fails_with(&read(&zoe, "orgs:get", json!({"tenantId": org})).await, "no access");
    fails_with(&read(&zoe, "orgs:members", json!({"tenantId": org})).await, "no access");
    fails_with(&call(&zoe, "orgs:invite", json!({"tenantId": org, "email": "zoe@example.test", "role": "member"})).await, "no access");
    fails_with(&call(&zoe, "orgs:leave", json!({"tenantId": org})).await, "no access");
    // An anonymous webhook cannot invite.
    let base = env.server.url.replacen("ws://", "http://", 1).trim_end_matches('/').to_string();
    let res = reqwest::Client::new()
        .post(format!("{base}/http/probe"))
        .header("content-type", "application/json")
        .body(json!({"tenantId": org, "email": "anon@example.test", "role": "member"}).to_string())
        .send()
        .await
        .unwrap();
    let res: Value = serde_json::from_str(&res.text().await.unwrap()).unwrap();
    assert!(res["error"].as_str().unwrap_or("").contains("not authenticated"), "{res}");
    assert_eq!(
        env.count("SELECT count(*)::bigint FROM documents WHERE table_name = 'orgs_invitations' AND data->>'email' = 'anon@example.test'").await,
        0
    );
    env.end().await;
}

/// Invitations: secret, expiry, single use, resend, revoke, decline and the accepting user's
/// verified email. The secret lives only in the job args.
#[tokio::test]
async fn invitations() {
    let _lock = lock().lock().await;
    let env = Env::start().await;
    let ana = env.user("ana").await;
    let org = create(&ana, "Acme", "acme").await;
    let a = invite(&ana, &org, "beto@example.test", "member").await;
    let b = invite(&ana, &org, "carla@example.test", "admin").await;
    let (ta, tb) = (env.token_of(&a).await, env.token_of(&b).await);
    let beto = env.user("beto").await;
    let accept = |inv: &str, token: &str| json!({"tenantId": org, "invitationId": inv, "token": token});

    // The wrong secret, the right one with another id, or another org: same error.
    for args in [
        accept(&a, &tb),
        accept(&b, &ta),
        accept(&a, &"0".repeat(32)),
        accept(&a, ""),
        accept("missing", &ta),
        json!({"tenantId": "org_other", "invitationId": a, "token": ta}),
    ] {
        fails_with(&call(&beto, "orgs:acceptInvitation", args.clone()).await, "invalid invitation");
        fails_with(&read(&beto, "orgs:invitationPreview", args).await, "invalid invitation");
    }

    // The preview with the right secret.
    let preview = read_ok(&beto, "orgs:invitationPreview", accept(&a, &ta)).await;
    assert_eq!(preview["orgName"], "Acme");
    assert_eq!(preview["role"], "member");
    assert_eq!(preview["inviterName"], "ANA");
    assert_eq!(preview["status"], "pending");
    assert_eq!(preview["emailMatches"], true);
    let carla = env.user("carla").await;
    assert_eq!(read_ok(&carla, "orgs:invitationPreview", accept(&a, &ta)).await["emailMatches"], false);

    // Email that does not match, unverified, missing `email_verified`, or false.
    fails_with(&call(&carla, "orgs:acceptInvitation", accept(&a, &ta)).await, "the email does not match the invitation");
    for verified in [None, Some(json!(false)), Some(json!("true"))] {
        let c = env.with_token(&jwt("beto2", Some("beto@example.test"), verified.clone())).await;
        fails_with(&call(&c, "orgs:acceptInvitation", accept(&a, &ta)).await, "email not verified");
        assert_eq!(read_ok(&c, "orgs:invitationPreview", accept(&a, &ta)).await["emailMatches"], false);
    }
    let nomail = env.with_token(&jwt("nobody", None, None)).await;
    fails_with(&call(&nomail, "orgs:acceptInvitation", accept(&a, &ta)).await, "the email does not match");

    // My invitations: by verified email, without the secret.
    let mine = read_ok(&beto, "orgs:myInvitations", json!({})).await;
    assert_eq!(mine.as_array().unwrap().len(), 1);
    assert_eq!(mine[0]["invitationId"], a.as_str());
    assert_eq!(mine[0]["orgName"], "Acme");
    assert!(mine[0].get("token").is_none() && mine[0].get("tokenHash").is_none());

    // Expired: the deadline moves into the past.
    sqlx::query(
        "UPDATE documents SET data = jsonb_set(data, '{expiresAt}', to_jsonb(1000)) WHERE table_name = 'orgs_invitations' AND id = $1",
    )
    .bind(&b)
    .execute(env.server.pool())
    .await
    .unwrap();
    fails_with(&call(&carla, "orgs:acceptInvitation", accept(&b, &tb)).await, "invitation expired");
    let preview = read_ok(&carla, "orgs:invitationPreview", accept(&b, &tb)).await;
    assert_eq!(preview["expiresAt"], 1000);
    // An expired invitation does not block another for the same email (it becomes `expired`).
    let b2 = invite(&ana, &org, "carla@example.test", "member").await;
    assert_eq!(env.docs("orgs_invitations", &org).await.iter().find(|d| d["id"] == b).unwrap()["status"], "expired");
    fails_with(&call(&ana, "orgs:invite", json!({"tenantId": org, "email": "carla@example.test", "role": "member"})).await, "there is already a pending invitation");

    // Resend: a new secret; the previous one no longer works.
    let before = env.token_of(&b2).await;
    let r = ok(&ana, "orgs:resendInvitation", json!({"tenantId": org, "invitationId": b2})).await;
    assert_eq!(r["invitationId"], b2.as_str());
    let after = env.token_of(&b2).await;
    assert_ne!(before, after);
    fails_with(&call(&carla, "orgs:acceptInvitation", accept(&b2, &before)).await, "invalid invitation");
    let last = env.mails().await.into_iter().filter(|m| m["invitationId"] == b2.as_str()).collect::<Vec<_>>();
    assert_eq!(last.len(), 2);
    assert!(last.iter().any(|m| m["resend"] == true));
    // Up to 5 sends.
    for _ in 0..3 {
        ok(&ana, "orgs:resendInvitation", json!({"tenantId": org, "invitationId": b2})).await;
    }
    fails_with(&call(&ana, "orgs:resendInvitation", json!({"tenantId": org, "invitationId": b2})).await, "too many resends");
    let current = env.token_of(&b2).await;
    ok(&carla, "orgs:acceptInvitation", accept(&b2, &current)).await;

    // Single use: the same user gets the same result; another user with the same email gets `already used`.
    ok(&beto, "orgs:acceptInvitation", accept(&a, &ta)).await;
    let again = ok(&beto, "orgs:acceptInvitation", accept(&a, &ta)).await;
    assert_eq!(again, json!({"orgId": org, "role": "member"}));
    let twin = env.with_token(&jwt("lookalike", Some("beto@example.test"), Some(json!(true)))).await;
    fails_with(&call(&twin, "orgs:acceptInvitation", accept(&a, &ta)).await, "invitation already used");
    assert_eq!(env.docs("members", &org).await.len(), 3);
    // Already a member: their email cannot be invited.
    fails_with(&call(&ana, "orgs:invite", json!({"tenantId": org, "email": "beto@example.test", "role": "member"})).await, "already a member");

    // Revoke and decline.
    let d = invite(&ana, &org, "dora@example.test", "member").await;
    let td = env.token_of(&d).await;
    ok(&ana, "orgs:revokeInvitation", json!({"tenantId": org, "invitationId": d})).await;
    let dora = env.user("dora").await;
    fails_with(&call(&dora, "orgs:acceptInvitation", accept(&d, &td)).await, "invalid invitation");
    let e = invite(&ana, &org, "dora@example.test", "member").await;
    let te = env.token_of(&e).await;
    fails_with(&call(&carla, "orgs:declineInvitation", json!({"tenantId": org, "invitationId": e})).await, "the email does not match");
    ok(&dora, "orgs:declineInvitation", json!({"tenantId": org, "invitationId": e})).await;
    fails_with(&call(&dora, "orgs:acceptInvitation", accept(&e, &te)).await, "invalid invitation");
    assert!(read_ok(&dora, "orgs:myInvitations", json!({})).await.as_array().unwrap().is_empty());
    let invs = env.docs("orgs_invitations", &org).await;
    let status = |id: &str| invs.iter().find(|x| x["id"] == id).unwrap()["status"].clone();
    assert_eq!(status(&a), "accepted");
    assert_eq!(status(&d), "revoked");
    assert_eq!(status(&e), "declined");

    // The secret never leaks: not in the table, not in query results, not in the audit and not
    // in the logs. Only in the job args.
    let tokens: Vec<String> = env.mails().await.iter().map(|m| m["token"].as_str().unwrap().to_string()).collect();
    assert!(tokens.len() >= 8);
    let listed = read_ok(&ana, "orgs:invitations", json!({"tenantId": org})).await.to_string();
    let audit = read_ok(&ana, "orgs:audit", json!({"tenantId": org})).await.to_string();
    let docs: Vec<String> = sqlx::query_scalar("SELECT data::text FROM documents")
        .fetch_all(env.server.pool())
        .await
        .unwrap();
    let logs: Vec<String> = sqlx::query_scalar("SELECT message FROM function_logs")
        .fetch_all(env.server.pool())
        .await
        .unwrap();
    for token in &tokens {
        assert!(!listed.contains(token) && !audit.contains(token));
        assert!(docs.iter().all(|d| !d.contains(token)), "the secret ended up in a document");
        assert!(logs.iter().all(|l| !l.contains(token)), "the secret ended up in a log");
    }
    for inv in env.docs("orgs_invitations", &org).await {
        let hash = inv["tokenHash"].as_str().unwrap();
        assert_eq!(hash.len(), 64);
        assert!(!listed.contains(hash) && !audit.contains(hash));
        assert!(tokens.iter().all(|t| !hash.contains(t.as_str())));
    }
    assert!(!listed.contains("tokenHash"));
    env.end().await;
}

/// Two users accept the same invitation at once, two owners demote each other, two create the same
/// slug: in each case one wins and the other fails.
#[tokio::test]
async fn concurrency_leaves_one_winner() {
    let _lock = lock().lock().await;
    let env = Env::start().await;
    let ana = env.user("ana").await;
    let org = create(&ana, "Acme", "acme").await;
    let inv = invite(&ana, &org, "twin@example.test", "member").await;
    let token = env.token_of(&inv).await;
    let one = env.with_token(&jwt("one", Some("twin@example.test"), Some(json!(true)))).await;
    let two = env.with_token(&jwt("two", Some("twin@example.test"), Some(json!(true)))).await;
    let args = json!({"tenantId": org, "invitationId": inv, "token": token});
    let (x, y) = tokio::join!(
        call(&one, "orgs:acceptInvitation", args.clone()),
        call(&two, "orgs:acceptInvitation", args.clone())
    );
    let wins = [&x, &y].iter().filter(|m| m["type"] == "mutation_ok").count();
    assert_eq!(wins, 1, "{x}\n{y}");
    let loser = if x["type"] == "error" { &x } else { &y };
    fails_with(loser, "invitation already used");
    let rows = env.docs("members", &org).await;
    assert_eq!(rows.iter().filter(|r| r["email"] == "twin@example.test").count(), 1);
    assert_eq!(env.docs("orgs_audit", &org).await.iter().filter(|r| r["action"] == "invitation.accepted").count(), 1);

    // Two owners demoting each other: one owner remains.
    let key = env.project().await;
    seed(&key, &org, "olga", "owner").await;
    let olga = env.user("olga").await;
    let (x, y) = tokio::join!(
        call(&ana, "orgs:setRole", json!({"tenantId": org, "userId": uid("olga"), "role": "admin"})),
        call(&olga, "orgs:setRole", json!({"tenantId": org, "userId": uid("ana"), "role": "admin"}))
    );
    let wins = [&x, &y].iter().filter(|m| m["type"] == "mutation_ok").count();
    assert_eq!(wins, 1, "{x}\n{y}");
    let loser = if x["type"] == "error" { &x } else { &y };
    let text = loser["message"].as_str().unwrap_or("");
    assert!(text.contains("at least one owner") || text.contains("no access") || text.contains("only an owner"), "{loser}");
    let owners = env.docs("members", &org).await.iter().filter(|r| r["role"] == "owner").count();
    assert_eq!(owners, 1);

    // Two creates with the same slug.
    let beto = env.user("beto").await;
    let (x, y) = tokio::join!(
        call(&ana, "orgs:create", json!({"name": "One", "slug": "same"})),
        call(&beto, "orgs:create", json!({"name": "Two", "slug": "same"}))
    );
    let wins = [&x, &y].iter().filter(|m| m["type"] == "mutation_ok").count();
    assert_eq!(wins, 1, "{x}\n{y}");
    let loser = if x["type"] == "error" { &x } else { &y };
    fails_with(loser, "slug taken");
    assert_eq!(
        env.count("SELECT count(*)::bigint FROM documents WHERE table_name = 'orgs' AND data->>'slug' = 'same'").await,
        1
    );
    env.end().await;
}

/// A user cannot leave the org without an owner (demote, remove, leave); the project key can.
/// An owner with a composite role counts as another owner.
#[tokio::test]
async fn last_owner() {
    let _lock = lock().lock().await;
    let env = Env::start().await;
    let key = env.project().await;
    let ana = env.user("ana").await;
    let org = create(&ana, "Acme", "acme").await;
    seed(&key, &org, "beto", "admin").await;
    let beto = env.user("beto").await;

    fails_with(&call(&ana, "orgs:setRole", json!({"tenantId": org, "userId": uid("ana"), "role": "admin"})).await, "the organization needs at least one owner");
    fails_with(&call(&ana, "orgs:leave", json!({"tenantId": org})).await, "the organization needs at least one owner");
    fails_with(&call(&ana, "orgs:removeMember", json!({"tenantId": org, "userId": uid("ana")})).await, "to leave, use orgs:leave");
    fails_with(&call(&beto, "orgs:removeMember", json!({"tenantId": org, "userId": uid("ana")})).await, "only an owner");
    assert_eq!(role_of(&env, &org, "ana").await.as_deref(), Some("owner"));

    // With another composite owner, ana can step down; then the composite one is the last owner.
    ok(&key, "probeSeedMember", json!({"tenantId": org, "userId": uid("comp"), "role": "owner,member"})).await;
    ok(&ana, "orgs:setRole", json!({"tenantId": org, "userId": uid("ana"), "role": "admin"})).await;
    let comp = env.user("comp").await;
    assert_eq!(read_ok(&comp, "orgs:get", json!({"tenantId": org})).await["role"], "owner");
    fails_with(&call(&comp, "orgs:leave", json!({"tenantId": org})).await, "at least one owner");
    // An admin can leave freely.
    ok(&beto, "orgs:leave", json!({"tenantId": org})).await;
    assert_eq!(role_of(&env, &org, "beto").await, None);
    let audit = env.docs("orgs_audit", &org).await;
    assert!(audit.iter().any(|r| r["action"] == "member.left" && r["actorUserId"] == uid("beto")));

    // The project key can: it demotes and removes the last owner (repair).
    ok(&key, "orgs:setRole", json!({"tenantId": org, "userId": uid("comp"), "role": "member"})).await;
    ok(&key, "orgs:removeMember", json!({"tenantId": org, "userId": uid("comp")})).await;
    assert_eq!(env.docs("members", &org).await.iter().filter(|r| r["role"] == "owner").count(), 0);
    ok(&key, "orgs:setRole", json!({"tenantId": org, "userId": uid("ana"), "role": "owner"})).await;
    // Transferring to someone who is already an owner is rejected.
    fails_with(&call(&ana, "orgs:transferOwnership", json!({"tenantId": org, "userId": uid("ana")})).await, "already an owner");
    env.end().await;
}

/// `orgs:mine` updates on accept and on removal; a removed user gets `no access` on their
/// `orgs:get` subscription.
#[tokio::test]
async fn subscriptions_follow_membership() {
    let _lock = lock().lock().await;
    let env = Env::start().await;
    let ana = env.user("ana").await;
    let org = create(&ana, "Acme", "acme").await;
    let inv = invite(&ana, &org, "beto@example.test", "member").await;
    let token = env.token_of(&inv).await;

    let beto = env.user("beto").await;
    let sub = id();
    let first = beto.subscribe(&sub, "orgs:mine", json!({})).await.unwrap();
    assert_eq!(first["result"], json!([]));
    let acceptor = env.user("beto").await;
    ok(&acceptor, "orgs:acceptInvitation", json!({"tenantId": org, "invitationId": inv, "token": token})).await;
    beto.wait_result(&sub, |m| m["result"].as_array().is_some_and(|a| a.len() == 1), Duration::from_secs(10))
        .await
        .unwrap();
    let mine = beto.results(&sub).last().unwrap()["result"].clone();
    assert_eq!(mine, json!([{"orgId": org, "name": "Acme", "slug": "acme", "role": "member"}]));

    // A rename arrives too.
    ok(&ana, "orgs:update", json!({"tenantId": org, "name": "Acme 2"})).await;
    beto.wait_result(&sub, |m| m["result"][0]["name"] == "Acme 2", Duration::from_secs(10))
        .await
        .unwrap();

    let watcher = env.user("beto").await;
    let get = id();
    let got = watcher.subscribe(&get, "orgs:get", json!({"tenantId": org})).await.unwrap();
    assert_eq!(got["result"]["role"], "member");
    ok(&ana, "orgs:removeMember", json!({"tenantId": org, "userId": uid("beto")})).await;
    beto.wait_result(&sub, |m| m["result"] == json!([]), Duration::from_secs(10))
        .await
        .unwrap();
    let denied = watcher
        .wait_match(|m| m["id"] == get.as_str() && m["type"] == "error", Duration::from_secs(10))
        .await
        .unwrap();
    assert!(denied["message"].as_str().unwrap_or("").contains("no access"), "{denied}");
    env.end().await;
}

/// Input validation, the delete cap and the per-user org cap.
#[tokio::test]
async fn inputs_and_caps() {
    let _lock = lock().lock().await;
    let env = Env::start().await;
    let key = env.project().await;
    let ana = env.user("ana").await;
    for (args, text) in [
        (json!({"name": "", "slug": "a"}), "invalid name"),
        (json!({"name": "x".repeat(101), "slug": "a"}), "invalid name"),
        (json!({"name": "A", "slug": "Acme"}), "invalid slug"),
        (json!({"name": "A", "slug": "a--b"}), "invalid slug"),
        (json!({"name": "A", "slug": "-a"}), "invalid slug"),
        (json!({"name": "A", "slug": "a".repeat(61)}), "invalid slug"),
    ] {
        fails_with(&call(&ana, "orgs:create", args).await, text);
    }
    assert_eq!(env.total("orgs").await, 0);
    let org = create(&ana, "Acme", "acme").await;
    fails_with(&call(&ana, "orgs:create", json!({"name": "B", "slug": "acme"})).await, "slug taken");
    let other = create(&ana, "Beta", "beta").await;
    fails_with(&call(&ana, "orgs:update", json!({"tenantId": org, "slug": "beta"})).await, "slug taken");
    ok(&ana, "orgs:update", json!({"tenantId": org, "slug": "acme-2"})).await;
    assert_eq!(env.docs("orgs", &org).await[0]["slug"], "acme-2");
    let _ = other;
    for (email, text) in [("not-an-email", "invalid email"), ("a b@x.test", "invalid email")] {
        fails_with(&call(&ana, "orgs:invite", json!({"tenantId": org, "email": email, "role": "member"})).await, text);
    }
    fails_with(&call(&ana, "orgs:invite", json!({"tenantId": org, "email": "x@example.test", "role": "editor"})).await, "invalid role");
    fails_with(&call(&ana, "orgs:setRole", json!({"tenantId": org, "userId": uid("nobody"), "role": "admin"})).await, "not a member");
    fails_with(&call(&ana, "orgs:setRole", json!({"tenantId": org, "userId": "nobody", "role": "admin"})).await, "userId must be");

    // Delete: more than 1000 members is rejected; with 1000 it is deleted in one commit.
    let big = create(&ana, "Big", "big").await;
    ok(&key, "probeSeedMany", json!({"tenantId": big, "n": 1000})).await;
    fails_with(&call(&ana, "orgs:delete", json!({"tenantId": big})).await, "organization too large to delete");
    ok(&key, "orgs:removeMember", json!({"tenantId": big, "userId": uid("bulk0")})).await;
    let r = ok(&ana, "orgs:delete", json!({"tenantId": big})).await;
    assert_eq!(r["members"], 1000);
    assert!(env.docs("members", &big).await.is_empty());

    // Per-user org cap (the user's `members` rows in any tenant).
    let mia = env.user("mia").await;
    for i in 0..99 {
        ok(&key, "probeSeedMember", json!({"tenantId": format!("t{i}"), "userId": uid("mia"), "role": "member"})).await;
    }
    let last = create(&mia, "Mia", "mia").await;
    fails_with(&call(&mia, "orgs:create", json!({"name": "Other", "slug": "mia-2"})).await, "too many organizations");
    // `orgs:mine` only lists tenants that are orgs.
    let mine = read_ok(&mia, "orgs:mine", json!({})).await;
    assert_eq!(mine, json!([{"orgId": last, "name": "Mia", "slug": "mia", "role": "owner"}]));
    env.end().await;
}

/// End to end with native auth: the user signs in with a password, refreshes the access token
/// (E1: the verified email stays in the token) and accepts the invitation.
#[tokio::test]
async fn native_user_accepts_after_refresh() {
    let _lock = lock().lock().await;
    let _env = native::EnvGuard::take();
    let dir = Env::dir();
    std::fs::write(dir.join("auth.config.json"), native::config(Some(&["password"]))).unwrap();
    std::fs::write(dir.join("admin.ts"), native::SCENE).unwrap();
    std::fs::write(dir.join("orgs.ts"), ORGS).unwrap();
    std::fs::write(dir.join("orgs_hook.ts"), HOOK).unwrap();
    let server = TestServer::start(&dir, false).await.unwrap();
    let env = Env { server, dir };
    let base = native::http_base(&env.server);

    let ana = env.user("ana").await;
    let org = create(&ana, "Acme", "acme").await;
    let inv = invite(&ana, &org, "nat@example.test", "admin").await;
    let token = env.token_of(&inv).await;

    native::seed_password_user(&env.server, "usr_nat", "nat@example.test").await;
    let signed = native::sign_in(&base, "nat@example.test", native::PASSWORD).await;
    assert_eq!(signed.status, 200, "{}", signed.text);
    let refreshed = native::refresh(&base, signed.body["refreshToken"].as_str().unwrap()).await;
    assert_eq!(refreshed.status, 200, "{}", refreshed.text);
    let access = refreshed.body["accessToken"].as_str().unwrap().to_string();
    let nat = env.with_token(&access).await;
    let me = read_ok(&nat, "whoami", json!({})).await;
    assert_eq!(me["email"], "nat@example.test");
    assert_eq!(me["emailVerified"], true);

    ok(&nat, "orgs:acceptInvitation", json!({"tenantId": org, "invitationId": inv, "token": token})).await;
    let row = env
        .docs("members", &org)
        .await
        .into_iter()
        .find(|d| d["email"] == "nat@example.test")
        .unwrap();
    assert_eq!(row["role"], "admin");
    assert_eq!(row["userId"], me["tokenIdentifier"]);
    let mine = read_ok(&nat, "orgs:mine", json!({})).await;
    assert_eq!(mine[0]["orgId"], org.as_str());
    assert_eq!(mine[0]["role"], "admin");
    env.end().await;
}

/// A non-boolean `protected` is a load error.
#[tokio::test]
async fn non_boolean_protected_fails_to_load() {
    let _lock = lock().lock().await;
    let scene = r#"defineTable("t", {}, { protected: "yes" });"#;
    let err = Env::start_with(&[("t.ts", scene)]).await.err().expect("should not have loaded");
    assert!(err.contains("protected must be a boolean"), "{err}");
}

/// The invitation HMAC, like `orgsTokenHash`: the key lives in `orgs.ts`.
fn forged_hash(org: &str, inv: &str, token: &str) -> String {
    vitral::alerts::hmac_sha256(b"vitral-orgs-invite-v1", format!("{org}:{inv}:{token}").as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// With `VITRAL_DATA_BROWSER_WRITES`, neither a `data:write` `vak_` key nor the admin token can write
/// the org tables: a hand-written invitation would grant `owner`. The scene can still write.
#[tokio::test]
async fn data_write_key_cannot_forge_invitations_or_roles() {
    let _lock = lock().lock().await;
    let _env = native::EnvGuard::take();
    native::set_var("VITRAL_DATA_BROWSER_WRITES", "1");
    let env = Env::start().await;
    let base = native::http_base(&env.server);
    let (_, vak) = native::admin_key(&env.server, "editor", "data:write").await;
    const MALLORY_TOKEN: &str = "MALL0RY0000000000000000000000000";

    let ana = env.user("ana").await;
    let org = create(&ana, "Acme", "acme-dw").await;
    let inv = invite(&ana, &org, &mail("beto"), "member").await;
    let token = env.token_of(&inv).await;

    // The HMAC is computed outside the scene: what stops the attack is the 403.
    let stored = env.docs("orgs_invitations", &org).await;
    assert_eq!(stored[0]["tokenHash"], forged_hash(&org, &inv, &token));

    let snapshot = || async {
        let rows: Vec<(String, String, i64, sqlx::types::Json<Value>)> = sqlx::query_as(
            "SELECT table_name, id, version::bigint, data FROM documents
             WHERE table_name IN ('orgs', 'orgs_invitations', 'orgs_audit', 'members') ORDER BY table_name, id",
        )
        .fetch_all(env.server.pool())
        .await
        .unwrap();
        let rows: Vec<(String, String, i64, Value)> = rows.into_iter().map(|(t, i, v, d)| (t, i, v, d.0)).collect();
        let commits = env.count("SELECT count(*)::bigint FROM commits").await;
        let audit = native::get(&format!("{base}/admin/data/audit"), native::ADMIN).await;
        assert_eq!(audit.status, 200, "{}", audit.text);
        (rows, commits, audit.body)
    };
    let before = snapshot().await;

    let catalog = native::get(&format!("{base}/admin/data/tables"), &vak).await;
    assert_eq!(catalog.status, 200, "{}", catalog.text);
    for name in ["orgs", "orgs_invitations", "orgs_audit", "members"] {
        let table = catalog.body["tables"].as_array().unwrap().iter().find(|t| t["name"] == name).expect(name);
        assert_eq!(table["access"], "read_only", "{name} {table}");
    }

    let version_of = |table: &'static str, id: String| {
        let pool = env.server.pool().clone();
        async move {
            sqlx::query_scalar::<_, i64>("SELECT version::bigint FROM documents WHERE table_name = $1 AND id = $2")
                .bind(table)
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    let inv_version = version_of("orgs_invitations", inv.clone()).await;
    let org_version = version_of("orgs", org.clone()).await;
    let audit_row = env.docs("orgs_audit", &org).await[0]["id"].as_str().unwrap().to_string();
    let ana_row = env.docs("members", &org).await.into_iter().find(|d| d["userId"] == uid("ana")).unwrap();
    let ana_row_id = ana_row["id"].as_str().unwrap().to_string();
    let ana_version = version_of("members", ana_row_id.clone()).await;
    let mallory = mail("mallory");
    let forged = json!({
        "tenantId": org, "email": mallory, "role": "owner", "status": "pending", "tokenHash": "x",
        "inviterId": uid("ana"), "createdAt": 0, "expiresAt": 9e15, "sends": 1,
    });
    let attempts: Vec<(&str, Value)> = vec![
        ("orgs_invitations", json!({ "ops": [{ "op": "insert", "document": forged }] })),
        ("orgs_invitations", json!({ "ops": [{ "op": "patch", "id": inv, "expectedVersion": inv_version,
            "set": { "role": "owner", "email": mallory, "tokenHash": forged_hash(&org, &inv, MALLORY_TOKEN) } }] })),
        ("orgs_invitations", json!({ "ops": [{ "op": "replace", "id": inv, "expectedVersion": inv_version, "document": {
            "email": mallory, "role": "owner", "status": "pending", "tokenHash": forged_hash(&org, &inv, MALLORY_TOKEN),
            "inviterId": uid("ana"), "createdAt": 0, "expiresAt": 9e15, "sends": 1 } }] })),
        ("orgs_invitations", json!({ "ops": [{ "op": "delete", "id": inv }] })),
        ("orgs", json!({ "ops": [{ "op": "patch", "id": org, "expectedVersion": org_version, "set": { "slug": "other" } }] })),
        ("orgs", json!({ "ops": [{ "op": "replace", "id": org, "expectedVersion": org_version, "document": {
            "name": "X", "slug": "x", "createdAt": 0, "createdBy": uid("mallory") } }] })),
        ("orgs", json!({ "ops": [{ "op": "delete", "id": org }] })),
        ("orgs_audit", json!({ "ops": [{ "op": "insert", "document": { "tenantId": org, "action": "member.add",
            "actorUserId": uid("ana"), "targetType": "member", "targetId": uid("mallory"), "metadata": {}, "createdAt": 0 } }] })),
        ("orgs_audit", json!({ "ops": [{ "op": "delete", "id": audit_row }] })),
        ("members", json!({ "ops": [{ "op": "insert", "document": { "tenantId": org, "userId": uid("mallory"), "role": "owner" } }] })),
        ("members", json!({ "ops": [{ "op": "patch", "id": ana_row_id, "expectedVersion": ana_version, "set": { "role": "member" } }] })),
    ];
    for credential in [vak.as_str(), native::ADMIN] {
        for (table, body) in &attempts {
            let reply = native::post(&format!("{base}/admin/data/tables/{table}/writes"), credential, &body.to_string()).await;
            assert_eq!(reply.status, 403, "{table} {body}: {}", reply.text);
            assert_eq!(reply.code(), "protected_table", "{table}: {}", reply.text);
        }
    }
    assert_eq!(snapshot().await, before);

    let mal = env.user("mallory").await;
    let msg = call(&mal, "orgs:acceptInvitation", json!({"tenantId": org, "invitationId": inv, "token": MALLORY_TOKEN})).await;
    fails_with(&msg, "invalid invitation");
    assert_eq!(role_of(&env, &org, "mallory").await, None);

    let beto = env.user("beto").await;
    ok(&beto, "orgs:acceptInvitation", json!({"tenantId": org, "invitationId": inv, "token": token})).await;
    assert_eq!(role_of(&env, &org, "beto").await.as_deref(), Some("member"));

    let other = invite(&ana, &org, &mail("caro"), "admin").await;
    ok(&ana, "orgs:revokeInvitation", json!({"tenantId": org, "invitationId": other})).await;
    env.end().await;
}
