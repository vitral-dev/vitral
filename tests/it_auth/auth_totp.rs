//! TOTP and backup codes. Each test opens its own schema and pool.
//! Never prints secrets, codes, or tokens.
#![allow(clippy::await_holding_lock, clippy::too_many_lines, clippy::cognitive_complexity)]

use std::path::PathBuf;

use base64::Engine as _;
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use vitral::auth_session;
use vitral::auth_totp;
use vitral::envvars;
use vitral::harness::TestServer;
use crate::support::{env_lock, set_master_key};

const PASSWORD: &str = "secure-pass-1";
const SEND: &str = "email:sendAuthEmail";
const ORIGIN: &str = "https://app.test";

const SCENE: &str = r#"
internalMutation("users:createFromAuth", {
  args: { email: v.string() },
  returns: v.string(),
  handler: async (ctx, args) => {
    const id = args.email === "write@x.test" ? "user-fixed" : ctx.newId();
    await ctx.db.insert("people", { id, tenantId: "auth-test", email: args.email });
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
  access: { public: "identity for the totp test" },
  args: {},
  handler: async (ctx) => await ctx.auth.getUserIdentity(),
});
"#;

struct Scene {
    path: PathBuf,
}

impl Scene {
    fn write(config: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "vitral-auth-m8-{}-{}",
            std::process::id(),
            ulid::Ulid::new()
        ));
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("auth.config.json"), config).unwrap();
        std::fs::write(path.join("totp.ts"), SCENE).unwrap();
        Self { path }
    }
}

