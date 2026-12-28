//! Email and password. Each test opens its own schema and pool.
//! Never prints tokens, codes, or passwords.
#![allow(clippy::await_holding_lock)]

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};
use vitral::auth::AuthFail;
use vitral::auth_session;
use vitral::harness::{self, TestServer, WsClient};
use crate::support::{env_lock, notices, set_master_key};

const PASSWORD: &str = "secure-pass-1";
const NEXT_PASSWORD: &str = "secure-pass-2";
const SEND: &str = "email:sendAuthEmail";

const SCENE: &str = r#"
internalMutation("users:createFromAuth", {
  args: { email: v.string() },
  returns: v.string(),
  handler: async (ctx, args) => {
    const id = ctx.newId();
    await ctx.db.insert("people", { id, tenantId: "auth-test", email: args.email });
    if (args.email === "fail@x.test") {
      await ctx.scheduler.runAt(ctx.now(), "email:sendAuthEmail", {
        email: "rollback@x.test",
        template: "verify_email",
        code: "00000000",
      }, { idempotencyKey: "auth:rollback-fail" });
      throw new Error("sign-up rejected");
    }
    if (args.email === "write@x.test") return "user-fixed";
    return id;
  },
});

internalAction("email:sendAuthEmail", {
  args: { email: v.string(), template: v.string(), code: v.optional(v.string()) },
  handler: async () => null,
});

query("whoami", {
  access: { public: "identity for the password test" },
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
            "vitral-auth-m5-{}-{}",
            std::process::id(),
            ulid::Ulid::new()
        ));
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("auth.config.json"), config).unwrap();
        std::fs::write(path.join("password.ts"), source).unwrap();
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

