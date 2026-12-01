//! Email magic link and OTP. Each test opens its own schema and pool.
//! Never prints tokens, codes, or secrets.
#![allow(clippy::await_holding_lock)]

use std::collections::BTreeSet;
use std::path::PathBuf;

use serde_json::{Value, json};
use vitral::auth_session;
use vitral::harness::TestServer;
use crate::support::{env_lock, set_master_key};

const SEND: &str = "email:sendAuthEmail";

const SCENE: &str = r#"
internalMutation("users:createFromAuth", {
  args: { email: v.string() },
  returns: v.string(),
  handler: async (ctx, args) => {
    const id = ctx.newId();
    await ctx.db.insert("people", { id, email: args.email });
    return id;
  },
});

internalAction("email:sendAuthEmail", {
  args: {
    email: v.string(),
    template: v.string(),
    code: v.optional(v.string()),
    id: v.optional(v.string()),
  },
  handler: async () => null,
});

query("whoami", {
  access: { public: "identity for the email test" },
  args: {},
  handler: async (ctx) => await ctx.auth.getUserIdentity(),
});
"#;

const SCENE_WITHOUT_ID: &str = r#"
internalMutation("users:createFromAuth", {
  args: { email: v.string() },
  returns: v.string(),
  handler: async () => "no",
});

internalAction("email:sendAuthEmail", {
  args: { email: v.string(), template: v.string(), code: v.optional(v.string()) },
  handler: async () => null,
});

query("whoami", {
  access: { public: "identity for the email test" },
  args: {},
  handler: async (ctx) => await ctx.auth.getUserIdentity(),
});
"#;

struct RestoreProxy;

impl Drop for RestoreProxy {
    fn drop(&mut self) {
        unsafe {
            std::env::remove_var("VITRAL_TRUSTED_PROXIES");
            std::env::remove_var("VITRAL_TRUSTED_PROXY_HEADER");
        }
    }
}

struct Scene {
    path: PathBuf,
}

impl Scene {
    fn write(config: &str, source: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "vitral-auth-m7-{}-{}",
            std::process::id(),
            ulid::Ulid::new()
        ));
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("auth.config.json"), config).unwrap();
        std::fs::write(path.join("email.ts"), source).unwrap();
        Self { path }
    }
}

impl Drop for Scene {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn config_with(native: Value) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/auth/auth.config.json");
    let mut value: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    value["native"] = native;
    if value.get("allowedOrigins").is_none() {
        value["allowedOrigins"] = json!(["https://app.test"]);
    }
    value.to_string()
}

fn native_methods(methods: &[&str], create_user: bool) -> Value {
    let mut native = json!({
        "applicationID": "native-app",
        "methods": methods,
        "sendEmail": SEND,
    });
    if create_user {
        native["createUser"] = json!("users:createFromAuth");
    }
    native
}

fn http_base(ws: &str) -> String {
    ws.replacen("ws://", "http://", 1).trim_end_matches('/').to_string()
}