impl Drop for Scene {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn config_with(methods: &[&str]) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/auth/auth.config.json");
    let mut value: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    value["native"] = json!({
        "applicationID": "native-app",
        "methods": methods,
        "createUser": "users:createFromAuth",
        "sendEmail": SEND
    });
    if value.get("allowedOrigins").is_none() {
        value["allowedOrigins"] = json!([ORIGIN]);
    }
    value.to_string()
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

async fn post_json(url: &str, origin: Option<&str>, bearer: Option<&str>, body: Option<Value>) -> Reply {
    let client = reqwest::Client::new();
    let mut req = client.post(url);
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

async fn start_with(methods: &[&str]) -> (Scene, TestServer) {
    set_master_key();
    let scene = Scene::write(&config_with(methods));
    let server = TestServer::start(&scene.path, false).await.unwrap();
    (scene, server)
}

async fn count(pool: &sqlx::PgPool, sql: &str, binds: &[&str]) -> i64 {
    let mut query = sqlx::query_scalar::<_, i64>(sql);
    for bind in binds {
        query = query.bind(*bind);
    }
    query.fetch_one(pool).await.unwrap()
}

async fn open_sessions(pool: &sqlx::PgPool, user: &str) -> i64 {
    count(
        pool,
        "SELECT count(*)::bigint FROM auth_sessions WHERE user_id = $1 AND revoked_at IS NULL",
        &[user],
    )
    .await
}

async fn audit_count(pool: &sqlx::PgPool, user: &str, event: &str) -> i64 {
    count(
        pool,
        "SELECT count(*)::bigint FROM auth_audit WHERE user_id = $1 AND event = $2",
        &[user, event],
    )
    .await
}

async fn totp_bucket(pool: &sqlx::PgPool, kind: &str, subject: &str) -> i32 {
    let n: Option<i32> = sqlx::query_scalar(
        "SELECT count FROM auth_rate_limits WHERE scope = 'totp' AND subject_kind = $1 AND subject = $2",
    )
    .bind(kind)
    .bind(subject)
    .fetch_optional(pool)
    .await
    .unwrap();
    n.unwrap_or(0)
}

async fn user_id_of(pool: &sqlx::PgPool, email: &str) -> String {
    sqlx::query_scalar("SELECT user_id FROM auth_verified_emails WHERE email = $1")
        .bind(email)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn totp_status(pool: &sqlx::PgPool, user: &str) -> Option<String> {
    sqlx::query_scalar("SELECT status FROM auth_totp WHERE user_id = $1")
        .bind(user)
        .fetch_optional(pool)
        .await
        .unwrap()
}

async fn counter_of(pool: &sqlx::PgPool, user: &str) -> Option<i64> {
    sqlx::query_scalar("SELECT last_used_counter FROM auth_totp WHERE user_id = $1")
        .bind(user)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn job_code(pool: &sqlx::PgPool, email: &str, template: &str) -> String {
    let code: Option<String> = sqlx::query_scalar(
        "SELECT args->>'code' FROM jobs \
         WHERE name = $1 AND args->>'email' = $2 AND args->>'template' = $3 \
         ORDER BY run_at DESC LIMIT 1",
    )
    .bind(SEND)
    .bind(email)
    .bind(template)
    .fetch_optional(pool)
    .await
    .unwrap();
    match code {
        Some(code) if code.len() == 8 && code.bytes().all(|byte| byte.is_ascii_digit()) => code,
        _ => panic!("the email code is not 8 digits"),
    }
}

async fn sign_up(base: &str, email: &str) -> Reply {
    post_json(
        &format!("{base}/auth/password/sign-up"),
        None,
        None,
        Some(json!({"email": email, "password": PASSWORD})),
    )
    .await
}

async fn verify_email(base: &str, id: &str, secret: &str, code: &str) -> Reply {
    post_json(
        &format!("{base}/auth/password/verify"),
        None,
        None,
        Some(json!({"id": id, "browserSecret": secret, "code": code})),
    )
    .await
}

async fn sign_in(base: &str, email: &str) -> Reply {
    post_json(
        &format!("{base}/auth/password/sign-in"),
        None,
        None,
        Some(json!({"email": email, "password": PASSWORD})),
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

async fn enroll(base: &str, access: &str, origin: Option<&str>) -> Reply {
    post_json(
        &format!("{base}/auth/totp/enroll"),
        origin,
        Some(access),
        Some(json!({})),
    )
    .await
}

async fn enroll_complete(base: &str, access: &str, code: &str) -> Reply {
    post_json(
        &format!("{base}/auth/totp/enroll/complete"),
        None,
        Some(access),
        Some(json!({"code": code})),
    )
    .await
}

async fn verify_login(base: &str, id: &str, token: &str, proof: Value) -> Reply {
    let mut body = proof;
    body["id"] = json!(id);
    body["mfaToken"] = json!(token);
    post_json(&format!("{base}/auth/totp/verify"), None, None, Some(body)).await
}

async fn verify_step(base: &str, access: &str, proof: Value) -> Reply {
    post_json(
        &format!("{base}/auth/totp/verify"),
        None,
        Some(access),
        Some(proof),
    )
    .await
}

fn expect_ok(reply: &Reply) {
    assert_eq!(reply.status, 200, "{}", error_text(&reply.body));
}

fn tokens_of(body: &Value) -> (String, String) {
    assert!(body.get("mfaRequired").is_none(), "did not expect a challenge");
    (take_str(body, "accessToken"), take_str(body, "refreshToken"))
}

fn mfa_of(body: &Value) -> (String, String) {
    assert_eq!(body.get("mfaRequired").and_then(Value::as_bool), Some(true));
    assert!(body.get("accessToken").is_none(), "the first factor opened a session");
    assert!(body.get("refreshToken").is_none(), "the first factor opened a session");
    assert!(body.get("secret").is_none(), "the secret came back in the challenge");
    (take_str(body, "id"), take_str(body, "mfaToken"))
}

fn payload(token: &str) -> Value {
    let part = token.split('.').nth(1).unwrap_or("");
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(part).unwrap_or_default();
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

fn assert_amr(token: &str, expected: &[&str]) {
    let claims = payload(token);
    let got: Vec<&str> = claims
        .get("amr")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    assert_eq!(got, expected);
    let auth_time = claims.get("auth_time").and_then(Value::as_u64);
    assert!(auth_time.is_some(), "missing auth_time");
    assert_eq!(auth_time, claims.get("iat").and_then(Value::as_u64));
    assert!(claims.get("secret").is_none());
}

fn assert_no_amr(token: &str) {
    let claims = payload(token);
    assert!(claims.get("amr").is_none(), "the access token carries amr");
    assert!(claims.get("auth_time").is_none(), "the access token carries auth_time");
}

fn secret_of(body: &Value) -> String {
    let secret = take_str(body, "secret");
    let uri = take_str(body, "otpauthUri");
    assert!(uri.contains("algorithm=SHA1"), "otpauth without SHA1");
    assert!(uri.contains("digits=6") && uri.contains("period=30"), "otpauth without period");
    assert!(uri.contains(&secret), "otpauth without the secret");
    assert_eq!(body.as_object().map(|map| map.len()).unwrap_or(0), 2);
    secret
}

fn backup_codes(body: &Value) -> Vec<String> {
    let Some(items) = body.get("backupCodes").and_then(Value::as_array) else {
        panic!("missing the backup codes");
    };
    assert_eq!(items.len(), 10, "expected 10 codes");
    let mut out = Vec::with_capacity(10);
    for item in items {
        let Some(code) = item.as_str() else {
            panic!("invalid backup code");
        };
        assert_eq!(code.chars().count(), 10, "backup code length");
        out.push(code.to_string());
    }
    assert!(body.get("secret").is_none(), "the secret came back with the backup codes");
    out
}

fn code_after(secret: &str, last: Option<i64>) -> String {
    let now = i64::try_from(auth_totp::current_step()).unwrap_or(0);
    let step = match last {
        Some(used) if used >= now => used + 1,
        _ => now,
    };
    assert!(
        (now - 1..=now + 1).contains(&step),
        "the step fell outside the window"
    );
    if let Some(used) = last {
        assert!(step > used, "the step does not advance the counter");
    }
    let Some(step) = u64::try_from(step).ok() else {
        panic!("negative step");
    };
    auth_totp::code_for_step_b32(secret, step).unwrap_or_else(|| panic!("no code for the step"))
}

fn not_this(secret: &str) -> String {
    let now = auth_totp::current_step();
    let mut banned = Vec::new();
    for step in [now.saturating_sub(1), now, now.saturating_add(1)] {
        if let Some(code) = auth_totp::code_for_step_b32(secret, step) {
            banned.push(code);
        }
    }
    for candidate in ["000000", "111111", "222222", "333333", "444444", "555555"] {
        if !banned.iter().any(|item| item == candidate) {
            return candidate.to_string();
        }
    }
    panic!("no wrong code available");
}

fn absent(hay: &str, needle: &str) {
    assert!(!hay.contains(needle), "the secret showed up");
}

async fn stored_text(pool: &sqlx::PgPool, sql: &str) -> String {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

async fn open_account(base: &str, pool: &sqlx::PgPool, email: &str) -> (String, String) {
    let created = sign_up(base, email).await;
    expect_ok(&created);
    let id = take_str(&created.body, "id");
    let secret = take_str(&created.body, "browserSecret");
    let code = job_code(pool, email, "verify_email").await;
    let verified = verify_email(base, &id, &secret, &code).await;
    expect_ok(&verified);
    let (access, _) = tokens_of(&verified.body);
    assert_no_amr(&access);
    let user = user_id_of(pool, email).await;
    (user, access)
}

async fn hashes_of(pool: &sqlx::PgPool, user: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT code_hash FROM auth_backup_codes WHERE user_id = $1")
        .bind(user)
        .fetch_all(pool)
        .await
        .unwrap()
}

fn hashes_match(hashes: &[String], codes: &[String]) {
    assert_eq!(hashes.len(), codes.len());
    for code in codes {
        let hash = auth_session::token_hash(code);
        assert!(hashes.iter().any(|item| item == &hash), "missing the hash");
        assert!(hashes.iter().all(|item| item != code), "the code was stored in plaintext");
        assert!(item_is_hex(&hash), "the hash is not hex");
    }
}

fn item_is_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

async fn insert_active(pool: &sqlx::PgPool, user: &str, secret: &str) {
    let key = envvars::master_key().unwrap().unwrap();
    let (nonce, ct) = envvars::encrypt(&key, &format!("totp:{user}"), secret).unwrap();
    sqlx::query(
        "INSERT INTO auth_totp (user_id, status, secret_ciphertext, secret_nonce, confirmed_at) \
         VALUES ($1, 'active', $2, $3, now())",
    )
    .bind(user)
    .bind(ct)
    .bind(nonce)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn pending_does_not_require_second_factor_and_active_does() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start_with(&["password", "magic", "totp"]).await;
    let base = http_base(&server.url);
    let pool = server.pool();
    let (user, access) = open_account(&base, pool, "ana@x.test").await;
    assert_eq!(open_sessions(pool, &user).await, 1);
    assert_eq!(audit_count(pool, &user, "sign_in_success").await, 1);
    let me = whoami(&base, &access).await;
    expect_ok(&me);
    assert!(me.body["value"].get("amr").is_none());
    assert!(me.body["value"].get("sid").is_none());

    let started = enroll(&base, &access, None).await;
    expect_ok(&started);
    let secret_pending = secret_of(&started.body);
    assert_eq!(totp_status(pool, &user).await.as_deref(), Some("pending"));

    let still = sign_in(&base, "ana@x.test").await;
    expect_ok(&still);
    let (plain, _) = tokens_of(&still.body);
    assert_no_amr(&plain);
    assert_eq!(open_sessions(pool, &user).await, 2);
    assert_eq!(audit_count(pool, &user, "sign_in_success").await, 2);

    let fake_id = "0123456789abcdef0123456789abcdef";
    let fake_token = "a".repeat(43);
    sqlx::query(
        "INSERT INTO auth_mfa_challenges (id, user_id, token_hash, factor, expires_at) \
         VALUES ($1, $2, $3, 'password', now() + interval '5 minutes')",
    )
    .bind(fake_id)
    .bind(&user)
    .bind(auth_session::token_hash(&fake_token))
    .execute(pool)
    .await
    .unwrap();
    let blocked = verify_login(&base, fake_id, &fake_token, json!({"code": "000000"})).await;
    assert_eq!(blocked.status, 400);
    assert_eq!(error_text(&blocked.body), "invalid code");
    assert_eq!(open_sessions(pool, &user).await, 2);
    assert_eq!(totp_status(pool, &user).await.as_deref(), Some("pending"));

    let wrong = enroll_complete(&base, &access, &not_this(&secret_pending)).await;
    assert_eq!(wrong.status, 400);
    assert_eq!(error_text(&wrong.body), "invalid code");
    assert!(wrong.body.get("backupCodes").is_none(), "a wrong code printed backup codes");
    assert_eq!(totp_status(pool, &user).await.as_deref(), Some("pending"));
    assert!(counter_of(pool, &user).await.is_none());
    assert_eq!(
        count(pool, "SELECT count(*)::bigint FROM auth_backup_codes WHERE user_id = $1", &[&user]).await,
        0
    );

    let replaced = enroll(&base, &access, None).await;
    expect_ok(&replaced);
    let secret = secret_of(&replaced.body);
    assert!(secret != secret_pending, "the enrollment did not replace the pending factor");
    assert_eq!(
        count(pool, "SELECT count(*)::bigint FROM auth_totp WHERE user_id = $1", &[&user]).await,
        1
    );

    let done = enroll_complete(&base, &access, &code_after(&secret, None)).await;
    expect_ok(&done);
    let codes = backup_codes(&done.body);
    assert_eq!(totp_status(pool, &user).await.as_deref(), Some("active"));
    assert!(counter_of(pool, &user).await.is_some());
    assert_eq!(audit_count(pool, &user, "factor_add").await, 1);
    hashes_match(&hashes_of(pool, &user).await, &codes);
    let meta: sqlx::types::Json<Value> = sqlx::query_scalar(
        "SELECT meta FROM auth_audit WHERE user_id = $1 AND event = 'factor_add'",
    )
    .bind(&user)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(meta.0, json!({ "method": "totp" }));

    let again = enroll(&base, &access, None).await;
    assert_eq!(again.status, 409);
    assert_eq!(error_text(&again.body), "a factor is already active");
    absent(&again.body.to_string(), &secret);

    let ct: Vec<u8> = sqlx::query_scalar("SELECT secret_ciphertext FROM auth_totp WHERE user_id = $1")
        .bind(&user)
        .fetch_one(pool)
        .await
        .unwrap();
    let nonce: Vec<u8> = sqlx::query_scalar("SELECT secret_nonce FROM auth_totp WHERE user_id = $1")
        .bind(&user)
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(ct.windows(secret.len()).all(|window| window != secret.as_bytes()), "secret in plaintext");
    let key = envvars::master_key().unwrap().unwrap();
    assert!(envvars::decrypt(&key, "totp:other", &nonce, &ct).is_err());
    assert!(envvars::decrypt(&[7_u8; 32], &format!("totp:{user}"), &nonce, &ct).is_err());
    let opened = envvars::decrypt(&key, &format!("totp:{user}"), &nonce, &ct).unwrap();
    assert!(
        bool::from(opened.as_bytes().ct_eq(secret.as_bytes())),
        "the user's aad does not decrypt"
    );

    let challenged = sign_in(&base, "ana@x.test").await;
    expect_ok(&challenged);
    let (mfa_id, mfa_token) = mfa_of(&challenged.body);
    assert_eq!(open_sessions(pool, &user).await, 2);
    assert_eq!(audit_count(pool, &user, "sign_in_success").await, 2);

    let proof = code_after(&secret, counter_of(pool, &user).await);
    let session = verify_login(&base, &mfa_id, &mfa_token, json!({"code": proof})).await;
    expect_ok(&session);
    let (step_access, refresh) = tokens_of(&session.body);
    assert_amr(&step_access, &["password", "totp"]);
    assert_eq!(open_sessions(pool, &user).await, 3);
    assert_eq!(audit_count(pool, &user, "sign_in_success").await, 3);
    let sid = take_str(&payload(&step_access), "sid");
    let stepped = whoami(&base, &step_access).await;
    expect_ok(&stepped);
    assert_eq!(stepped.body["value"]["amr"], json!(["password", "totp"]));
    assert!(stepped.body["value"]["auth_time"].as_u64().is_some());
    assert!(stepped.body["value"].get("sid").is_none());
    let ident = take_str(&stepped.body["value"], "tokenIdentifier");
    assert!(ident.contains('|') && !ident.ends_with('|'));
    absent(&stepped.body.to_string(), &secret);

    let replay_in = sign_in(&base, "ana@x.test").await;
    expect_ok(&replay_in);
    let (replay_id, replay_token) = mfa_of(&replay_in.body);
    let before = counter_of(pool, &user).await;
    let replay = verify_login(&base, &replay_id, &replay_token, json!({"code": proof})).await;
    assert_eq!(replay.status, 400);
    assert_eq!(error_text(&replay.body), "invalid code");
    assert_eq!(counter_of(pool, &user).await, before);
    assert_eq!(open_sessions(pool, &user).await, 3);

    let step = verify_step(&base, &step_access, json!({"backupCode": codes[0]})).await;
    expect_ok(&step);
    assert!(step.body.get("refreshToken").is_none(), "the step-up rotated the refresh token");
    let stepped_access = take_str(&step.body, "accessToken");
    assert_amr(&stepped_access, &["totp"]);
    assert_eq!(take_str(&payload(&stepped_access), "sid"), sid);
    assert_eq!(open_sessions(pool, &user).await, 3);
    let step_me = whoami(&base, &stepped_access).await;
    expect_ok(&step_me);
    assert_eq!(step_me.body["value"]["amr"], json!(["totp"]));
    assert!(step_me.body["value"].get("sid").is_none());

    let refreshed = post_json(
        &format!("{base}/auth/token/refresh"),
        None,
        None,
        Some(json!({"refreshToken": refresh})),
    )
    .await;
    expect_ok(&refreshed);
    let (fresh, _) = tokens_of(&refreshed.body);
    assert_no_amr(&fresh);
    let fresh_me = whoami(&base, &fresh).await;
    expect_ok(&fresh_me);
    assert!(fresh_me.body["value"].get("amr").is_none());
    assert!(fresh_me.body["value"].get("auth_time").is_none());
    assert_eq!(fresh_me.body["value"]["subject"], user);

    let magic = post_json(
        &format!("{base}/auth/email/magic"),
        None,
        None,
        Some(json!({"email": "ana@x.test"})),
    )
    .await;
    expect_ok(&magic);
    let magic_id = take_str(&magic.body, "id");
    let browser = take_str(&magic.body, "browserSecret");
    let magic_code = job_code(pool, "ana@x.test", "magic").await;
    let magic_done = post_json(
        &format!("{base}/auth/email/magic/complete"),
        None,
        None,
        Some(json!({"id": magic_id, "browserSecret": browser, "code": magic_code})),
    )
    .await;
    expect_ok(&magic_done);
    let (email_id, email_token) = mfa_of(&magic_done.body);
    assert_eq!(open_sessions(pool, &user).await, 3);
    let email_session = verify_login(&base, &email_id, &email_token, json!({"backupCode": codes[1]})).await;
    expect_ok(&email_session);
    let (email_access, _) = tokens_of(&email_session.body);
    assert_amr(&email_access, &["magic", "totp"]);
    assert_eq!(open_sessions(pool, &user).await, 4);

    let audit = stored_text(pool, "SELECT coalesce(string_agg(meta::text, ''), '') FROM auth_audit").await;
    let jobs = stored_text(pool, "SELECT coalesce(string_agg(args::text, ''), '') FROM jobs").await;
    let logs = stored_text(pool, "SELECT coalesce(string_agg(message, ''), '') FROM function_logs").await;
    absent(&audit, &secret);
    absent(&jobs, &secret);
    absent(&logs, &secret);
    for code in &codes {
        absent(&audit, code);
        absent(&jobs, code);
        absent(&logs, code);
    }
}

#[tokio::test]
async fn backup_code_works_once_and_regenerating_invalidates_the_set() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start_with(&["password", "totp"]).await;
    let base = http_base(&server.url);
    let pool = server.pool();
    let (user, access) = open_account(&base, pool, "bia@x.test").await;
    let started = enroll(&base, &access, None).await;
    expect_ok(&started);
    let secret = secret_of(&started.body);
    let first = enroll_complete(&base, &access, &code_after(&secret, None)).await;
    expect_ok(&first);
    let old_codes = backup_codes(&first.body);
    hashes_match(&hashes_of(pool, &user).await, &old_codes);

    let as_backup = post_json(
        &format!("{base}/auth/totp/backup/regenerate"),
        None,
        Some(&access),
        Some(json!({"backupCode": old_codes[0]})),
    )
    .await;
    assert_eq!(as_backup.status, 400);
    assert_eq!(error_text(&as_backup.body), "invalid json");
    assert!(hash_present(pool, &user, &old_codes[0]).await, "a bad body deleted the set");

    let regenerated = post_json(
        &format!("{base}/auth/totp/backup/regenerate"),
        None,
        Some(&access),
        Some(json!({"code": code_after(&secret, counter_of(pool, &user).await)})),
    )
    .await;
    expect_ok(&regenerated);
    let codes = backup_codes(&regenerated.body);
    hashes_match(&hashes_of(pool, &user).await, &codes);
    assert!(!hash_present(pool, &user, &old_codes[0]).await, "the old set is still there");
    assert_eq!(
        count(
            pool,
            "SELECT count(*)::bigint FROM auth_backup_codes WHERE user_id = $1 AND used_at IS NULL",
            &[&user],
        )
        .await,
        10
    );

    let challenged = sign_in(&base, "bia@x.test").await;
    expect_ok(&challenged);
    let (mfa_id, mfa_token) = mfa_of(&challenged.body);
    assert_eq!(open_sessions(pool, &user).await, 1);
    let stale = verify_login(&base, &mfa_id, &mfa_token, json!({"backupCode": old_codes[1]})).await;
    assert_eq!(stale.status, 400);
    assert_eq!(error_text(&stale.body), "invalid code");
    assert_eq!(open_sessions(pool, &user).await, 1);

    let opened = verify_login(&base, &mfa_id, &mfa_token, json!({"backupCode": codes[0]})).await;
    expect_ok(&opened);
    let (access_b, _) = tokens_of(&opened.body);
    assert_amr(&access_b, &["password", "totp"]);
    assert_eq!(open_sessions(pool, &user).await, 2);
    let used: bool = sqlx::query_scalar(
        "SELECT used_at IS NOT NULL FROM auth_backup_codes WHERE user_id = $1 AND code_hash = $2",
    )
    .bind(&user)
    .bind(auth_session::token_hash(&codes[0]))
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(used, "the backup code was not marked used");

    let second = sign_in(&base, "bia@x.test").await;
    expect_ok(&second);
    let (id2, token2) = mfa_of(&second.body);
    let reused = verify_login(&base, &id2, &token2, json!({"backupCode": codes[0]})).await;
    assert_eq!(reused.status, 400);
    assert_eq!(error_text(&reused.body), "invalid code");
    assert_eq!(open_sessions(pool, &user).await, 2);

    let removed = post_json(
        &format!("{base}/auth/totp/remove"),
        None,
        Some(&access),
        Some(json!({"backupCode": codes[1]})),
    )
    .await;
    expect_ok(&removed);
    assert_eq!(removed.body["ok"], true);
    assert!(totp_status(pool, &user).await.is_none());
    assert_eq!(
        count(pool, "SELECT count(*)::bigint FROM auth_backup_codes WHERE user_id = $1", &[&user]).await,
        0
    );
    assert_eq!(audit_count(pool, &user, "factor_remove").await, 1);

    let direct = sign_in(&base, "bia@x.test").await;
    expect_ok(&direct);
    let (plain, _) = tokens_of(&direct.body);
    assert_no_amr(&plain);
    assert_eq!(open_sessions(pool, &user).await, 3);
    let me = whoami(&base, &plain).await;
    expect_ok(&me);
    assert!(me.body["value"].get("amr").is_none());
    assert!(me.body["value"].get("auth_time").is_none());
}

async fn hash_present(pool: &sqlx::PgPool, user: &str, code: &str) -> bool {
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM auth_backup_codes WHERE user_id = $1 AND code_hash = $2",
    )
    .bind(user)
    .bind(auth_session::token_hash(code))
    .fetch_one(pool)
    .await
    .unwrap();
    n == 1
}

#[tokio::test]
async fn sign_up_verify_with_active_totp_requires_challenge() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start_with(&["password", "totp"]).await;
    let base = http_base(&server.url);
    let pool = server.pool();
    let created = sign_up(&base, "write@x.test").await;
    expect_ok(&created);
    let id = take_str(&created.body, "id");
    let browser = take_str(&created.body, "browserSecret");
    let code = job_code(pool, "write@x.test", "verify_email").await;
    let secret = auth_totp::generate_secret();
    insert_active(pool, "user-fixed", &secret).await;
    let verified = verify_email(&base, &id, &browser, &code).await;
    expect_ok(&verified);
    let (mfa_id, mfa_token) = mfa_of(&verified.body);
    assert_eq!(open_sessions(pool, "user-fixed").await, 0);
    assert_eq!(
        count(
            pool,
            "SELECT count(*)::bigint FROM documents WHERE table_name = 'people' AND data->>'email' = $1",
            &["write@x.test"],
        )
        .await,
        1
    );
    let session = verify_login(&base, &mfa_id, &mfa_token, json!({"code": code_after(&secret, None)})).await;
    expect_ok(&session);
    let (access, _) = tokens_of(&session.body);
    assert_amr(&access, &["password", "totp"]);
    assert_eq!(open_sessions(pool, "user-fixed").await, 1);
    let me = whoami(&base, &access).await;
    expect_ok(&me);
    assert_eq!(me.body["value"]["email"], "write@x.test");
    assert_eq!(me.body["value"]["subject"], "user-fixed");
    assert!(me.body["value"].get("sid").is_none());
}

#[tokio::test]
async fn without_method_enrollment_fails_and_active_factor_is_still_required() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start_with(&["password"]).await;
    let base = http_base(&server.url);
    let pool = server.pool();
    let (user, access) = open_account(&base, pool, "cira@x.test").await;
    let refused = enroll(&base, &access, None).await;
    assert_eq!(refused.status, 400);
    assert_eq!(error_text(&refused.body), "method unavailable");
    assert!(totp_status(pool, &user).await.is_none());
    let secret = auth_totp::generate_secret();
    insert_active(pool, &user, &secret).await;
    let challenged = sign_in(&base, "cira@x.test").await;
    expect_ok(&challenged);
    let (mfa_id, mfa_token) = mfa_of(&challenged.body);
    let session = verify_login(
        &base,
        &mfa_id,
        &mfa_token,
        json!({"code": code_after(&secret, None)}),
    )
    .await;
    expect_ok(&session);
    let (step, _) = tokens_of(&session.body);
    assert_amr(&step, &["password", "totp"]);
}

#[tokio::test]
async fn disabled_user_cannot_sign_in_and_origin_is_enforced() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start_with(&["password", "totp"]).await;
    let base = http_base(&server.url);
    let pool = server.pool();
    let (user, access) = open_account(&base, pool, "dina@x.test").await;
    let evil = enroll(&base, &access, Some("https://evil.test")).await;
    assert_eq!(evil.status, 403);
    assert_eq!(error_text(&evil.body), "origin not allowed");
    assert!(evil.allow_origin.is_none());
    assert!(totp_status(pool, &user).await.is_none());

    let started = enroll(&base, &access, Some(ORIGIN)).await;
    expect_ok(&started);
    assert_eq!(started.allow_origin.as_deref(), Some(ORIGIN));
    let secret = secret_of(&started.body);
    let done = enroll_complete(&base, &access, &code_after(&secret, None)).await;
    expect_ok(&done);
    let _codes = backup_codes(&done.body);
    let stamped = counter_of(pool, &user).await;

    let challenged = sign_in(&base, "dina@x.test").await;
    expect_ok(&challenged);
    let (mfa_id, mfa_token) = mfa_of(&challenged.body);
    let blocked = post_json(
        &format!("{base}/auth/totp/verify"),
        Some("https://evil.test"),
        None,
        Some(json!({"id": mfa_id, "mfaToken": mfa_token, "code": "000000"})),
    )
    .await;
    assert_eq!(blocked.status, 403);
    assert_eq!(error_text(&blocked.body), "origin not allowed");
    let open: bool = sqlx::query_scalar("SELECT consumed_at IS NULL FROM auth_mfa_challenges WHERE id = $1")
        .bind(&mfa_id)
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(open, "a bad origin consumed the challenge");

    sqlx::query("INSERT INTO auth_users (user_id, disabled_at) VALUES ($1, now())")
        .bind(&user)
        .execute(pool)
        .await
        .unwrap();
    let sessions = open_sessions(pool, &user).await;
    let denied = verify_login(
        &base,
        &mfa_id,
        &mfa_token,
        json!({"code": code_after(&secret, stamped)}),
    )
    .await;
    assert_eq!(denied.status, 401);
    assert_eq!(error_text(&denied.body), "NOT_LOGGED_IN");
    assert_eq!(open_sessions(pool, &user).await, sessions);
    assert_eq!(counter_of(pool, &user).await, stamped);
    let consumed: bool = sqlx::query_scalar(
        "SELECT consumed_at IS NOT NULL FROM auth_mfa_challenges WHERE id = $1",
    )
    .bind(&mfa_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(consumed, "the disabled user's challenge is still open");
    assert!(audit_count(pool, &user, "sign_in_failure").await >= 1);

    let enroll_denied = enroll(&base, &access, None).await;
    assert_eq!(enroll_denied.status, 401);
    assert_eq!(error_text(&enroll_denied.body), "NOT_LOGGED_IN");
    let remove_denied = post_json(
        &format!("{base}/auth/totp/remove"),
        None,
        Some(&access),
        Some(json!({"code": "000000"})),
    )
    .await;
    assert_eq!(remove_denied.status, 401);
    assert_eq!(error_text(&remove_denied.body), "NOT_LOGGED_IN");
    assert_eq!(totp_status(pool, &user).await.as_deref(), Some("active"));
    let sign = sign_in(&base, "dina@x.test").await;
    assert_eq!(sign.status, 401);
    assert_eq!(error_text(&sign.body), "incorrect email or password");
    assert!(sign.body.get("accessToken").is_none());
    assert_eq!(open_sessions(pool, &user).await, sessions);
}

async fn age_sessions(pool: &sqlx::PgPool, user: &str) {
    sqlx::query("UPDATE auth_sessions SET created_at = now() - interval '15 minutes' WHERE user_id = $1")
        .bind(user)
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn enrolling_needs_a_recent_sign_in_and_removing_does_not() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start_with(&["password", "totp"]).await;
    let base = http_base(&server.url);
    let pool = server.pool();
    let (user, old) = open_account(&base, pool, "rita@x.test").await;

    age_sessions(pool, &user).await;
    let refused = enroll(&base, &old, None).await;
    assert_eq!(refused.status, 401);
    assert_eq!(error_text(&refused.body), "reauthentication required");
    assert!(totp_status(pool, &user).await.is_none(), "a refused enroll stored a factor");

    let (recent, _) = tokens_of(&sign_in(&base, "rita@x.test").await.body);
    let started = enroll(&base, &recent, None).await;
    expect_ok(&started);
    let secret = secret_of(&started.body);

    // A valid code from an old session does not activate the factor or spend an attempt.
    let refused = enroll_complete(&base, &old, &code_after(&secret, None)).await;
    assert_eq!(refused.status, 401);
    assert_eq!(error_text(&refused.body), "reauthentication required");
    assert_eq!(totp_status(pool, &user).await.as_deref(), Some("pending"));
    assert_eq!(totp_bucket(pool, "account", &user).await, 0);
    assert_eq!(audit_count(pool, &user, "factor_add").await, 0);

    let done = enroll_complete(&base, &recent, &code_after(&secret, None)).await;
    expect_ok(&done);
    assert_eq!(totp_status(pool, &user).await.as_deref(), Some("active"));
    let codes = backup_codes(&done.body);

    // Removing asks for a code of the factor instead.
    age_sessions(pool, &user).await;
    let removed = post_json(
        &format!("{base}/auth/totp/remove"),
        None,
        Some(&old),
        Some(json!({"backupCode": codes[0]})),
    )
    .await;
    expect_ok(&removed);
    assert!(totp_status(pool, &user).await.is_none());
    server.shutdown().await;
}

#[tokio::test]
async fn sixth_failure_is_429_and_success_refunds_attempt() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start_with(&["password", "totp"]).await;
    let base = http_base(&server.url);
    let pool = server.pool();
    let (user_a, access_a) = open_account(&base, pool, "eva@x.test").await;
    let started = enroll(&base, &access_a, None).await;
    expect_ok(&started);
    let secret_a = secret_of(&started.body);
    let done = enroll_complete(&base, &access_a, &code_after(&secret_a, None)).await;
    expect_ok(&done);
    assert_eq!(totp_bucket(pool, "ip", "127.0.0.1").await, 0);
    assert_eq!(totp_bucket(pool, "account", &user_a).await, 0);
    assert_eq!(
        count(
            pool,
            "SELECT count(*)::bigint FROM auth_rate_limits WHERE scope = 'totp' AND subject_kind = 'ip'",
            &[],
        )
        .await,
        1
    );

    let shape = verify_step(&base, &access_a, json!({"code": "12"})).await;
    assert_eq!(shape.status, 400);
    assert_eq!(error_text(&shape.body), "invalid code");
    assert_eq!(totp_bucket(pool, "ip", "127.0.0.1").await, 0);
    assert_eq!(totp_bucket(pool, "account", &user_a).await, 0);

    for n in 1..=5 {
        let failed = verify_step(&base, &access_a, json!({"code": not_this(&secret_a)})).await;
        assert_eq!(failed.status, 400, "attempt {n}");
        assert_eq!(error_text(&failed.body), "invalid code");
    }
    assert_eq!(totp_bucket(pool, "ip", "127.0.0.1").await, 5);
    assert_eq!(totp_bucket(pool, "account", &user_a).await, 5);
    let limited = verify_step(&base, &access_a, json!({"code": not_this(&secret_a)})).await;
    assert_eq!(limited.status, 429);
    assert_eq!(error_text(&limited.body), "too many attempts");
    assert!(limited.retry_after.is_some(), "missing Retry-After");
    assert_eq!(totp_bucket(pool, "ip", "127.0.0.1").await, 6);
    assert_eq!(totp_bucket(pool, "account", &user_a).await, 5);

    let (user_b, access_b) = open_account(&base, pool, "fay@x.test").await;
    let started_b = enroll(&base, &access_b, None).await;
    expect_ok(&started_b);
    let secret_b = secret_of(&started_b.body);
    let done_b = enroll_complete(&base, &access_b, &code_after(&secret_b, None)).await;
    expect_ok(&done_b);
    assert_eq!(totp_bucket(pool, "ip", "127.0.0.1").await, 6);
    assert_eq!(totp_bucket(pool, "account", &user_b).await, 0);

    let miss = verify_step(&base, &access_b, json!({"code": not_this(&secret_b)})).await;
    assert_eq!(miss.status, 400);
    assert_eq!(totp_bucket(pool, "ip", "127.0.0.1").await, 7);
    assert_eq!(totp_bucket(pool, "account", &user_b).await, 1);
    let hit = verify_step(
        &base,
        &access_b,
        json!({"code": code_after(&secret_b, counter_of(pool, &user_b).await)}),
    )
    .await;
    expect_ok(&hit);
    assert!(hit.body.get("refreshToken").is_none());
    assert_amr(&take_str(&hit.body, "accessToken"), &["totp"]);
    // The earlier failure stays. The success refunds only this request's attempt.
    assert_eq!(totp_bucket(pool, "ip", "127.0.0.1").await, 7);
    assert_eq!(totp_bucket(pool, "account", &user_b).await, 1);
    assert_eq!(open_sessions(pool, &user_b).await, 1);
}

#[tokio::test]
async fn sweep_deletes_expired_pending_and_unconsumed_challenges() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start_with(&["password"]).await;
    let pool = server.pool();
    let nonce = vec![1_u8; 12];
    let ct = vec![2_u8; 16];
    sqlx::query(
        "INSERT INTO auth_totp (user_id, status, secret_ciphertext, secret_nonce, expires_at) \
         VALUES ('sweep-pending', 'pending', $1, $2, now() - interval '1 minute')",
    )
    .bind(&ct)
    .bind(&nonce)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO auth_totp (user_id, status, secret_ciphertext, secret_nonce, expires_at) \
         VALUES ('sweep-fresh', 'pending', $1, $2, now() + interval '1 hour')",
    )
    .bind(&ct)
    .bind(&nonce)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO auth_totp (user_id, status, secret_ciphertext, secret_nonce, confirmed_at) \
         VALUES ('sweep-active', 'active', $1, $2, now())",
    )
    .bind(&ct)
    .bind(&nonce)
    .execute(pool)
    .await
    .unwrap();
    let hash = auth_session::token_hash("sweep");
    sqlx::query(
        "INSERT INTO auth_mfa_challenges (id, user_id, token_hash, factor, expires_at) VALUES \
         ('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 'sweep-pending', $1, 'password', now() - interval '1 minute'), \
         ('bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', 'sweep-active', $1, 'password', now() - interval '1 minute'), \
         ('cccccccccccccccccccccccccccccccc', 'sweep-fresh', $1, 'password', now() + interval '5 minutes')",
    )
    .bind(&hash)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE auth_mfa_challenges SET consumed_at = now() WHERE id = 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb'",
    )
    .execute(pool)
    .await
    .unwrap();

    auth_totp::sweep(pool).await.unwrap();
    assert!(totp_status(pool, "sweep-pending").await.is_none());
    assert_eq!(totp_status(pool, "sweep-fresh").await.as_deref(), Some("pending"));
    assert_eq!(totp_status(pool, "sweep-active").await.as_deref(), Some("active"));
    assert_eq!(
        count(
            pool,
            "SELECT count(*)::bigint FROM auth_mfa_challenges WHERE id = $1",
            &["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"],
        )
        .await,
        0
    );
    assert_eq!(
        count(
            pool,
            "SELECT count(*)::bigint FROM auth_mfa_challenges WHERE id = $1",
            &["bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"],
        )
        .await,
        1
    );
    assert_eq!(
        count(
            pool,
            "SELECT count(*)::bigint FROM auth_mfa_challenges WHERE id = $1",
            &["cccccccccccccccccccccccccccccccc"],
        )
        .await,
        1
    );
}