fn full_native() -> Value {
    json!({
        "applicationID": "native-app",
        "methods": ["password"],
        "createUser": "users:createFromAuth",
        "sendEmail": "email:sendAuthEmail"
    })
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

fn fail_view(status: u16, body: &Value) -> (u16, String, BTreeSet<String>) {
    (status, error_text(body).to_string(), keys_of(body))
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

async fn post_json(url: &str, origin: Option<&str>, bearer: Option<&str>, body: Option<Value>) -> Reply {
    exchange(reqwest::Method::POST, url, origin, bearer, body).await
}

async fn start_with(config: &str, source: &str) -> (Scene, TestServer) {
    set_master_key();
    let scene = Scene::write(config, source);
    let server = TestServer::start(&scene.path, false).await.unwrap();
    (scene, server)
}

async fn start_main() -> (Scene, TestServer) {
    start_with(&config_with(full_native()), SCENE).await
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

async fn people(pool: &sqlx::PgPool, email: &str) -> i64 {
    count(
        pool,
        "SELECT count(*)::bigint FROM documents WHERE table_name = 'people' AND data->>'email' = $1",
        &[email],
    )
    .await
}

async fn challenge_open(pool: &sqlx::PgPool, id: &str) -> bool {
    let open: Option<bool> = sqlx::query_scalar(
        "SELECT consumed_at IS NULL FROM auth_challenges WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .unwrap();
    open == Some(true)
}

async fn challenge_stored(pool: &sqlx::PgPool, id: &str) -> bool {
    let n = count(pool, "SELECT count(*)::bigint FROM auth_challenges WHERE id = $1", &[id]).await;
    n == 1
}

struct PendingMail {
    code: Option<String>,
}

async fn pending_mail(pool: &sqlx::PgPool, email: &str, template: &str) -> PendingMail {
    #[derive(sqlx::FromRow)]
    struct Row {
        status: String,
        args: sqlx::types::Json<Value>,
    }
    let row: Option<Row> = sqlx::query_as(
        "SELECT status, args FROM jobs \
         WHERE name = $1 AND args->>'email' = $2 AND args->>'template' = $3 \
         ORDER BY run_at DESC LIMIT 1",
    )
    .bind(SEND)
    .bind(email)
    .bind(template)
    .fetch_optional(pool)
    .await
    .unwrap();
    let Some(row) = row else {
        panic!("no pending email");
    };
    assert_eq!(row.status, "pending");
    assert_eq!(row.args.get("template").and_then(Value::as_str), Some(template));
    let code = row.args.get("code").and_then(Value::as_str).map(str::to_string);
    PendingMail { code }
}

fn eight_digits(code: Option<String>) -> String {
    match code {
        Some(code) if code.len() == 8 && code.bytes().all(|byte| byte.is_ascii_digit()) => code,
        _ => panic!("the code is not 8 digits"),
    }
}

async fn sign_up(base: &str, email: &str, password: &str) -> Reply {
    post_json(
        &format!("{base}/auth/password/sign-up"),
        None,
        None,
        Some(json!({"email": email, "password": password})),
    )
    .await
}

async fn verify(base: &str, id: &str, secret: &str, code: &str) -> Reply {
    post_json(
        &format!("{base}/auth/password/verify"),
        None,
        None,
        Some(json!({"id": id, "browserSecret": secret, "code": code})),
    )
    .await
}

async fn sign_in(base: &str, email: &str, password: &str) -> Reply {
    post_json(
        &format!("{base}/auth/password/sign-in"),
        None,
        None,
        Some(json!({"email": email, "password": password})),
    )
    .await
}

async fn whoami(base: &str, access: &str) -> Reply {
    post_json(
        &format!("{base}/api/query"),
        None,
        Some(access),
        Some(json!({"path": "whoami"})),
    )
    .await
}

fn provider_token(sub: &str) -> String {
    let pem = std::fs::read(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/auth/test-key.pem"),
    )
    .unwrap();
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
        "sid": "clerk-sess",
        "exp": now + 3600,
        "iat": now,
    });
    jsonwebtoken::encode(
        &header,
        &claims,
        &jsonwebtoken::EncodingKey::from_ec_pem(&pem).unwrap(),
    )
    .unwrap()
}

async fn phc_of(pool: &sqlx::PgPool, user_id: &str) -> String {
    sqlx::query_scalar("SELECT phc FROM auth_passwords WHERE user_id = $1")
        .bind(user_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn open_sessions(pool: &sqlx::PgPool, user_id: &str) -> i64 {
    count(
        pool,
        "SELECT count(*)::bigint FROM auth_sessions WHERE user_id = $1 AND revoked_at IS NULL",
        &[user_id],
    )
    .await
}

async fn open_account(base: &str, pool: &sqlx::PgPool, email: &str) -> (String, String) {
    let created = sign_up(base, email, PASSWORD).await;
    assert_eq!(created.status, 200, "{}", error_text(&created.body));
    let (id, secret) = (take_str(&created.body, "id"), take_str(&created.body, "browserSecret"));
    let code = eight_digits(pending_mail(pool, email, "verify_email").await.code);
    let verified = verify(base, &id, &secret, &code).await;
    assert_eq!(verified.status, 200, "{}", error_text(&verified.body));
    let access = take_str(&verified.body, "accessToken");
    let user_id: String = sqlx::query_scalar("SELECT user_id FROM auth_verified_emails WHERE email = $1")
        .bind(email)
        .fetch_one(pool)
        .await
        .unwrap();
    (user_id, access)
}

async fn backend_pid(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>) -> i32 {
    sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut **tx)
        .await
        .unwrap()
}

/// A backend waiting on a row does not show up as an ungranted lock on the table: Postgres
/// puts the wait on `transactionid`. `pg_blocking_pids` does name the holder.
async fn wait_blocked_by(pool: &sqlx::PgPool, pid: i32) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*)::bigint FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))",
        )
        .bind(pid)
        .fetch_one(pool)
        .await
        .unwrap();
        if waiting >= 1 {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "nothing got blocked by backend {pid}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn blocked_pid(pool: &sqlx::PgPool, blocker: i32) -> i32 {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let pid: Option<i32> = sqlx::query_scalar(
            "SELECT pid FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid)) ORDER BY pid LIMIT 1",
        )
        .bind(blocker)
        .fetch_optional(pool)
        .await
        .unwrap();
        if let Some(pid) = pid {
            return pid;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no backend blocked by {blocker} showed up"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn assert_schema_name(schema: &str) {
    assert!(schema.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_'));
}

async fn install_session_gate(pool: &sqlx::PgPool, schema: &str) {
    assert_schema_name(schema);
    sqlx::query(&format!("CREATE TABLE IF NOT EXISTS {schema}.auth_test_gate (id int primary key)"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(&format!("INSERT INTO {schema}.auth_test_gate (id) VALUES (1) ON CONFLICT DO NOTHING"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(&format!(
        "CREATE OR REPLACE FUNCTION {schema}.auth_test_wait_session() RETURNS trigger \
         LANGUAGE plpgsql AS $fn$ \
         BEGIN \
           PERFORM 1 FROM {schema}.auth_test_gate WHERE id = 1 FOR UPDATE; \
           RETURN NEW; \
         END; \
         $fn$"
    ))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(&format!("DROP TRIGGER IF EXISTS auth_test_wait_session ON {schema}.auth_sessions"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(&format!(
        "CREATE TRIGGER auth_test_wait_session BEFORE INSERT ON {schema}.auth_sessions \
         FOR EACH ROW EXECUTE FUNCTION {schema}.auth_test_wait_session()"
    ))
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn sign_up_leaves_no_residue_and_sign_in_does_not_enumerate() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start_main().await;
    let base = http_base(&server.url);
    let pool = server.pool();

    let short = sign_up(&base, "short@x.test", "short").await;
    assert_eq!(short.status, 400, "{}", error_text(&short.body));
    assert_eq!(error_text(&short.body), "password too short");
    assert_eq!(bucket(pool, "sign_up", "ip", "127.0.0.1").await, 0);

    let bad = sign_up(&base, "no-at-sign", PASSWORD).await;
    assert_eq!(bad.status, 400);
    assert_eq!(error_text(&bad.body), "invalid email");
    assert_eq!(bucket(pool, "sign_up", "ip", "127.0.0.1").await, 0);

    let empty = sign_in(&base, "ana@x.test", "").await;
    assert_eq!(empty.status, 400);
    assert_eq!(error_text(&empty.body), "invalid json");
    assert_eq!(bucket(pool, "sign_in", "ip", "127.0.0.1").await, 0);

    let evil = post_json(
        &format!("{base}/auth/password/sign-up"),
        Some("https://evil.test"),
        None,
        Some(json!({"email": "ana@x.test", "password": PASSWORD})),
    )
    .await;
    assert_eq!(evil.status, 403);
    assert_eq!(error_text(&evil.body), "origin not allowed");
    assert!(evil.allow_origin.is_none());
    assert_eq!(bucket(pool, "sign_up", "ip", "127.0.0.1").await, 0);

    let cors = post_json(
        &format!("{base}/auth/password/sign-up"),
        Some("https://app.test"),
        None,
        Some(json!({"email": "ana@x.test", "password": "short"})),
    )
    .await;
    assert_eq!(cors.status, 400);
    assert_eq!(cors.allow_origin.as_deref(), Some("https://app.test"));

    let options = exchange(
        reqwest::Method::OPTIONS,
        &format!("{base}/auth/password/sign-in"),
        Some("https://app.test"),
        None,
        None,
    )
    .await;
    assert_eq!(options.status, 204);
    assert_eq!(options.allow_origin.as_deref(), Some("https://app.test"));

    let thrown = sign_up(&base, " Fail@X.Test ", PASSWORD).await;
    assert_eq!(thrown.status, 200, "{}", error_text(&thrown.body));
    assert_eq!(mail_view(thrown.status, &thrown.body).1, "check your email");
    let (fail_id, fail_secret) = (take_str(&thrown.body, "id"), take_str(&thrown.body, "browserSecret"));
    let fail_code = eight_digits(pending_mail(pool, "fail@x.test", "verify_email").await.code);
    let boom = verify(&base, &fail_id, &fail_secret, &fail_code).await;
    assert_ne!(boom.status, 200);
    assert!(error_text(&boom.body).contains("sign-up rejected"), "the sign-up error did not reach the client");
    let boom_text = boom.body.to_string();
    assert!(!boom_text.contains(PASSWORD), "the response includes the password");
    assert!(!boom_text.contains(&fail_code), "the response includes the code");
    assert!(!boom_text.contains(&fail_secret), "the response includes the secret");
    assert!(challenge_open(pool, &fail_id).await, "the challenge was consumed");
    assert_eq!(people(pool, "fail@x.test").await, 0);
    assert_eq!(count(pool, "SELECT count(*)::bigint FROM auth_verified_emails", &[]).await, 0);
    assert_eq!(count(pool, "SELECT count(*)::bigint FROM auth_passwords", &[]).await, 0);
    assert_eq!(count(pool, "SELECT count(*)::bigint FROM auth_sessions", &[]).await, 0);
    assert_eq!(count(pool, "SELECT count(*)::bigint FROM auth_refresh_tokens", &[]).await, 0);
    assert_eq!(count(pool, "SELECT count(*)::bigint FROM auth_users", &[]).await, 0);
    assert_eq!(
        count(pool, "SELECT count(*)::bigint FROM jobs WHERE idempotency_key = $1", &["auth:rollback-fail"]).await,
        0
    );
    let still = pending_mail(pool, "fail@x.test", "verify_email").await;
    assert!(still.code.is_some());

    let wrote = sign_up(&base, "write@x.test", PASSWORD).await;
    assert_eq!(wrote.status, 200, "{}", error_text(&wrote.body));
    let (write_id, write_secret) = (take_str(&wrote.body, "id"), take_str(&wrote.body, "browserSecret"));
    let write_code = eight_digits(pending_mail(pool, "write@x.test", "verify_email").await.code);
    sqlx::query("INSERT INTO auth_verified_emails (email, user_id) VALUES ('write@x.test', 'user-fixed')")
        .execute(pool)
        .await
        .unwrap();
    let clash = verify(&base, &write_id, &write_secret, &write_code).await;
    assert_eq!(clash.status, 409, "{}", error_text(&clash.body));
    assert_eq!(error_text(&clash.body), "this email is already registered");
    assert!(challenge_open(pool, &write_id).await, "the conflict consumed the challenge");
    assert_eq!(people(pool, "write@x.test").await, 0);
    assert_eq!(
        count(
            pool,
            "SELECT count(*)::bigint FROM auth_verified_emails WHERE email = $1 AND user_id = $2",
            &["write@x.test", "user-fixed"],
        )
        .await,
        1
    );
    assert_eq!(count(pool, "SELECT count(*)::bigint FROM auth_passwords WHERE user_id = $1", &["user-fixed"]).await, 0);
    assert_eq!(count(pool, "SELECT count(*)::bigint FROM auth_sessions WHERE user_id = $1", &["user-fixed"]).await, 0);
    assert_eq!(count(pool, "SELECT count(*)::bigint FROM auth_users WHERE user_id = $1", &["user-fixed"]).await, 0);

    let created = sign_up(&base, " Ana@X.Test ", PASSWORD).await;
    assert_eq!(created.status, 200, "{}", error_text(&created.body));
    let (id, secret) = (take_str(&created.body, "id"), take_str(&created.body, "browserSecret"));
    assert!(challenge_stored(pool, &id).await);
    let code = eight_digits(pending_mail(pool, "ana@x.test", "verify_email").await.code);
    let sign_up_ip = bucket(pool, "sign_up", "ip", "127.0.0.1").await;
    assert!(sign_up_ip >= 1, "the sign-up did not spend the attempt");

    let scanned = exchange(
        reqwest::Method::GET,
        &format!("{base}/auth/password/verify?id={id}&code={code}"),
        None,
        None,
        None,
    )
    .await;
    assert_ne!(scanned.status, 200);
    assert!(challenge_open(pool, &id).await, "a GET consumed the challenge");

    let missing_secret = post_json(
        &format!("{base}/auth/password/verify"),
        None,
        None,
        Some(json!({"id": id, "code": code})),
    )
    .await;
    assert_eq!(missing_secret.status, 400);
    assert_eq!(error_text(&missing_secret.body), "invalid json");
    assert!(challenge_open(pool, &id).await);

    let wrong_secret = verify(&base, &id, "other-browser-secret", &code).await;
    assert_eq!(wrong_secret.status, 400);
    assert_eq!(error_text(&wrong_secret.body), "invalid code");
    assert!(challenge_open(pool, &id).await);

    let before_wrong = bucket(pool, "verification", "ip", "127.0.0.1").await;
    let wrong_code = verify(&base, &id, &secret, "00000000").await;
    assert_eq!(wrong_code.status, 400);
    assert_eq!(error_text(&wrong_code.body), "invalid code");
    assert!(challenge_open(pool, &id).await, "a wrong code consumed the challenge");
    assert_eq!(bucket(pool, "verification", "ip", "127.0.0.1").await, before_wrong + 1);

    let ok = verify(&base, &id, &secret, &code).await;
    assert_eq!(ok.status, 200, "{}", error_text(&ok.body));
    assert_eq!(keys_of(&ok.body), BTreeSet::from(["accessToken".into(), "refreshToken".into()]));
    let access = take_str(&ok.body, "accessToken");
    let refresh = take_str(&ok.body, "refreshToken");
    assert!(!challenge_open(pool, &id).await);
    assert_eq!(bucket(pool, "verification", "ip", "127.0.0.1").await, before_wrong + 1);
    assert_eq!(people(pool, "ana@x.test").await, 1);
    let user_id: String = sqlx::query_scalar("SELECT user_id FROM auth_verified_emails WHERE email = $1")
        .bind("ana@x.test")
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(phc_of(pool, &user_id).await.starts_with("$argon2id$v=19$"), "the sign-up did not store argon2id");
    assert_eq!(count(pool, "SELECT count(*)::bigint FROM auth_users", &[]).await, 0);
    let me = whoami(&base, &access).await;
    assert_eq!(me.status, 200, "{}", error_text(&me.body));
    assert_eq!(me.body["value"]["subject"], user_id);
    assert_eq!(me.body["value"]["email"], "ana@x.test");
    assert!(me.body["value"].get("sid").is_none());

    let again = sign_up(&base, "ana@x.test", PASSWORD).await;
    assert_eq!(mail_view(created.status, &created.body), mail_view(again.status, &again.body));
    let notice_id = take_str(&again.body, "id");
    assert!(!challenge_stored(pool, &notice_id).await, "the notice stored a challenge");
    assert_eq!(people(pool, "ana@x.test").await, 1);
    let notice = pending_mail(pool, "ana@x.test", "sign_up_notice").await;
    assert!(notice.code.is_none(), "the notice carries a code");
    assert_eq!(bucket(pool, "sign_up", "ip", "127.0.0.1").await, sign_up_ip + 1);

    let unknown = sign_in(&base, "nobody@x.test", PASSWORD).await;
    let mismatch = sign_in(&base, "ana@x.test", NEXT_PASSWORD).await;
    assert_eq!(fail_view(unknown.status, &unknown.body), fail_view(mismatch.status, &mismatch.body));
    assert_eq!(unknown.status, 401);
    assert_eq!(error_text(&unknown.body), "incorrect email or password");
    let account_after_miss = bucket(pool, "sign_in", "account", &user_id).await;
    assert_eq!(account_after_miss, 1, "the failure did not keep the account attempt");

    let ip_before = bucket(pool, "sign_in", "ip", "127.0.0.1").await;
    let session = sign_in(&base, "ANA@x.test", PASSWORD).await;
    assert_eq!(session.status, 200, "{}", error_text(&session.body));
    assert_eq!(bucket(pool, "sign_in", "ip", "127.0.0.1").await, ip_before, "the success did not refund the attempt");
    assert_eq!(bucket(pool, "sign_in", "account", &user_id).await, account_after_miss);
    let _second_access = take_str(&session.body, "accessToken");

    let ip_fail = bucket(pool, "sign_in", "ip", "127.0.0.1").await;
    let failed = sign_in(&base, "ana@x.test", NEXT_PASSWORD).await;
    assert_eq!(failed.status, 401);
    assert_eq!(bucket(pool, "sign_in", "ip", "127.0.0.1").await, ip_fail + 1);

    let imported = vitral::auth_password::scrypt_phc_for_test(PASSWORD).await.unwrap();
    assert!(imported.starts_with("$scrypt$"), "the import is not scrypt");
    sqlx::query("UPDATE auth_passwords SET phc = $2 WHERE user_id = $1")
        .bind(&user_id)
        .bind(&imported)
        .execute(pool)
        .await
        .unwrap();
    let sessions_before = count(
        pool,
        "SELECT count(*)::bigint FROM auth_sessions WHERE user_id = $1 AND revoked_at IS NULL",
        &[&user_id],
    )
    .await;
    let scrypt_miss = sign_in(&base, "ana@x.test", NEXT_PASSWORD).await;
    assert_eq!(fail_view(unknown.status, &unknown.body), fail_view(scrypt_miss.status, &scrypt_miss.body));
    assert!(phc_of(pool, &user_id).await.starts_with("$scrypt$"), "a failure rewrote the scrypt hash");

    sqlx::query("INSERT INTO auth_users (user_id, disabled_at) VALUES ($1, now())")
        .bind(&user_id)
        .execute(pool)
        .await
        .unwrap();
    let disabled = sign_in(&base, "ana@x.test", PASSWORD).await;
    assert_eq!(fail_view(unknown.status, &unknown.body), fail_view(disabled.status, &disabled.body));
    assert!(phc_of(pool, &user_id).await.starts_with("$scrypt$"), "a disabled user's hash was rewritten");
    assert_eq!(
        count(
            pool,
            "SELECT count(*)::bigint FROM auth_sessions WHERE user_id = $1 AND revoked_at IS NULL",
            &[&user_id],
        )
        .await,
        sessions_before
    );
    assert_eq!(server.engine.auth().verify(&access).await, Err(AuthFail::NotLoggedIn));
    let closed = whoami(&base, &access).await;
    assert_eq!(closed.status, 401, "{}", error_text(&closed.body));
    assert_eq!(error_text(&closed.body), "NOT_LOGGED_IN");
    let refreshed = post_json(
        &format!("{base}/auth/token/refresh"),
        None,
        None,
        Some(json!({"refreshToken": refresh})),
    )
    .await;
    assert_eq!(refreshed.status, 401);
    assert_eq!(error_text(&refreshed.body), "NOT_LOGGED_IN");
    let still_open: bool = sqlx::query_scalar(
        "SELECT revoked_at IS NULL FROM auth_sessions WHERE user_id = $1 ORDER BY created_at LIMIT 1",
    )
    .bind(&user_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(still_open, "disabling the user is not revoking the session");

    sqlx::query("DELETE FROM auth_users WHERE user_id = $1").bind(&user_id).execute(pool).await.unwrap();
    let rewritten = sign_in(&base, "ana@x.test", PASSWORD).await;
    assert_eq!(rewritten.status, 200, "{}", error_text(&rewritten.body));
    let stored = phc_of(pool, &user_id).await;
    assert!(stored.starts_with("$argon2id$v=19$"), "the scrypt hash did not move to argon2id");
    assert!(stored.contains("m=19456") && stored.contains("t=2") && stored.contains("p=1"), "parameters");
    assert!(!stored.contains("$scrypt$"), "scrypt is still there");

    let provider = post_json(
        &format!("{base}/auth/password/change"),
        None,
        Some(&provider_token(&user_id)),
        Some(json!({"currentPassword": PASSWORD, "newPassword": NEXT_PASSWORD})),
    )
    .await;
    assert_eq!(provider.status, 401);
    assert_eq!(error_text(&provider.body), "invalid token");

    let metas: Vec<String> = sqlx::query_scalar("SELECT meta::text FROM auth_audit").fetch_all(pool).await.unwrap();
    assert!(!metas.is_empty());
    for meta in &metas {
        assert_eq!(meta, "{}");
        assert!(!meta.contains(&fail_code));
        assert!(!meta.contains(&code));
    }
    let failures: i64 = count(pool, "SELECT count(*)::bigint FROM auth_audit WHERE event = $1", &["sign_in_failure"]).await;
    let successes: i64 = count(pool, "SELECT count(*)::bigint FROM auth_audit WHERE event = $1", &["sign_in_success"]).await;
    assert!(failures >= 1 && successes >= 1);

    let mut saw_limit = false;
    for _ in 0..12 {
        let reply = verify(&base, &id, &secret, "11111111").await;
        if reply.status == 429 {
            assert_eq!(error_text(&reply.body), "too many attempts");
            assert!(reply.retry_after.is_some(), "missing Retry-After");
            saw_limit = true;
            break;
        }
        assert_eq!(reply.status, 400);
        assert_eq!(error_text(&reply.body), "invalid code");
    }
    assert!(saw_limit, "verification did not reach the cap");
    let subject = auth_session::token_hash("ana@x.test");
    assert_eq!(bucket(pool, "verification", "account", &subject).await, 10);

    server.shutdown().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn recovery_revokes_every_session_and_change_keeps_the_current_one() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start_main().await;
    let base = http_base(&server.url);
    let pool = server.pool();

    let created = sign_up(&base, "cara@x.test", PASSWORD).await;
    assert_eq!(created.status, 200, "{}", error_text(&created.body));
    let (id, secret) = (take_str(&created.body, "id"), take_str(&created.body, "browserSecret"));
    let code = eight_digits(pending_mail(pool, "cara@x.test", "verify_email").await.code);
    let verified = verify(&base, &id, &secret, &code).await;
    assert_eq!(verified.status, 200, "{}", error_text(&verified.body));
    let access_a = take_str(&verified.body, "accessToken");
    let refresh_a = take_str(&verified.body, "refreshToken");
    let second = sign_in(&base, "cara@x.test", PASSWORD).await;
    assert_eq!(second.status, 200, "{}", error_text(&second.body));
    let access_b = take_str(&second.body, "accessToken");
    let refresh_b = take_str(&second.body, "refreshToken");
    let user_id: String = sqlx::query_scalar("SELECT user_id FROM auth_verified_emails WHERE email = 'cara@x.test'")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(
        count(pool, "SELECT count(*)::bigint FROM auth_sessions WHERE user_id = $1 AND revoked_at IS NULL", &[&user_id]).await,
        2
    );

    let known = post_json(
        &format!("{base}/auth/password/recovery"),
        None,
        None,
        Some(json!({"email": "Cara@X.Test"})),
    )
    .await;
    let unknown = post_json(
        &format!("{base}/auth/password/recovery"),
        None,
        None,
        Some(json!({"email": "nobody@x.test"})),
    )
    .await;
    assert_eq!(mail_view(known.status, &known.body), mail_view(unknown.status, &unknown.body));
    assert_eq!(known.status, 200);
    assert_eq!(mail_view(known.status, &known.body).1, "check your email");
    let (rec_id, rec_secret) = (take_str(&known.body, "id"), take_str(&known.body, "browserSecret"));
    let ghost = take_str(&unknown.body, "id");
    assert!(challenge_stored(pool, &rec_id).await);
    assert!(!challenge_stored(pool, &ghost).await, "an unknown email stored a challenge");
    let rec_code = eight_digits(pending_mail(pool, "cara@x.test", "recovery").await.code);
    assert_eq!(bucket(pool, "recovery", "ip", "127.0.0.1").await, 2);

    let bad = post_json(
        &format!("{base}/auth/password/recovery/complete"),
        None,
        None,
        Some(json!({"id": rec_id, "browserSecret": rec_secret, "code": "00000000", "newPassword": NEXT_PASSWORD})),
    )
    .await;
    assert_eq!(bad.status, 400);
    assert_eq!(error_text(&bad.body), "invalid code");
    assert!(challenge_open(pool, &rec_id).await);

    let ip_before = bucket(pool, "recovery", "ip", "127.0.0.1").await;
    let done = post_json(
        &format!("{base}/auth/password/recovery/complete"),
        None,
        None,
        Some(json!({"id": rec_id, "browserSecret": rec_secret, "code": rec_code, "newPassword": NEXT_PASSWORD})),
    )
    .await;
    assert_eq!(done.status, 200, "{}", error_text(&done.body));
    assert_eq!(keys_of(&done.body), BTreeSet::from(["ok".into()]));
    assert_eq!(done.body["ok"], true);
    assert_eq!(bucket(pool, "recovery", "ip", "127.0.0.1").await, ip_before, "completing did not refund the attempt");
    assert!(!challenge_open(pool, &rec_id).await);
    assert_eq!(
        count(pool, "SELECT count(*)::bigint FROM auth_sessions WHERE user_id = $1 AND revoked_at IS NULL", &[&user_id]).await,
        0
    );
    for access in [&access_a, &access_b] {
        assert_eq!(server.engine.auth().verify(access).await, Err(AuthFail::NotLoggedIn));
        let reply = whoami(&base, access).await;
        assert_eq!(reply.status, 401, "{}", error_text(&reply.body));
        assert_eq!(error_text(&reply.body), "NOT_LOGGED_IN");
    }
    for refresh in [&refresh_a, &refresh_b] {
        let reply = post_json(
            &format!("{base}/auth/token/refresh"),
            None,
            None,
            Some(json!({"refreshToken": refresh})),
        )
        .await;
        assert_eq!(reply.status, 401);
        assert_ne!(reply.status, 200);
    }
    let old = sign_in(&base, "cara@x.test", PASSWORD).await;
    let fresh = sign_in(&base, "cara@x.test", NEXT_PASSWORD).await;
    assert_eq!(old.status, 401);
    assert_eq!(error_text(&old.body), "incorrect email or password");
    assert_eq!(fresh.status, 200, "{}", error_text(&fresh.body));
    let changes: i64 = count(
        pool,
        "SELECT count(*)::bigint FROM auth_audit WHERE event = $1 AND user_id = $2",
        &["password_change", &user_id],
    )
    .await;
    assert!(changes >= 1);

    let other = sign_up(&base, "dana@x.test", PASSWORD).await;
    assert_eq!(other.status, 200, "{}", error_text(&other.body));
    let (dana_id, dana_secret) = (take_str(&other.body, "id"), take_str(&other.body, "browserSecret"));
    let dana_code = eight_digits(pending_mail(pool, "dana@x.test", "verify_email").await.code);
    let dana_verified = verify(&base, &dana_id, &dana_secret, &dana_code).await;
    assert_eq!(dana_verified.status, 200, "{}", error_text(&dana_verified.body));
    let dana_access = take_str(&dana_verified.body, "accessToken");
    let dana_second = sign_in(&base, "dana@x.test", PASSWORD).await;
    assert_eq!(dana_second.status, 200, "{}", error_text(&dana_second.body));
    let dana_access_b = take_str(&dana_second.body, "accessToken");
    let dana_user: String = sqlx::query_scalar("SELECT user_id FROM auth_verified_emails WHERE email = 'dana@x.test'")
        .fetch_one(pool)
        .await
        .unwrap();

    let wrong = post_json(
        &format!("{base}/auth/password/change"),
        None,
        Some(&dana_access),
        Some(json!({"currentPassword": NEXT_PASSWORD, "newPassword": "secure-pass-3"})),
    )
    .await;
    assert_eq!(wrong.status, 401);
    assert_eq!(error_text(&wrong.body), "incorrect password");
    assert_eq!(whoami(&base, &dana_access).await.status, 200);
    assert_eq!(open_sessions(pool, &dana_user).await, 2, "a rejected change closed a session");

    let changed = post_json(
        &format!("{base}/auth/password/change"),
        None,
        Some(&dana_access),
        Some(json!({"currentPassword": PASSWORD, "newPassword": "secure-pass-3"})),
    )
    .await;
    assert_eq!(changed.status, 200, "{}", error_text(&changed.body));
    assert_eq!(changed.body["ok"], true);
    assert_eq!(whoami(&base, &dana_access).await.status, 200, "{}", error_text(&whoami(&base, &dana_access).await.body));
    let closed = whoami(&base, &dana_access_b).await;
    assert_eq!(closed.status, 401);
    assert_eq!(error_text(&closed.body), "NOT_LOGGED_IN");
    assert_eq!(open_sessions(pool, &dana_user).await, 1);
    assert_eq!(notices(pool, "dana@x.test").await, ["password_changed"]);
    assert_eq!(sign_in(&base, "dana@x.test", PASSWORD).await.status, 401);
    assert_eq!(sign_in(&base, "dana@x.test", "secure-pass-3").await.status, 200);

    server.shutdown().await;
}

async fn refresh(base: &str, token: &str) -> Reply {
    post_json(&format!("{base}/auth/token/refresh"), None, None, Some(json!({"refreshToken": token}))).await
}

/// The other sessions lose their refresh token and their live subscriptions. The session that
/// changed the password keeps both, and another user's session does not move.
#[tokio::test]
async fn change_cuts_the_subscriptions_of_the_other_sessions() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start_main().await;
    let base = http_base(&server.url);
    let pool = server.pool();
    let (user_id, first) = open_account(&base, pool, "gala@x.test").await;
    let (stranger_id, stranger) = open_account(&base, pool, "hugo@x.test").await;
    let current = sign_in(&base, "gala@x.test", PASSWORD).await;
    let other = sign_in(&base, "gala@x.test", PASSWORD).await;
    let (current_access, current_refresh) =
        (take_str(&current.body, "accessToken"), take_str(&current.body, "refreshToken"));
    let (other_access, other_refresh) = (take_str(&other.body, "accessToken"), take_str(&other.body, "refreshToken"));

    let mut tabs = Vec::new();
    for access in [&first, &other_access, &current_access, &stranger] {
        let tab = WsClient::connect_anonymous(&server.url).await.unwrap();
        tab.authenticate(Some(access)).await.unwrap();
        let result = tab.subscribe("w", "whoami", json!({})).await.unwrap();
        assert_eq!(result["type"], "result");
        tabs.push(tab);
    }
    for tab in &tabs {
        harness::settle_fanout(&server.engine, tab).await;
    }
    let seen: Vec<usize> = tabs.iter().map(|tab| tab.messages("w").len()).collect();

    let changed = post_json(
        &format!("{base}/auth/password/change"),
        None,
        Some(&current_access),
        Some(json!({"currentPassword": PASSWORD, "newPassword": NEXT_PASSWORD})),
    )
    .await;
    assert_eq!(changed.status, 200, "{}", error_text(&changed.body));
    for tab in &tabs {
        harness::settle_fanout(&server.engine, tab).await;
    }
    for (tab, name) in [(&tabs[0], "first"), (&tabs[1], "other")] {
        let last = tab.messages("w").last().cloned().unwrap_or(Value::Null);
        assert_eq!(last["type"], "error", "{name}");
        assert_eq!(last["message"], "NOT_LOGGED_IN", "{name}");
    }
    assert_eq!(tabs[2].messages("w").len(), seen[2], "the current session moved");
    assert_eq!(tabs[3].messages("w").len(), seen[3], "another user's session moved");

    for access in [&first, &other_access] {
        assert_eq!(server.engine.auth().verify(access).await, Err(AuthFail::NotLoggedIn));
    }
    assert_eq!(whoami(&base, &current_access).await.status, 200);
    assert_eq!(whoami(&base, &stranger).await.status, 200);
    assert_eq!(open_sessions(pool, &user_id).await, 1);
    assert_eq!(open_sessions(pool, &stranger_id).await, 1);
    assert_eq!(
        count(pool, "SELECT count(*)::bigint FROM auth_audit WHERE event = 'revocation' AND user_id = $1", &[&user_id]).await,
        2
    );
    let refused = refresh(&base, &other_refresh).await;
    assert_eq!(refused.status, 401);
    assert_eq!(error_text(&refused.body), "invalid refresh");
    assert_eq!(refresh(&base, &current_refresh).await.status, 200);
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
    let (_scene, server) = start_main().await;
    let base = http_base(&server.url);
    let host = base.trim_start_matches("http://");
    let body = r#"{"email":"nobody@x.test","password":"secure-pass-1"}"#;
    let request = format!(
        "POST /auth/password/sign-in HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nX-Forwarded-For: 6.6.6.6, 1.1.1.1\r\nX-Forwarded-For: 198.51.100.9\r\nX-Real-IP: 203.0.113.8\r\nConnection: close\r\n\r\n{body}",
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
    assert_eq!(status, 401);
    assert_eq!(bucket(server.pool(), "sign_in", "ip", "198.51.100.9").await, 1);
    assert_eq!(bucket(server.pool(), "sign_in", "ip", "127.0.0.1").await, 0);
    assert_eq!(bucket(server.pool(), "sign_in", "ip", "6.6.6.6").await, 0);
    assert_eq!(bucket(server.pool(), "sign_in", "ip", "1.1.1.1").await, 0);
    assert_eq!(bucket(server.pool(), "sign_in", "ip", "203.0.113.8").await, 0);
    server.shutdown().await;
}

#[tokio::test]
async fn callbacks_and_method_fail_clearly() {
    let _env = env_lock().lock().await;
    let who = r#"
query("whoami", {
  access: { public: "identity for the password test" },
  args: {},
  handler: async (ctx) => await ctx.auth.getUserIdentity(),
});
"#;
    let missing = config_with(json!({
        "applicationID": "native-app",
        "methods": ["password"]
    }));
    let (_scene, server) = start_with(&missing, who).await;
    let base = http_base(&server.url);
    let sign = post_json(&format!("{base}/auth/password/sign-up"), None, None, Some(json!({}))).await;
    assert_eq!(sign.status, 400);
    assert_eq!(error_text(&sign.body), "sendEmail is required");
    let verify = post_json(&format!("{base}/auth/password/verify"), None, None, Some(json!({}))).await;
    assert_eq!(verify.status, 400);
    assert_eq!(error_text(&verify.body), "createUser is required");
    server.shutdown().await;

    let public_create = r#"
mutation("users:createFromAuth", {
  access: { public: "test: a public callback does not qualify" },
  args: { email: v.string() },
  returns: v.string(),
  handler: async () => "no",
});
internalAction("email:sendAuthEmail", {
  args: { email: v.string(), template: v.string(), code: v.optional(v.string()) },
  handler: async () => null,
});
"#;
    let (_scene, server) = start_with(&config_with(full_native()), public_create).await;
    let base = http_base(&server.url);
    let verify = post_json(&format!("{base}/auth/password/verify"), None, None, Some(json!({}))).await;
    assert_eq!(verify.status, 400);
    assert_eq!(error_text(&verify.body), "createUser must be an internalMutation");
    server.shutdown().await;

    let bad_send = r#"
internalMutation("users:createFromAuth", {
  args: { email: v.string() },
  returns: v.string(),
  handler: async () => "no",
});
internalMutation("email:sendAuthEmail", {
  args: { email: v.string() },
  handler: async () => null,
});
"#;
    let (_scene, server) = start_with(&config_with(full_native()), bad_send).await;
    let base = http_base(&server.url);
    let sign = post_json(&format!("{base}/auth/password/sign-up"), None, None, Some(json!({}))).await;
    assert_eq!(sign.status, 400);
    assert_eq!(error_text(&sign.body), "sendEmail must be an internalAction");
    let verify = post_json(&format!("{base}/auth/password/verify"), None, None, Some(json!({}))).await;
    assert_eq!(verify.status, 400);
    assert_eq!(error_text(&verify.body), "sendEmail must be an internalAction");
    server.shutdown().await;

    let off = config_with(json!({
        "methods": ["password"],
        "createUser": "users:createFromAuth",
        "sendEmail": "email:sendAuthEmail"
    }));
    let (_scene, server) = start_with(&off, who).await;
    let base = http_base(&server.url);
    let sign = post_json(&format!("{base}/auth/password/sign-in"), None, None, Some(json!({}))).await;
    assert_eq!(sign.status, 400);
    assert_eq!(error_text(&sign.body), "native auth is off");
    server.shutdown().await;

    let other = config_with(json!({
        "applicationID": "native-app",
        "methods": ["otp"]
    }));
    let (_scene, server) = start_with(&other, who).await;
    let base = http_base(&server.url);
    let sign = post_json(&format!("{base}/auth/password/sign-in"), None, None, Some(json!({}))).await;
    assert_eq!(sign.status, 400);
    assert_eq!(error_text(&sign.body), "method unavailable");
    server.shutdown().await;
}

#[tokio::test]
async fn sign_in_cap_does_not_enumerate() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start_main().await;
    let base = http_base(&server.url);
    let pool = server.pool();
    let (user_id, _access) = open_account(&base, pool, "eva@x.test").await;
    let unknown_email = "nobody-eva@x.test";

    let mut known = Vec::new();
    for _ in 0..11 {
        known.push(sign_in(&base, "eva@x.test", NEXT_PASSWORD).await);
    }
    let mut unknown = Vec::new();
    for _ in 0..11 {
        unknown.push(sign_in(&base, unknown_email, NEXT_PASSWORD).await);
    }

    for index in 0..10 {
        assert_eq!(known[index].status, 401, "attempt {}", index + 1);
        assert_eq!(unknown[index].status, 401, "attempt {}", index + 1);
        assert_eq!(
            fail_view(known[index].status, &known[index].body),
            fail_view(unknown[index].status, &unknown[index].body),
            "attempt {}",
            index + 1
        );
    }
    let known11 = &known[10];
    let unknown11 = &unknown[10];
    assert_eq!(known11.body, unknown11.body);
    assert_eq!(fail_view(known11.status, &known11.body), fail_view(unknown11.status, &unknown11.body));
    assert_eq!(known11.status, 429);
    assert_eq!(error_text(&known11.body), "too many attempts");
    assert!(known11.retry_after.is_some(), "missing Retry-After");
    assert!(unknown11.retry_after.is_some(), "missing Retry-After");
    assert_eq!(bucket(pool, "sign_in", "account", &user_id).await, 10);
    assert_eq!(bucket(pool, "sign_in", "account", &auth_session::token_hash("eva@x.test")).await, 0);
    assert_eq!(
        bucket(pool, "sign_in", "account", &auth_session::token_hash(unknown_email)).await,
        10
    );
    assert_eq!(bucket(pool, "sign_in", "ip", "127.0.0.1").await, 22);
    server.shutdown().await;
}

#[tokio::test]
async fn sign_in_does_not_rewrite_a_changed_phc() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start_main().await;
    let base = http_base(&server.url);
    let pool = server.pool();
    let (user_id, _access) = open_account(&base, pool, "iris@x.test").await;
    let imported = vitral::auth_password::scrypt_phc_for_test(PASSWORD).await.unwrap();
    sqlx::query("UPDATE auth_passwords SET phc = $2 WHERE user_id = $1")
        .bind(&user_id)
        .bind(&imported)
        .execute(pool)
        .await
        .unwrap();
    let fresh = vitral::auth_password::hash_password(NEXT_PASSWORD).await.unwrap();
    let before = open_sessions(pool, &user_id).await;

    let mut hold = pool.begin().await.unwrap();
    let pid = backend_pid(&mut hold).await;
    sqlx::query("SELECT phc FROM auth_passwords WHERE user_id = $1 FOR UPDATE")
        .bind(&user_id)
        .execute(&mut *hold)
        .await
        .unwrap();
    sqlx::query("UPDATE auth_passwords SET phc = $2, updated_at = now() WHERE user_id = $1")
        .bind(&user_id)
        .bind(&fresh)
        .execute(&mut *hold)
        .await
        .unwrap();

    let base_for_sign = base.clone();
    let sign_task = tokio::spawn(async move { sign_in(&base_for_sign, "iris@x.test", PASSWORD).await });
    wait_blocked_by(pool, pid).await;
    hold.commit().await.unwrap();
    let reply = sign_task.await.unwrap();

    assert_eq!(reply.status, 401);
    assert_eq!(error_text(&reply.body), "incorrect email or password");
    let stored = phc_of(pool, &user_id).await;
    assert!(stored == fresh, "sign-in rewrote the PHC");
    assert_eq!(open_sessions(pool, &user_id).await, before);
    assert_eq!(sign_in(&base, "iris@x.test", PASSWORD).await.status, 401);
    assert_eq!(sign_in(&base, "iris@x.test", NEXT_PASSWORD).await.status, 200);
    server.shutdown().await;
}

#[tokio::test]
async fn change_does_not_overwrite_an_already_changed_phc() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start_main().await;
    let base = http_base(&server.url);
    let pool = server.pool();
    let (user_id, access) = open_account(&base, pool, "luz@x.test").await;
    let fresh = vitral::auth_password::hash_password(NEXT_PASSWORD).await.unwrap();
    let before = open_sessions(pool, &user_id).await;

    let mut hold = pool.begin().await.unwrap();
    let pid = backend_pid(&mut hold).await;
    sqlx::query("SELECT phc FROM auth_passwords WHERE user_id = $1 FOR UPDATE")
        .bind(&user_id)
        .execute(&mut *hold)
        .await
        .unwrap();
    sqlx::query("UPDATE auth_passwords SET phc = $2, updated_at = now() WHERE user_id = $1")
        .bind(&user_id)
        .bind(&fresh)
        .execute(&mut *hold)
        .await
        .unwrap();

    let base_for_change = base.clone();
    let access_for_change = access.clone();
    let change_task = tokio::spawn(async move {
        post_json(
            &format!("{base_for_change}/auth/password/change"),
            None,
            Some(&access_for_change),
            Some(json!({"currentPassword": PASSWORD, "newPassword": "secure-pass-3"})),
        )
        .await
    });
    wait_blocked_by(pool, pid).await;
    hold.commit().await.unwrap();
    let reply = change_task.await.unwrap();

    assert_eq!(reply.status, 401);
    assert_eq!(error_text(&reply.body), "incorrect password");
    let stored = phc_of(pool, &user_id).await;
    assert!(stored == fresh, "the change overwrote the PHC");
    assert_eq!(open_sessions(pool, &user_id).await, before);
    assert_eq!(whoami(&base, &access).await.status, 200);
    assert_eq!(sign_in(&base, "luz@x.test", PASSWORD).await.status, 401);
    assert_eq!(sign_in(&base, "luz@x.test", "secure-pass-3").await.status, 401);
    assert_eq!(sign_in(&base, "luz@x.test", NEXT_PASSWORD).await.status, 200);
    server.shutdown().await;
}

#[tokio::test]
async fn recovery_revokes_session_that_entered_under_lock() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start_main().await;
    let base = http_base(&server.url);
    let pool = server.pool();
    let schema = server.schema().to_string();
    let (user_id, access) = open_account(&base, pool, "nora@x.test").await;
    let started = post_json(
        &format!("{base}/auth/password/recovery"),
        None,
        None,
        Some(json!({"email": "nora@x.test"})),
    )
    .await;
    assert_eq!(started.status, 200, "{}", error_text(&started.body));
    let (rec_id, rec_secret) = (take_str(&started.body, "id"), take_str(&started.body, "browserSecret"));
    let rec_code = eight_digits(pending_mail(pool, "nora@x.test", "recovery").await.code);

    // Sign-in verifies the PHC, takes FOR SHARE, and stalls on the session INSERT.
    // Recovery, already blocked on the UPDATE of that row, continues once the lock
    // is released: its revoke runs in a separate statement and sees the just-committed session.
    install_session_gate(pool, &schema).await;
    let mut gate = pool.begin().await.unwrap();
    let gate_pid = backend_pid(&mut gate).await;
    sqlx::query("SELECT id FROM auth_test_gate WHERE id = 1 FOR UPDATE")
        .execute(&mut *gate)
        .await
        .unwrap();

    let base_for_sign = base.clone();
    let sign_task = tokio::spawn(async move { sign_in(&base_for_sign, "nora@x.test", PASSWORD).await });
    let sign_pid = blocked_pid(pool, gate_pid).await;

    let base_for_recovery = base.clone();
    let rec_task = tokio::spawn(async move {
        post_json(
            &format!("{base_for_recovery}/auth/password/recovery/complete"),
            None,
            None,
            Some(json!({
                "id": rec_id,
                "browserSecret": rec_secret,
                "code": rec_code,
                "newPassword": NEXT_PASSWORD
            })),
        )
        .await
    });
    wait_blocked_by(pool, sign_pid).await;
    gate.rollback().await.unwrap();

    let signed = sign_task.await.unwrap();
    let done = rec_task.await.unwrap();
    assert_eq!(signed.status, 200, "{}", error_text(&signed.body));
    assert_eq!(done.status, 200, "{}", error_text(&done.body));
    let racing = take_str(&signed.body, "accessToken");
    assert_eq!(open_sessions(pool, &user_id).await, 0);
    assert_eq!(server.engine.auth().verify(&access).await, Err(AuthFail::NotLoggedIn));
    assert_eq!(server.engine.auth().verify(&racing).await, Err(AuthFail::NotLoggedIn));
    assert_eq!(whoami(&base, &access).await.status, 401);
    assert_eq!(whoami(&base, &racing).await.status, 401);

    sqlx::query("DROP TRIGGER IF EXISTS auth_test_wait_session ON auth_sessions")
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(sign_in(&base, "nora@x.test", PASSWORD).await.status, 401);
    assert_eq!(sign_in(&base, "nora@x.test", NEXT_PASSWORD).await.status, 200);
    server.shutdown().await;
}

/// A Better Auth hash (`salt:key`, scrypt N=2^14 r=16 p=1, salt = hex text, NFKC)
/// verifies on sign-in and is rewritten to argon2id. The vector lives in the fixture.
#[tokio::test]
async fn better_auth_hash_signs_in_and_moves_to_argon2id() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start_main().await;
    let base = http_base(&server.url);
    let pool = server.pool();
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/auth_import/better_auth_scrypt.json");
    let fixture: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    for (n, vector) in fixture["vectors"].as_array().unwrap().iter().enumerate() {
        let password = vector["password"].as_str().unwrap();
        let hash = vector["hash"].as_str().unwrap();
        let phc = vitral::auth_password::better_auth_to_phc(hash).unwrap();
        assert!(phc.starts_with("$scrypt$ln=14,r=16,p=1$"));
        let user_id = format!("ba-user-{n}");
        let email = format!("ba{n}@x.test");
        sqlx::query("INSERT INTO auth_passwords (user_id, phc) VALUES ($1, $2)")
            .bind(&user_id)
            .bind(&phc)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO auth_verified_emails (email, user_id) VALUES ($1, $2)")
            .bind(&email)
            .bind(&user_id)
            .execute(pool)
            .await
            .unwrap();
        let wrong = sign_in(&base, &email, "some-other-password").await;
        assert_eq!(wrong.status, 401, "{}", error_text(&wrong.body));
        assert_eq!(phc_of(pool, &user_id).await, phc, "a failure does not rewrite");
        if let Some(normalized) = vector["normalized"].as_str() {
            // The NFKC form also signs in: it is the one Better Auth hashed.
            assert_ne!(normalized, password);
            let ok = sign_in(&base, &email, normalized).await;
            assert_eq!(ok.status, 200, "{}", error_text(&ok.body));
            sqlx::query("UPDATE auth_passwords SET phc = $2 WHERE user_id = $1")
                .bind(&user_id)
                .bind(&phc)
                .execute(pool)
                .await
                .unwrap();
        }
        let ok = sign_in(&base, &email, password).await;
        assert_eq!(ok.status, 200, "{}", error_text(&ok.body));
        let stored = phc_of(pool, &user_id).await;
        assert!(stored.starts_with("$argon2id$v=19$"), "did not move to argon2id");
        // The rehash is of the password as typed: the same one signs in again.
        let again = sign_in(&base, &email, password).await;
        assert_eq!(again.status, 200, "{}", error_text(&again.body));
    }
    assert_eq!(vitral::auth_password::hashes_in_flight(), 0);
    server.shutdown().await;
}