fn error_text(body: &Value) -> &str {
    body.get("error")
        .or_else(|| body.get("errorMessage"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

fn keys_of(body: &Value) -> BTreeSet<String> {
    body.as_object().map(|map| map.keys().cloned().collect()).unwrap_or_default()
}

fn mail_view(status: u16, body: &Value) -> (u16, String, BTreeSet<String>) {
    let message = body.get("message").and_then(Value::as_str).unwrap_or("").to_string();
    (status, message, keys_of(body))
}

fn take_str(body: &Value, key: &str) -> String {
    match body.get(key).and_then(Value::as_str) {
        Some(text) if !text.is_empty() => text.to_string(),
        _ => panic!("missing {key}"),
    }
}

struct Reply {
    status: u16,
    body: Value,
    retry_after: Option<String>,
    allow_origin: Option<String>,
}

async fn exchange(
    method: reqwest::Method,
    url: &str,
    origin: Option<&str>,
    bearer: Option<&str>,
    body: Option<Value>,
) -> Reply {
    let client = reqwest::Client::new();
    let mut req = client.request(method, url);
    if let Some(origin) = origin {
        req = req.header("origin", origin);
    }
    if let Some(bearer) = bearer {
        req = req.header("authorization", format!("Bearer {bearer}"));
    }
    if let Some(body) = body {
        req = req.header("content-type", "application/json").body(body.to_string());
    }
    let res = req.send().await.unwrap();
    let status = res.status().as_u16();
    let retry_after = res
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let allow_origin = res
        .headers()
        .get(reqwest::header::ACCESS_CONTROL_ALLOW_ORIGIN)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let bytes = res.bytes().await.unwrap();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Reply { status, body, retry_after, allow_origin }
}

async fn post_json(url: &str, origin: Option<&str>, body: Option<Value>) -> Reply {
    exchange(reqwest::Method::POST, url, origin, None, body).await
}

async fn get_url(url: &str) -> Reply {
    exchange(reqwest::Method::GET, url, None, None, None).await
}

async fn start_with(config: &str, source: &str) -> (Scene, TestServer) {
    set_master_key();
    let scene = Scene::write(config, source);
    let server = TestServer::start(&scene.path, false).await.unwrap();
    (scene, server)
}

async fn start_main(create_user: bool) -> (Scene, TestServer) {
    start_with(&config_with(native_methods(&["magic", "otp"], create_user)), SCENE).await
}

async fn count(pool: &sqlx::PgPool, sql: &str, binds: &[&str]) -> i64 {
    let mut query = sqlx::query_scalar::<_, i64>(sql);
    for bind in binds {
        query = query.bind(*bind);
    }
    query.fetch_one(pool).await.unwrap()
}

async fn bucket(pool: &sqlx::PgPool, scope: &str, kind: &str, subject: &str) -> i32 {
    let n: Option<i32> = sqlx::query_scalar(
        "SELECT count FROM auth_rate_limits WHERE scope = $1 AND subject_kind = $2 AND subject = $3",
    )
    .bind(scope)
    .bind(kind)
    .bind(subject)
    .fetch_optional(pool)
    .await
    .unwrap();
    n.unwrap_or(0)
}

async fn challenge_open(pool: &sqlx::PgPool, id: &str) -> bool {
    let open: Option<bool> = sqlx::query_scalar("SELECT consumed_at IS NULL FROM auth_challenges WHERE id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await
        .unwrap();
    open == Some(true)
}

async fn people(pool: &sqlx::PgPool) -> i64 {
    count(pool, "SELECT count(*)::bigint FROM documents WHERE table_name = 'people'", &[]).await
}

async fn verify_user(pool: &sqlx::PgPool, email: &str, user_id: &str) {
    sqlx::query("INSERT INTO auth_verified_emails (email, user_id) VALUES ($1, $2)")
        .bind(email)
        .bind(user_id)
        .execute(pool)
        .await
        .unwrap();
}

struct PendingMail {
    code: String,
    id: String,
    key: String,
    args: Value,
}

async fn pending_mail(pool: &sqlx::PgPool, email: &str, template: &str, id: &str) -> PendingMail {
    #[derive(sqlx::FromRow)]
    struct Row {
        status: String,
        args: sqlx::types::Json<Value>,
        idempotency_key: String,
    }
    let row: Option<Row> = sqlx::query_as(
        "SELECT status, args, idempotency_key FROM jobs \
         WHERE name = $1 AND args->>'email' = $2 AND args->>'template' = $3 AND args->>'id' = $4",
    )
    .bind(SEND)
    .bind(email)
    .bind(template)
    .bind(id)
    .fetch_optional(pool)
    .await
    .unwrap();
    let Some(row) = row else {
        panic!("no pending email");
    };
    assert_eq!(row.status, "pending");
    let code = row.args.get("code").and_then(Value::as_str).unwrap_or("").to_string();
    assert!(code.len() == 8 && code.bytes().all(|byte| byte.is_ascii_digit()));
    let id = row.args.get("id").and_then(Value::as_str).unwrap_or("").to_string();
    assert!(!id.is_empty());
    let mut keys: Vec<&str> = row.args.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["code", "email", "id", "template"]);
    assert!(row.idempotency_key.starts_with("auth:"));
    assert!(!row.idempotency_key.contains('@'));
    PendingMail {
        code,
        id,
        key: row.idempotency_key,
        args: row.args.0,
    }
}

async fn start_mail(base: &str, kind: &str, email: &str, origin: Option<&str>) -> Reply {
    post_json(
        &format!("{base}/auth/email/{kind}"),
        origin,
        Some(json!({"email": email})),
    )
    .await
}

async fn complete_mail(base: &str, kind: &str, id: &str, secret: &str, code: &str) -> Reply {
    post_json(
        &format!("{base}/auth/email/{kind}/complete"),
        None,
        Some(json!({"id": id, "browserSecret": secret, "code": code})),
    )
    .await
}

fn other_code(code: &str) -> String {
    if code == "00000000" { "11111111".to_string() } else { "00000000".to_string() }
}

fn assert_noop(reply: &Reply) {
    assert_eq!(reply.status, 200);
    assert_eq!(reply.body["message"], "check your email");
    assert!(reply.body.get("id").is_none());
    assert!(reply.body.get("browserSecret").is_none());
    assert!(reply.body.get("code").is_none());
    assert!(reply.body.get("accessToken").is_none());
    assert!(reply.body.get("refreshToken").is_none());
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn scanner_does_not_spend_code_and_browser_signs_in() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start_main(true).await;
    let base = http_base(&server.url);
    let pool = server.pool();
    verify_user(pool, "ana@x.test", "user-ana").await;

    let evil = start_mail(&base, "magic", "Ana@X.Test", Some("https://evil.test")).await;
    assert_eq!(evil.status, 403);
    assert_eq!(error_text(&evil.body), "origin not allowed");
    assert!(evil.allow_origin.is_none());
    assert_eq!(bucket(pool, "otp", "ip", "127.0.0.1").await, 0);

    let started = start_mail(&base, "magic", " Ana@X.Test ", Some("https://app.test")).await;
    assert_eq!(started.status, 200, "{}", error_text(&started.body));
    assert_eq!(started.allow_origin.as_deref(), Some("https://app.test"));
    let (id, secret) = (take_str(&started.body, "id"), take_str(&started.body, "browserSecret"));
    assert_eq!(mail_view(started.status, &started.body).1, "check your email");
    assert_eq!(
        keys_of(&started.body),
        BTreeSet::from(["message".to_string(), "id".to_string(), "browserSecret".to_string()])
    );

    let unknown = start_mail(&base, "magic", "nobody@x.test", None).await;
    assert_eq!(mail_view(unknown.status, &unknown.body), mail_view(started.status, &started.body));
    assert_ne!(take_str(&unknown.body, "id"), id);
    let unknown_id = take_str(&unknown.body, "id");
    let unknown_secret = take_str(&unknown.body, "browserSecret");
    assert_eq!(
        count(pool, "SELECT count(*)::bigint FROM auth_challenges WHERE id = $1", &[&unknown_id]).await,
        0
    );
    assert_eq!(
        count(
            pool,
            "SELECT count(*)::bigint FROM jobs WHERE args->>'email' = $1",
            &["nobody@x.test"],
        )
        .await,
        0
    );
    let unknown_done = complete_mail(&base, "magic", &unknown_id, &unknown_secret, "12345678").await;
    assert_eq!(unknown_done.status, 400);
    assert_eq!(error_text(&unknown_done.body), "invalid code");

    let mail = pending_mail(pool, "ana@x.test", "magic", &id).await;
    assert_eq!(mail.id, id);
    assert!(!mail.args.to_string().contains(&secret));
    assert!(!mail.key.contains(&secret));
    assert_eq!(mail.args["email"], "ana@x.test");

    #[derive(sqlx::FromRow)]
    struct Stored {
        kind: String,
        phc: Option<String>,
        email_code_hash: String,
        browser_secret_hash: String,
        user_id: Option<String>,
    }
    let stored: Stored = sqlx::query_as(
        "SELECT kind, phc, email_code_hash, browser_secret_hash, user_id \
         FROM auth_challenges WHERE id = $1",
    )
    .bind(&id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(stored.kind, "magic");
    assert!(stored.phc.is_none());
    assert_eq!(stored.user_id.as_deref(), Some("user-ana"));
    assert_eq!(stored.email_code_hash, auth_session::token_hash(&mail.code));
    assert_eq!(stored.browser_secret_hash, auth_session::token_hash(&secret));
    assert!(challenge_open(pool, &id).await);
    assert_eq!(people(pool).await, 0);

    let scan_start = get_url(&format!("{base}/auth/email/magic?id={id}&code={}", mail.code)).await;
    assert_noop(&scan_start);
    assert!(challenge_open(pool, &id).await);
    let scan_done = get_url(&format!("{base}/auth/email/magic/complete?id={id}&code={}", mail.code)).await;
    assert_noop(&scan_done);
    assert!(challenge_open(pool, &id).await);

    let missing = post_json(
        &format!("{base}/auth/email/magic/complete"),
        None,
        Some(json!({"id": id, "code": mail.code})),
    )
    .await;
    assert_eq!(missing.status, 400);
    assert_eq!(error_text(&missing.body), "invalid json");
    assert!(challenge_open(pool, &id).await);

    let second = complete_mail(&base, "magic", &id, "other-browser-that-did-not-start", &mail.code).await;
    assert_eq!(second.status, 400);
    assert_eq!(error_text(&second.body), "invalid code");
    assert!(challenge_open(pool, &id).await);

    let wrong = complete_mail(&base, "magic", &id, &secret, &other_code(&mail.code)).await;
    assert_eq!(wrong.status, 400);
    assert_eq!(error_text(&wrong.body), "invalid code");
    assert!(challenge_open(pool, &id).await);

    let crossed = complete_mail(&base, "otp", &id, &secret, &mail.code).await;
    assert_eq!(crossed.status, 400);
    assert_eq!(error_text(&crossed.body), "invalid code");
    assert!(challenge_open(pool, &id).await);

    let done = complete_mail(&base, "magic", &id, &secret, &mail.code).await;
    assert_eq!(done.status, 200, "{}", error_text(&done.body));
    let access = take_str(&done.body, "accessToken");
    let _refresh = take_str(&done.body, "refreshToken");
    assert!(!challenge_open(pool, &id).await);
    assert_eq!(people(pool).await, 0);
    let sessions = count(
        pool,
        "SELECT count(*)::bigint FROM auth_sessions WHERE user_id = $1 AND revoked_at IS NULL",
        &["user-ana"],
    )
    .await;
    assert_eq!(sessions, 1);

    let me = exchange(
        reqwest::Method::POST,
        &format!("{base}/api/query"),
        None,
        Some(&access),
        Some(json!({"path": "whoami"})),
    )
    .await;
    assert_eq!(me.status, 200, "{}", error_text(&me.body));
    assert_eq!(me.body["value"]["subject"], "user-ana");
    assert_eq!(me.body["value"]["email"], "ana@x.test");
    assert!(me.body["value"].get("sid").is_none());

    let again = complete_mail(&base, "magic", &id, &secret, &mail.code).await;
    assert_eq!(again.status, 400);
    assert_eq!(error_text(&again.body), "invalid code");
    assert_eq!(
        count(
            pool,
            "SELECT count(*)::bigint FROM auth_sessions WHERE user_id = $1 AND revoked_at IS NULL",
            &["user-ana"],
        )
        .await,
        1
    );

    let later = start_mail(&base, "magic", "ana@x.test", None).await;
    assert_eq!(later.status, 200, "{}", error_text(&later.body));
    let (id2, secret2) = (take_str(&later.body, "id"), take_str(&later.body, "browserSecret"));
    let mail2 = pending_mail(pool, "ana@x.test", "magic", &id2).await;
    assert_eq!(mail2.id, id2);
    sqlx::query("UPDATE auth_challenges SET expires_at = now() - interval '1 minute' WHERE id = $1")
        .bind(&id2)
        .execute(pool)
        .await
        .unwrap();
    let expired = complete_mail(&base, "magic", &id2, &secret2, &mail2.code).await;
    assert_eq!(expired.status, 400);
    assert_eq!(error_text(&expired.body), "invalid code");
    assert!(challenge_open(pool, &id2).await);

    let password = post_json(
        &format!("{base}/auth/password/sign-in"),
        None,
        Some(json!({})),
    )
    .await;
    assert_eq!(password.status, 400);
    assert_eq!(error_text(&password.body), "method unavailable");

    server.shutdown().await;
}

#[tokio::test]
async fn otp_signs_in_without_create_user_and_other_kind_does_not_consume() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start_main(false).await;
    let base = http_base(&server.url);
    let pool = server.pool();
    verify_user(pool, "beto@x.test", "user-beto").await;

    let password = post_json(&format!("{base}/auth/password/sign-in"), None, Some(json!({}))).await;
    assert_eq!(password.status, 400);
    assert_eq!(error_text(&password.body), "method unavailable");

    let started = start_mail(&base, "otp", "beto@x.test", None).await;
    assert_eq!(started.status, 200, "{}", error_text(&started.body));
    let (id, secret) = (take_str(&started.body, "id"), take_str(&started.body, "browserSecret"));
    let mail = pending_mail(pool, "beto@x.test", "otp", &id).await;
    assert_eq!(mail.id, id);
    assert!(!mail.args.to_string().contains(&secret));

    let crossed = complete_mail(&base, "magic", &id, &secret, &mail.code).await;
    assert_eq!(crossed.status, 400);
    assert_eq!(error_text(&crossed.body), "invalid code");
    assert!(challenge_open(pool, &id).await);

    let done = complete_mail(&base, "otp", &id, &secret, &mail.code).await;
    assert_eq!(done.status, 200, "{}", error_text(&done.body));
    let access = take_str(&done.body, "accessToken");
    assert!(!challenge_open(pool, &id).await);
    assert_eq!(people(pool).await, 0);
    let me = exchange(
        reqwest::Method::POST,
        &format!("{base}/api/query"),
        None,
        Some(&access),
        Some(json!({"path": "whoami"})),
    )
    .await;
    assert_eq!(me.status, 200, "{}", error_text(&me.body));
    assert_eq!(me.body["value"]["subject"], "user-beto");
    assert_eq!(me.body["value"]["email"], "beto@x.test");
    server.shutdown().await;
}

#[tokio::test]
async fn disabled_user_does_not_open_session() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start_main(true).await;
    let base = http_base(&server.url);
    let pool = server.pool();
    verify_user(pool, "off@x.test", "user-off").await;
    sqlx::query("INSERT INTO auth_users (user_id, disabled_at) VALUES ($1, now())")
        .bind("user-off")
        .execute(pool)
        .await
        .unwrap();

    let started = start_mail(&base, "magic", "off@x.test", None).await;
    assert_eq!(started.status, 200, "{}", error_text(&started.body));
    let (id, secret) = (take_str(&started.body, "id"), take_str(&started.body, "browserSecret"));
    let mail = pending_mail(pool, "off@x.test", "magic", &id).await;
    let done = complete_mail(&base, "magic", &id, &secret, &mail.code).await;
    assert_eq!(done.status, 401);
    assert_eq!(error_text(&done.body), "NOT_LOGGED_IN");
    assert!(done.body.get("accessToken").is_none());
    assert!(done.body.get("refreshToken").is_none());
    assert!(!challenge_open(pool, &id).await);
    assert_eq!(
        count(pool, "SELECT count(*)::bigint FROM auth_sessions WHERE user_id = $1", &["user-off"]).await,
        0
    );
    let meta: Value = sqlx::query_scalar(
        "SELECT meta FROM auth_audit WHERE user_id = $1 AND event = 'sign_in_failure' ORDER BY id DESC LIMIT 1",
    )
    .bind("user-off")
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(meta, json!({}));

    let again = complete_mail(&base, "magic", &id, &secret, &mail.code).await;
    assert_eq!(again.status, 400);
    assert_eq!(error_text(&again.body), "invalid code");
    server.shutdown().await;
}

#[tokio::test]
async fn start_does_not_refund_attempt_and_ip_cap_is_429() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start_main(false).await;
    let base = http_base(&server.url);
    let pool = server.pool();
    verify_user(pool, "ana@x.test", "user-ana").await;
    let email_hash = auth_session::token_hash("ana@x.test");

    let started = start_mail(&base, "otp", "ana@x.test", None).await;
    assert_eq!(started.status, 200, "{}", error_text(&started.body));
    let (id, secret) = (take_str(&started.body, "id"), take_str(&started.body, "browserSecret"));
    assert_eq!(bucket(pool, "otp", "ip", "127.0.0.1").await, 1);
    assert_eq!(bucket(pool, "otp", "account", &email_hash).await, 1);

    let mail = pending_mail(pool, "ana@x.test", "otp", &id).await;
    let challenge = auth_session::token_hash(&format!("challenge:{id}"));
    let wrong = complete_mail(&base, "otp", &id, &secret, &other_code(&mail.code)).await;
    assert_eq!(wrong.status, 400);
    assert_eq!(error_text(&wrong.body), "invalid code");
    assert!(challenge_open(pool, &id).await);
    assert_eq!(bucket(pool, "otp", "ip", "127.0.0.1").await, 2);
    assert_eq!(bucket(pool, "otp", "account", "user-ana").await, 0);
    assert_eq!(bucket(pool, "otp", "account", &email_hash).await, 1);
    assert_eq!(bucket(pool, "otp", "account", &challenge).await, 1);

    let done = complete_mail(&base, "otp", &id, &secret, &mail.code).await;
    assert_eq!(done.status, 200, "{}", error_text(&done.body));
    // The start is not refunded, and neither is the wrong code. The complete that issued tokens is:
    // the IP drops from 3 to 2 and the challenge bucket drops from 2 to 1. The email hash stays at 1.
    // The user id never goes into the bucket.
    assert_eq!(bucket(pool, "otp", "ip", "127.0.0.1").await, 2);
    assert_eq!(bucket(pool, "otp", "account", "user-ana").await, 0);
    assert_eq!(bucket(pool, "otp", "account", &email_hash).await, 1);
    assert_eq!(bucket(pool, "otp", "account", &challenge).await, 1);

    sqlx::query("DELETE FROM auth_rate_limits").execute(pool).await.unwrap();
    for n in 0..10 {
        let email = format!("nobody-{n}@x.test");
        let reply = start_mail(&base, "magic", &email, None).await;
        assert_eq!(reply.status, 200, "{}", error_text(&reply.body));
        assert_eq!(reply.body["message"], "check your email");
    }
    assert_eq!(bucket(pool, "otp", "ip", "127.0.0.1").await, 10);
    let blocked = start_mail(&base, "magic", "nobody-10@x.test", None).await;
    assert_eq!(blocked.status, 429);
    assert_eq!(error_text(&blocked.body), "too many attempts");
    assert!(blocked.retry_after.is_some());
    assert_eq!(bucket(pool, "otp", "ip", "127.0.0.1").await, 10);
    assert_eq!(bucket(pool, "otp", "account", &auth_session::token_hash("nobody-10@x.test")).await, 0);
    assert_eq!(
        count(pool, "SELECT count(*)::bigint FROM auth_challenges WHERE email = $1", &["nobody-10@x.test"]).await,
        0
    );
    server.shutdown().await;
}

fn challenge_account(id: &str) -> String {
    auth_session::token_hash(&format!("challenge:{id}"))
}

fn limit_view(reply: &Reply) -> (u16, String, bool) {
    (reply.status, error_text(&reply.body).to_string(), reply.retry_after.is_some())
}

async fn clear_limits(pool: &sqlx::PgPool) {
    sqlx::query("DELETE FROM auth_rate_limits").execute(pool).await.unwrap();
}

async fn wrong_completes(base: &str, kind: &str, id: &str, secret: &str, code: &str, n: usize) -> Vec<Reply> {
    let bad = other_code(code);
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        out.push(complete_mail(base, kind, id, secret, &bad).await);
    }
    out
}

/// After the start, the sixth complete with a wrong code returns the same status for a
/// verified email, for an unknown one, and for one of two challenges for the same email.
/// The IP cap is 10: every probe stays below it, so a 429 can only come from the
/// account bucket. If that subject were the user id, the two challenges would share
/// it and the second one's complete would change status.
#[tokio::test]
async fn sixth_wrong_complete_does_not_enumerate() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start_main(false).await;
    let base = http_base(&server.url);
    let pool = server.pool();
    verify_user(pool, "cleo@x.test", "user-cleo").await;
    let email_hash = auth_session::token_hash("cleo@x.test");

    let known = start_mail(&base, "otp", "cleo@x.test", None).await;
    assert_eq!(known.status, 200, "{}", error_text(&known.body));
    let (known_id, known_secret) = (take_str(&known.body, "id"), take_str(&known.body, "browserSecret"));
    let known_mail = pending_mail(pool, "cleo@x.test", "otp", &known_id).await;
    let known_tries = wrong_completes(&base, "otp", &known_id, &known_secret, &known_mail.code, 6).await;
    for (index, reply) in known_tries.iter().enumerate().take(5) {
        assert_eq!(reply.status, 400, "known {}", index + 1);
        assert_eq!(error_text(&reply.body), "invalid code");
    }
    let known_sixth = &known_tries[5];
    assert_eq!(bucket(pool, "otp", "ip", "127.0.0.1").await, 7);
    assert_eq!(bucket(pool, "otp", "account", "user-cleo").await, 0);
    assert_eq!(bucket(pool, "otp", "account", &email_hash).await, 1);
    assert_eq!(bucket(pool, "otp", "account", &challenge_account(&known_id)).await, 5);
    assert!(challenge_open(pool, &known_id).await);

    clear_limits(pool).await;
    let unknown = start_mail(&base, "otp", "nobody-cleo@x.test", None).await;
    assert_eq!(unknown.status, 200, "{}", error_text(&unknown.body));
    let (unknown_id, unknown_secret) = (take_str(&unknown.body, "id"), take_str(&unknown.body, "browserSecret"));
    assert_eq!(
        count(pool, "SELECT count(*)::bigint FROM auth_challenges WHERE id = $1", &[&unknown_id]).await,
        0
    );
    let unknown_tries = wrong_completes(&base, "otp", &unknown_id, &unknown_secret, "12345678", 6).await;
    for (index, reply) in unknown_tries.iter().enumerate().take(5) {
        assert_eq!(reply.status, 400, "unknown {}", index + 1);
        assert_eq!(error_text(&reply.body), "invalid code");
    }
    let unknown_sixth = &unknown_tries[5];
    assert_eq!(limit_view(known_sixth), limit_view(unknown_sixth));
    assert_eq!(known_sixth.status, 429);
    assert_eq!(error_text(&known_sixth.body), "too many attempts");
    assert!(known_sixth.retry_after.is_some());
    assert_eq!(bucket(pool, "otp", "ip", "127.0.0.1").await, 7);
    assert_eq!(bucket(pool, "otp", "account", &auth_session::token_hash("nobody-cleo@x.test")).await, 1);
    assert_eq!(bucket(pool, "otp", "account", &challenge_account(&unknown_id)).await, 5);
    assert_eq!(bucket(pool, "otp", "account", "user-cleo").await, 0);

    clear_limits(pool).await;
    let first = start_mail(&base, "otp", "cleo@x.test", None).await;
    let second = start_mail(&base, "otp", "cleo@x.test", None).await;
    assert_eq!(first.status, 200, "{}", error_text(&first.body));
    assert_eq!(second.status, 200, "{}", error_text(&second.body));
    let (id_a, secret_a) = (take_str(&first.body, "id"), take_str(&first.body, "browserSecret"));
    let (id_b, _secret_b) = (take_str(&second.body, "id"), take_str(&second.body, "browserSecret"));
    assert_ne!(id_a, id_b);
    assert_ne!(challenge_account(&id_a), challenge_account(&id_b));
    assert_ne!(challenge_account(&id_a), email_hash);
    let mail_a = pending_mail(pool, "cleo@x.test", "otp", &id_a).await;
    let mail_b = pending_mail(pool, "cleo@x.test", "otp", &id_b).await;
    let first_five = wrong_completes(&base, "otp", &id_a, &secret_a, &mail_a.code, 5).await;
    for (index, reply) in first_five.iter().enumerate() {
        assert_eq!(reply.status, 400, "challenge a {}", index + 1);
        assert_eq!(error_text(&reply.body), "invalid code");
    }
    // The wrong secret also charges that id's bucket. If the subject were the user id,
    // the five above would already have filled it and this attempt would be a 429.
    let sibling = complete_mail(&base, "otp", &id_b, "wrong-secret", &other_code(&mail_b.code)).await;
    assert_eq!(sibling.status, 400);
    assert_eq!(error_text(&sibling.body), "invalid code");
    assert!(challenge_open(pool, &id_b).await);
    let pair_sixth = complete_mail(&base, "otp", &id_a, &secret_a, &other_code(&mail_a.code)).await;
    assert_eq!(limit_view(known_sixth), limit_view(&pair_sixth));
    assert_eq!(bucket(pool, "otp", "ip", "127.0.0.1").await, 9);
    assert_eq!(bucket(pool, "otp", "account", "user-cleo").await, 0);
    assert_eq!(bucket(pool, "otp", "account", &email_hash).await, 2);
    assert_eq!(bucket(pool, "otp", "account", &challenge_account(&id_a)).await, 5);
    assert_eq!(bucket(pool, "otp", "account", &challenge_account(&id_b)).await, 1);
    assert!(challenge_open(pool, &id_a).await);
    server.shutdown().await;
}

#[tokio::test]
async fn ip_is_last_forwarded_line() {
    let _env = env_lock().lock().await;
    unsafe {
        std::env::set_var("VITRAL_TRUSTED_PROXIES", "127.0.0.1");
        std::env::set_var("VITRAL_TRUSTED_PROXY_HEADER", "x-forwarded-for");
    }
    let _restore = RestoreProxy;
    let (_scene, server) = start_main(false).await;
    let base = http_base(&server.url);
    let host = base.trim_start_matches("http://");
    let body = r#"{"email":"nobody@x.test"}"#;
    let request = format!(
        "POST /auth/email/magic HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nX-Forwarded-For: 6.6.6.6, 1.1.1.1\r\nX-Forwarded-For: 198.51.100.9\r\nX-Real-IP: 203.0.113.8\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut stream = tokio::net::TcpStream::connect(host).await.unwrap();
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8_lossy(&buf);
    let status: u16 = text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .expect("http response");
    assert_eq!(status, 200);
    assert_eq!(bucket(server.pool(), "otp", "ip", "198.51.100.9").await, 1);
    assert_eq!(bucket(server.pool(), "otp", "ip", "127.0.0.1").await, 0);
    assert_eq!(bucket(server.pool(), "otp", "ip", "6.6.6.6").await, 0);
    assert_eq!(bucket(server.pool(), "otp", "ip", "1.1.1.1").await, 0);
    assert_eq!(bucket(server.pool(), "otp", "ip", "203.0.113.8").await, 0);
    server.shutdown().await;
}

#[tokio::test]
async fn sweep_deletes_expired_of_any_kind() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start_main(false).await;
    let pool = server.pool();
    let index: String = sqlx::query_scalar(
        "SELECT indexdef FROM pg_indexes WHERE schemaname = current_schema() AND indexname = 'auth_challenges_expires'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(index.contains("expires_at"));
    assert!(index.to_ascii_lowercase().contains("consumed_at is null"));

    sqlx::query(
        "INSERT INTO auth_challenges \
         (id, kind, email, user_id, email_code_hash, browser_secret_hash, expires_at, consumed_at) VALUES \
         ('exp-magic', 'magic', 'a@x.test', 'u1', 'h1', 'b1', now() - interval '1 minute', null), \
         ('exp-otp', 'otp', 'a@x.test', 'u1', 'h2', 'b2', now() - interval '1 minute', null), \
         ('exp-verify', 'verify_email', 'a@x.test', 'u1', 'h3', 'b3', now() - interval '1 minute', null), \
         ('exp-recovery', 'recovery', 'a@x.test', 'u1', 'h4', 'b4', now() - interval '1 minute', null), \
         ('fresh-magic', 'magic', 'a@x.test', 'u1', 'h5', 'b5', now() + interval '1 hour', null), \
         ('spent-magic', 'magic', 'a@x.test', 'u1', 'h6', 'b6', now() - interval '1 minute', now())",
    )
    .execute(pool)
    .await
    .unwrap();
    vitral::auth_email::sweep(pool).await.unwrap();
    for id in ["exp-magic", "exp-otp", "exp-verify", "exp-recovery"] {
        assert_eq!(
            count(pool, "SELECT count(*)::bigint FROM auth_challenges WHERE id = $1", &[id]).await,
            0,
            "{id}"
        );
    }
    assert_eq!(
        count(pool, "SELECT count(*)::bigint FROM auth_challenges WHERE id = $1", &["fresh-magic"]).await,
        1
    );
    assert_eq!(
        count(pool, "SELECT count(*)::bigint FROM auth_challenges WHERE id = $1", &["spent-magic"]).await,
        1
    );
    server.shutdown().await;
}

#[tokio::test]
async fn kind_check_widens_on_old_schema() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start_main(false).await;
    let pool = server.pool();
    sqlx::query("ALTER TABLE auth_challenges DROP CONSTRAINT auth_challenges_kind_ok")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "ALTER TABLE auth_challenges ADD CONSTRAINT auth_challenges_kind_ok \
         CHECK (kind in ('verify_email', 'recovery'))",
    )
    .execute(pool)
    .await
    .unwrap();
    let stale = sqlx::query("UPDATE schema_state SET hash = 'pre-magic' WHERE name = 'schema'")
        .execute(pool)
        .await
        .unwrap()
        .rows_affected();
    assert_eq!(stale, 1);
    vitral::db::apply_schema(pool).await.unwrap();
    let def: String = sqlx::query_scalar(
        "SELECT pg_get_constraintdef(oid) FROM pg_constraint \
         WHERE conname = 'auth_challenges_kind_ok' AND conrelid = 'auth_challenges'::regclass",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(def.contains("magic"), "{def}");
    assert!(def.contains("otp"), "{def}");
    sqlx::query(
        "INSERT INTO auth_challenges \
         (id, kind, email, email_code_hash, browser_secret_hash, expires_at) VALUES \
         ('k-magic', 'magic', 'a@x.test', 'h', 'b', now() + interval '1 hour'), \
         ('k-otp', 'otp', 'a@x.test', 'h2', 'b2', now() + interval '1 hour')",
    )
    .execute(pool)
    .await
    .unwrap();
    let err = sqlx::query(
        "INSERT INTO auth_challenges \
         (id, kind, email, email_code_hash, browser_secret_hash, expires_at) VALUES \
         ('k-totp', 'totp', 'a@x.test', 'h3', 'b3', now() + interval '1 hour')",
    )
    .execute(pool)
    .await
    .unwrap_err();
    let state = err.as_database_error().and_then(|db| db.code().map(|code| code.to_string()));
    assert_eq!(state.as_deref(), Some("23514"));
    server.shutdown().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn gates_fail_before_storing_a_challenge() {
    let _env = env_lock().lock().await;
    let who = r#"
query("whoami", {
  access: { public: "identity for the email test" },
  args: {},
  handler: async (ctx) => await ctx.auth.getUserIdentity(),
});
"#;

    let only_password = config_with(json!({
        "applicationID": "native-app",
        "methods": ["password"],
        "sendEmail": SEND
    }));
    let (_scene, server) = start_with(&only_password, SCENE).await;
    let base = http_base(&server.url);
    let closed = start_mail(&base, "magic", "ana@x.test", None).await;
    assert_eq!(closed.status, 400);
    assert_eq!(error_text(&closed.body), "method unavailable");
    assert_eq!(bucket(server.pool(), "otp", "ip", "127.0.0.1").await, 0);
    server.shutdown().await;

    let only_otp = config_with(json!({
        "applicationID": "native-app",
        "methods": ["otp"],
        "sendEmail": SEND
    }));
    let (_scene, server) = start_with(&only_otp, SCENE).await;
    let base = http_base(&server.url);
    let password = post_json(&format!("{base}/auth/password/sign-in"), None, Some(json!({}))).await;
    assert_eq!(password.status, 400);
    assert_eq!(error_text(&password.body), "method unavailable");
    let magic = start_mail(&base, "magic", "ana@x.test", None).await;
    assert_eq!(magic.status, 400);
    assert_eq!(error_text(&magic.body), "method unavailable");
    verify_user(server.pool(), "ana@x.test", "user-ana").await;
    let otp = start_mail(&base, "otp", "ana@x.test", None).await;
    assert_eq!(otp.status, 200, "{}", error_text(&otp.body));
    assert_eq!(otp.body["message"], "check your email");
    server.shutdown().await;

    let missing = config_with(json!({
        "applicationID": "native-app",
        "methods": ["magic"]
    }));
    let (_scene, server) = start_with(&missing, who).await;
    let base = http_base(&server.url);
    let start = start_mail(&base, "magic", "ana@x.test", None).await;
    assert_eq!(start.status, 400);
    assert_eq!(error_text(&start.body), "sendEmail is required");
    assert_eq!(bucket(server.pool(), "otp", "ip", "127.0.0.1").await, 0);
    server.shutdown().await;

    let mutation = r#"
internalMutation("email:sendAuthEmail", {
  args: { email: v.string() },
  handler: async () => null,
});
"#;
    let (_scene, server) = start_with(&config_with(native_methods(&["magic"], false)), mutation).await;
    let base = http_base(&server.url);
    let start = start_mail(&base, "magic", "ana@x.test", None).await;
    assert_eq!(start.status, 400);
    assert_eq!(error_text(&start.body), "sendEmail must be an internalAction");
    assert_eq!(bucket(server.pool(), "otp", "ip", "127.0.0.1").await, 0);
    server.shutdown().await;

    let off = config_with(json!({
        "methods": ["magic"],
        "sendEmail": SEND
    }));
    let (_scene, server) = start_with(&off, who).await;
    let base = http_base(&server.url);
    let start = start_mail(&base, "magic", "ana@x.test", None).await;
    assert_eq!(start.status, 400);
    assert_eq!(error_text(&start.body), "native auth is off");
    assert_eq!(bucket(server.pool(), "otp", "ip", "127.0.0.1").await, 0);
    server.shutdown().await;

    let (_scene, server) = start_with(&config_with(native_methods(&["otp"], true)), SCENE_WITHOUT_ID).await;
    let base = http_base(&server.url);
    let pool = server.pool();
    verify_user(pool, "ana@x.test", "user-ana").await;
    let start = start_mail(&base, "otp", "ana@x.test", None).await;
    assert_eq!(start.status, 400);
    assert_eq!(error_text(&start.body), "sendEmail does not accept the arguments");
    assert_eq!(
        count(pool, "SELECT count(*)::bigint FROM auth_challenges WHERE email = $1", &["ana@x.test"]).await,
        0
    );
    assert_eq!(bucket(pool, "otp", "ip", "127.0.0.1").await, 1);
    assert_eq!(bucket(pool, "otp", "account", &auth_session::token_hash("ana@x.test")).await, 1);
    server.shutdown().await;
}
