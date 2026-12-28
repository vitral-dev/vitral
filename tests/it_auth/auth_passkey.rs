//! Passkeys. Each test opens its own schema and pool. The ceremony is real:
//! `webauthn-authenticator-rs` SoftPasskey signs and `webauthn-rs` verifies.
//! It never prints secrets, tokens or the credential id.
#![allow(clippy::await_holding_lock, clippy::too_many_lines, clippy::cognitive_complexity)]

use std::path::PathBuf;

use base64::Engine as _;
use serde_json::{Value, json};
use webauthn_rs::prelude::Url;
use vitral::auth_passkey;
use vitral::auth_totp;
use vitral::envvars;
use vitral::harness::TestServer;
use webauthn_authenticator_rs::prelude::WebauthnAuthenticator;
use webauthn_authenticator_rs::softpasskey::SoftPasskey;
use webauthn_rs::prelude::{CreationChallengeResponse, RequestChallengeResponse};
use crate::support::{env_lock, notices, set_master_key};

const PASSWORD: &str = "secure-password-1";
const SEND: &str = "email:sendAuthEmail";
const ORIGIN: &str = "https://app.test";
const RP_ID: &str = "app.test";

const SCENE: &str = r#"
internalMutation("users:createFromAuth", {
  args: { email: v.string() },
  returns: v.string(),
  handler: async (ctx, args) => {
    const id = args.email === "writer@x.test" ? "user-fixed" : ctx.newId();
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
    device: v.optional(v.string()),
  },
  handler: async () => null,
});

query("whoami", {
  access: { public: "passkey test identity" },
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
            "vitral-auth-m9-{}-{}",
            std::process::id(),
            ulid::Ulid::new()
        ));
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("auth.config.json"), config).unwrap();
        std::fs::write(path.join("passkey.ts"), SCENE).unwrap();
        Self { path }
    }
}

impl Drop for Scene {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn config_with(methods: &[&str], rp_id: Option<&str>, origins: &[&str]) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/auth/auth.config.json");
    let mut value: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let mut native = json!({
        "applicationID": "native-app",
        "methods": methods,
        "createUser": "users:createFromAuth",
        "sendEmail": SEND
    });
    if let Some(rp_id) = rp_id {
        native["rpID"] = json!(rp_id);
        native["rpName"] = json!("Portal");
    }
    value["native"] = native;
    value["allowedOrigins"] = json!(origins);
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
    let bytes = res.bytes().await.unwrap();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Reply { status, body, retry_after }
}

async fn start_with(methods: &[&str], rp_id: Option<&str>, origins: &[&str]) -> (Scene, TestServer) {
    set_master_key();
    let scene = Scene::write(&config_with(methods, rp_id, origins));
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

async fn passkey_bucket(pool: &sqlx::PgPool, kind: &str, subject: &str) -> i32 {
    let n: Option<i32> = sqlx::query_scalar(
        "SELECT count FROM auth_rate_limits WHERE scope = 'passkey' AND subject_kind = $1 AND subject = $2",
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

async fn people(pool: &sqlx::PgPool) -> i64 {
    count(pool, "SELECT count(*)::bigint FROM documents WHERE table_name = 'people'", &[]).await
}

async fn passkey_count(pool: &sqlx::PgPool, user: &str) -> i64 {
    count(pool, "SELECT count(*)::bigint FROM auth_passkeys WHERE user_id = $1", &[user]).await
}

async fn counter_of(pool: &sqlx::PgPool, user: &str) -> i64 {
    sqlx::query_scalar("SELECT counter FROM auth_passkeys WHERE user_id = $1")
        .bind(user)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn job_code(pool: &sqlx::PgPool, email: &str) -> String {
    let code: Option<String> = sqlx::query_scalar(
        "SELECT args->>'code' FROM jobs \
         WHERE name = $1 AND args->>'email' = $2 AND args->>'template' = 'verify_email' \
         ORDER BY run_at DESC LIMIT 1",
    )
    .bind(SEND)
    .bind(email)
    .fetch_optional(pool)
    .await
    .unwrap();
    match code {
        Some(code) if code.len() == 8 && code.bytes().all(|byte| byte.is_ascii_digit()) => code,
        _ => panic!("the email code does not have 8 digits"),
    }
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
}

fn assert_no_amr(token: &str) {
    let claims = payload(token);
    assert!(claims.get("amr").is_none(), "the access token carries amr");
    assert!(claims.get("auth_time").is_none(), "the access token carries auth_time");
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

async fn open_account(base: &str, pool: &sqlx::PgPool, email: &str) -> (String, String, String) {
    let created = sign_up(base, email).await;
    expect_ok(&created);
    let id = take_str(&created.body, "id");
    let secret = take_str(&created.body, "browserSecret");
    let code = job_code(pool, email).await;
    let verified = verify_email(base, &id, &secret, &code).await;
    expect_ok(&verified);
    let (access, refresh) = tokens_of(&verified.body);
    assert_no_amr(&access);
    let user = user_id_of(pool, email).await;
    (user, access, refresh)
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

struct Token {
    inner: WebauthnAuthenticator<SoftPasskey>,
}

impl Token {
    fn new() -> Self {
        Self { inner: WebauthnAuthenticator::new(SoftPasskey::new(true)) }
    }

    fn register(&mut self, options: &Value) -> Value {
        let creation: CreationChallengeResponse =
            serde_json::from_value(options.clone()).expect("registration options");
        let origin = Url::parse(ORIGIN).expect("origin");
        let cred = self.inner.do_registration(origin, creation).unwrap_or_else(|_| {
            panic!("the authenticator did not register");
        });
        serde_json::to_value(cred).expect("credential")
    }

    fn authenticate(&mut self, options: &Value, cred_id: &str) -> Value {
        let allow = options["publicKey"]["allowCredentials"].as_array().map(Vec::len).unwrap_or(1);
        assert_eq!(allow, 0, "the server did not leave allowCredentials empty");
        let mut options = options.clone();
        options["publicKey"]["allowCredentials"] = json!([{ "type": "public-key", "id": cred_id }]);
        let request: RequestChallengeResponse =
            serde_json::from_value(options).expect("authentication options");
        let origin = Url::parse(ORIGIN).expect("origin");
        let cred = self.inner.do_authentication(origin, request).unwrap_or_else(|_| {
            panic!("the authenticator did not sign");
        });
        serde_json::to_value(cred).expect("assertion")
    }
}

fn user_handle(options: &Value) -> Vec<u8> {
    let text = options["publicKey"]["user"]["id"].as_str().unwrap_or("");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(text).unwrap_or_default()
}

fn excluded_ids(options: &Value) -> Vec<String> {
    options["publicKey"]["excludeCredentials"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("id").and_then(Value::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn assert_creation(options: &Value, user: &str) {
    assert_eq!(user_handle(options), user.as_bytes());
    assert_eq!(options["publicKey"]["user"]["name"], json!(user));
    assert_eq!(options["publicKey"]["user"]["displayName"], json!(user));
    assert_eq!(options["publicKey"]["rp"]["id"], json!(RP_ID));
    assert_eq!(options["publicKey"]["rp"]["name"], json!("Portal"));
    assert_eq!(options["publicKey"]["attestation"], json!("none"));
    let selection = &options["publicKey"]["authenticatorSelection"];
    assert_eq!(selection["userVerification"], json!("required"));
    assert_eq!(selection["residentKey"], json!("preferred"));
    assert_eq!(selection["requireResidentKey"], json!(false));
    assert!(options["publicKey"]["excludeCredentials"].is_array());
}

fn assert_request(options: &Value) {
    assert_eq!(options["publicKey"]["rpId"], json!(RP_ID));
    assert_eq!(options["publicKey"]["userVerification"], json!("required"));
    assert_eq!(options["publicKey"]["allowCredentials"].as_array().map(Vec::len), Some(0));
    assert!(options.get("mediation").is_none());
}

fn cred_id(credential: &Value) -> String {
    take_str(credential, "id")
}

fn corrupt_signature(credential: &Value) -> Value {
    let mut credential = credential.clone();
    let sig = credential["response"]["signature"].as_str().unwrap_or("").to_string();
    assert!(!sig.is_empty(), "missing the signature");
    let mut bytes = sig.into_bytes();
    bytes[0] = if bytes[0] == b'A' { b'B' } else { b'A' };
    credential["response"]["signature"] = json!(String::from_utf8(bytes).unwrap());
    credential
}

fn unknown_credential(credential: &Value) -> Value {
    let mut credential = credential.clone();
    let fake = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([0xab_u8; 32]);
    credential["id"] = json!(fake);
    credential["rawId"] = json!(credential["id"].as_str().unwrap());
    credential
}

async fn register_start(base: &str, access: &str, origin: Option<&str>) -> Reply {
    post_json(
        &format!("{base}/auth/passkey/register/start"),
        origin,
        Some(access),
        Some(json!({})),
    )
    .await
}

async fn register_complete(base: &str, access: &str, id: &str, credential: &Value, name: Option<&str>) -> Reply {
    let mut body = json!({ "id": id, "credential": credential });
    if let Some(name) = name {
        body["name"] = json!(name);
    }
    post_json(
        &format!("{base}/auth/passkey/register/complete"),
        None,
        Some(access),
        Some(body),
    )
    .await
}

async fn auth_start(base: &str, origin: Option<&str>, body: Value) -> Reply {
    post_json(&format!("{base}/auth/passkey/authenticate/start"), origin, None, Some(body)).await
}

async fn auth_start_bearer(base: &str, access: &str, body: Value) -> Reply {
    post_json(
        &format!("{base}/auth/passkey/authenticate/start"),
        None,
        Some(access),
        Some(body),
    )
    .await
}

async fn auth_complete(base: &str, id: &str, credential: &Value) -> Reply {
    post_json(
        &format!("{base}/auth/passkey/authenticate/complete"),
        None,
        None,
        Some(json!({ "id": id, "credential": credential })),
    )
    .await
}

async fn list_passkeys(base: &str, access: &str) -> Reply {
    post_json(&format!("{base}/auth/passkey/list"), None, Some(access), Some(json!({}))).await
}

async fn rename_passkey(base: &str, access: &str, id: &str, name: &str) -> Reply {
    post_json(
        &format!("{base}/auth/passkey/rename"),
        None,
        Some(access),
        Some(json!({ "id": id, "name": name })),
    )
    .await
}

async fn remove_passkey(base: &str, access: &str, id: &str) -> Reply {
    post_json(
        &format!("{base}/auth/passkey/remove"),
        None,
        Some(access),
        Some(json!({ "id": id })),
    )
    .await
}

fn passkeys_of(body: &Value) -> &Vec<Value> {
    body.get("passkeys").and_then(Value::as_array).unwrap_or_else(|| panic!("missing passkeys"))
}

fn working_origins() -> &'static [&'static str] {
    &["https://app.test", "http://app.test", "https://other.test"]
}

async fn add_passkey(
    base: &str,
    access: &str,
    user: &str,
    token: &mut Token,
    name: Option<&str>,
    excluded: &str,
) -> (String, String) {
    let started = register_start(base, access, Some(ORIGIN)).await;
    expect_ok(&started);
    assert_creation(&started.body, user);
    if excluded.is_empty() {
        assert!(excluded_ids(&started.body).is_empty());
    } else {
        assert!(excluded_ids(&started.body).iter().any(|id| id == excluded));
    }
    let id = take_str(&started.body, "id");
    let credential = token.register(&started.body);
    let done = register_complete(base, access, &id, &credential, name).await;
    expect_ok(&done);
    let stored = take_str(&done.body, "id");
    let stored_name = take_str(&done.body, "name");
    assert_eq!(stored_name, name.unwrap_or("Passkey"));
    (stored, cred_id(&credential))
}

#[tokio::test]
async fn registers_lists_renames_and_signs_in_without_second_factor() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start_with(&["password", "passkey"], Some(RP_ID), working_origins()).await;
    let base = http_base(&server.url);
    let pool = server.pool();
    let (user, access, _refresh) = open_account(&base, pool, "ana@x.test").await;
    assert_eq!(people(pool).await, 1);
    let sessions = open_sessions(pool, &user).await;

    let evil = register_start(&base, &access, Some("https://evil.test")).await;
    assert_eq!(evil.status, 403);
    assert_eq!(error_text(&evil.body), "origin not allowed");
    let http_origin = register_start(&base, &access, Some("http://app.test")).await;
    assert_eq!(http_origin.status, 403);
    assert_eq!(error_text(&http_origin.body), "origin not allowed");
    let other = register_start(&base, &access, Some("https://other.test")).await;
    assert_eq!(other.status, 403);
    assert_eq!(error_text(&other.body), "origin not allowed");

    let enumerated = auth_start(&base, None, json!({"email": "ana@x.test"})).await;
    assert_eq!(enumerated.status, 400);
    assert_eq!(error_text(&enumerated.body), "invalid json");
    assert_eq!(passkey_bucket(pool, "ip", "127.0.0.1").await, 0);

    let first_start = register_start(&base, &access, Some(ORIGIN)).await;
    expect_ok(&first_start);
    let stale = take_str(&first_start.body, "id");
    let mut laptop = Token::new();
    let mut phone = Token::new();
    let (id_a, cred_a) = add_passkey(&base, &access, &user, &mut laptop, Some("office"), "").await;
    let stale_cred = laptop.register(&first_start.body);
    let stale_done = register_complete(&base, &access, &stale, &stale_cred, Some("stale")).await;
    assert_eq!(stale_done.status, 400);
    assert_eq!(error_text(&stale_done.body), "invalid code");
    assert_eq!(passkey_count(pool, &user).await, 1);
    assert_eq!(audit_count(pool, &user, "factor_add").await, 1);

    let listed = list_passkeys(&base, &access).await;
    expect_ok(&listed);
    let rows = passkeys_of(&listed.body);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], json!(id_a));
    assert_eq!(rows[0]["name"], json!("office"));
    assert_eq!(rows[0]["credentialId"], json!(cred_a));
    assert!(rows[0]["transports"].is_array());
    assert!(rows[0]["createdAt"].as_str().is_some_and(|text| text.contains('T')));
    assert!(rows[0].get("publicKey").is_none());
    assert!(rows[0].get("public_key").is_none());

    let (id_b, cred_b) = add_passkey(&base, &access, &user, &mut phone, None, &cred_a).await;
    assert_ne!(id_a, id_b);
    assert_ne!(cred_a, cred_b);
    assert_eq!(passkey_count(pool, &user).await, 2);
    let listed = list_passkeys(&base, &access).await;
    expect_ok(&listed);
    assert_eq!(passkeys_of(&listed.body).len(), 2);

    // This test chains more starts than the `passkey` cap allows (10 per IP).
    sqlx::query("DELETE FROM auth_rate_limits").execute(pool).await.unwrap();

    let started = auth_start(&base, Some(ORIGIN), json!({})).await;
    expect_ok(&started);
    assert_request(&started.body);
    let challenge = take_str(&started.body, "id");
    let assertion = laptop.authenticate(&started.body, &cred_a);
    let signed = auth_complete(&base, &challenge, &assertion).await;
    expect_ok(&signed);
    let (pass_access, pass_refresh) = tokens_of(&signed.body);
    assert_no_amr(&pass_access);
    assert!(!pass_refresh.is_empty());
    assert_eq!(open_sessions(pool, &user).await, sessions + 1);
    assert_eq!(audit_count(pool, &user, "sign_in_success").await, 2);
    let me = whoami(&base, &pass_access).await;
    expect_ok(&me);
    assert!(me.body["value"].get("amr").is_none());
    assert_eq!(me.body["value"]["subject"], json!(user));

    let started = auth_start(&base, None, json!({})).await;
    expect_ok(&started);
    let challenge = take_str(&started.body, "id");
    let assertion = phone.authenticate(&started.body, &cred_b);
    let signed = auth_complete(&base, &challenge, &assertion).await;
    expect_ok(&signed);
    let (second_access, _) = tokens_of(&signed.body);
    assert_no_amr(&second_access);
    assert_eq!(open_sessions(pool, &user).await, sessions + 2);

    let password = sign_in(&base, "ana@x.test").await;
    expect_ok(&password);
    let (password_access, _) = tokens_of(&password.body);
    assert_no_amr(&password_access);
    assert!(password.body.get("mfaRequired").is_none());

    let renamed = rename_passkey(&base, &access, &id_a, "home").await;
    expect_ok(&renamed);
    assert_eq!(renamed.body["name"], json!("home"));
    let listed = list_passkeys(&base, &access).await;
    expect_ok(&listed);
    let home = passkeys_of(&listed.body).iter().find(|row| row["id"] == json!(id_a)).unwrap();
    assert_eq!(home["name"], json!("home"));

    let removed = remove_passkey(&base, &access, &id_a).await;
    expect_ok(&removed);
    assert_eq!(removed.body["ok"], json!(true));
    let sent = notices(pool, "ana@x.test").await;
    assert_eq!(sent.iter().filter(|template| *template == "passkey_added").count(), 2);
    assert_eq!(sent.iter().filter(|template| *template == "passkey_removed").count(), 1);
    assert_eq!(sent.len(), 3);
    assert_eq!(passkey_count(pool, &user).await, 1);
    assert_eq!(audit_count(pool, &user, "factor_remove").await, 1);
    let listed = list_passkeys(&base, &access).await;
    expect_ok(&listed);
    assert_eq!(passkeys_of(&listed.body).len(), 1);
    assert_eq!(passkeys_of(&listed.body)[0]["id"], json!(id_b));

    let before = open_sessions(pool, &user).await;
    let started = auth_start(&base, None, json!({})).await;
    expect_ok(&started);
    let challenge = take_str(&started.body, "id");
    let assertion = laptop.authenticate(&started.body, &cred_a);
    let rejected = auth_complete(&base, &challenge, &assertion).await;
    assert_eq!(rejected.status, 400);
    assert_eq!(error_text(&rejected.body), "invalid code");
    assert_eq!(open_sessions(pool, &user).await, before);
    assert!(rejected.body.get("accessToken").is_none());

    let started = auth_start(&base, None, json!({})).await;
    expect_ok(&started);
    let challenge = take_str(&started.body, "id");
    let assertion = phone.authenticate(&started.body, &cred_b);
    let signed = auth_complete(&base, &challenge, &assertion).await;
    expect_ok(&signed);
    assert_no_amr(&take_str(&signed.body, "accessToken"));

    let emails_before = count(pool, "SELECT count(*)::bigint FROM auth_verified_emails", &[]).await;
    let started = auth_start(&base, None, json!({})).await;
    expect_ok(&started);
    let challenge = take_str(&started.body, "id");
    let assertion = phone.authenticate(&started.body, &cred_b);
    let unknown = auth_complete(&base, &challenge, &unknown_credential(&assertion)).await;
    assert_eq!(unknown.status, 400);
    assert_eq!(error_text(&unknown.body), "invalid code");
    assert_eq!(people(pool).await, 1);
    assert_eq!(count(pool, "SELECT count(*)::bigint FROM auth_verified_emails", &[]).await, emails_before);
    server.shutdown().await;
}

#[tokio::test]
async fn active_totp_still_asks_for_challenge() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start_with(&["password", "passkey", "totp"], Some(RP_ID), &[ORIGIN]).await;
    let base = http_base(&server.url);
    let pool = server.pool();
    let (user, access, _) = open_account(&base, pool, "ana@x.test").await;
    let mut token = Token::new();
    let (_id, cred) = add_passkey(&base, &access, &user, &mut token, Some("key"), "").await;
    let secret = "JBSWY3DPEHPK3PXP";
    let key = envvars::master_key().unwrap().unwrap();
    let (nonce, ct) = envvars::encrypt(&key, &format!("totp:{user}"), secret).unwrap();
    sqlx::query(
        "INSERT INTO auth_totp (user_id, status, secret_ciphertext, secret_nonce, confirmed_at) \
         VALUES ($1, 'active', $2, $3, now())",
    )
    .bind(&user)
    .bind(ct)
    .bind(nonce)
    .execute(pool)
    .await
    .unwrap();

    let sessions = open_sessions(pool, &user).await;
    let started = auth_start(&base, None, json!({})).await;
    expect_ok(&started);
    let challenge = take_str(&started.body, "id");
    let assertion = token.authenticate(&started.body, &cred);
    let signed = auth_complete(&base, &challenge, &assertion).await;
    expect_ok(&signed);
    let (mfa_id, mfa_token) = mfa_of(&signed.body);
    assert_eq!(open_sessions(pool, &user).await, sessions);
    assert_eq!(audit_count(pool, &user, "sign_in_success").await, 1);

    let proof = auth_totp::code_for_step_b32(secret, auth_totp::current_step()).expect("code");
    let mut body = json!({ "code": proof });
    body["id"] = json!(mfa_id);
    body["mfaToken"] = json!(mfa_token);
    let verified = post_json(&format!("{base}/auth/totp/verify"), None, None, Some(body)).await;
    expect_ok(&verified);
    let (step_access, _) = tokens_of(&verified.body);
    assert_amr(&step_access, &["passkey", "totp"]);
    assert_eq!(open_sessions(pool, &user).await, sessions + 1);
    server.shutdown().await;
}

/// The software authenticator sends no `User-Agent`, so its sessions are `Unknown`.
#[tokio::test]
async fn a_passkey_sign_in_reports_a_new_device_and_a_step_up_does_not() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start_with(&["password", "passkey"], Some(RP_ID), &[ORIGIN]).await;
    let base = http_base(&server.url);
    let pool = server.pool();
    let (user, access, _) = open_account(&base, pool, "ana@x.test").await;
    let mut token = Token::new();
    let (_id, cred) = add_passkey(&base, &access, &user, &mut token, Some("key"), "").await;
    let told = "SELECT count(*)::bigint FROM jobs WHERE args->>'template' = 'new_device' AND args->>'device' = $1";

    let started = auth_start(&base, None, json!({})).await;
    let assertion = token.authenticate(&started.body, &cred);
    expect_ok(&auth_complete(&base, &take_str(&started.body, "id"), &assertion).await);
    assert_eq!(count(pool, told, &["Unknown"]).await, 0, "same device");

    sqlx::query("UPDATE auth_sessions SET device = 'Chrome on macOS'").execute(pool).await.unwrap();
    let stepped = auth_start_bearer(&base, &access, json!({ "stepUp": true })).await;
    expect_ok(&stepped);
    let assertion = token.authenticate(&stepped.body, &cred);
    let done = post_json(
        &format!("{base}/auth/passkey/authenticate/complete"),
        None,
        Some(&access),
        Some(json!({ "id": take_str(&stepped.body, "id"), "credential": assertion })),
    )
    .await;
    expect_ok(&done);
    assert_eq!(count(pool, told, &["Unknown"]).await, 0, "a step-up opens no session");

    let started = auth_start(&base, None, json!({})).await;
    let assertion = token.authenticate(&started.body, &cred);
    expect_ok(&auth_complete(&base, &take_str(&started.body, "id"), &assertion).await);
    assert_eq!(count(pool, told, &["Unknown"]).await, 1);
    server.shutdown().await;
}

#[tokio::test]
async fn counter_rejects_clone_and_stores_higher_value() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start_with(&["password", "passkey"], Some(RP_ID), &[ORIGIN]).await;
    let base = http_base(&server.url);
    let pool = server.pool();
    let (user, access, _) = open_account(&base, pool, "ana@x.test").await;
    let mut token = Token::new();
    let (_id, cred) = add_passkey(&base, &access, &user, &mut token, None, "").await;
    assert_eq!(counter_of(pool, &user).await, 0);

    let started = auth_start(&base, None, json!({})).await;
    expect_ok(&started);
    let assertion = token.authenticate(&started.body, &cred);
    let signed = auth_complete(&base, &take_str(&started.body, "id"), &assertion).await;
    expect_ok(&signed);
    assert_eq!(counter_of(pool, &user).await, 1);
    let sessions = open_sessions(pool, &user).await;

    sqlx::query("UPDATE auth_passkeys SET counter = 5 WHERE user_id = $1")
        .bind(&user)
        .execute(pool)
        .await
        .unwrap();
    let started = auth_start(&base, None, json!({})).await;
    expect_ok(&started);
    let challenge = take_str(&started.body, "id");
    let assertion = token.authenticate(&started.body, &cred);
    let rejected = auth_complete(&base, &challenge, &assertion).await;
    assert_eq!(rejected.status, 400);
    assert_eq!(error_text(&rejected.body), "invalid code");
    assert!(rejected.body.get("accessToken").is_none());
    assert_eq!(counter_of(pool, &user).await, 5);
    assert_eq!(open_sessions(pool, &user).await, sessions);
    assert_eq!(audit_count(pool, &user, "sign_in_failure").await, 1);
    let replay = auth_complete(&base, &challenge, &assertion).await;
    assert_eq!(replay.status, 400);
    assert_eq!(error_text(&replay.body), "invalid code");
    assert_eq!(counter_of(pool, &user).await, 5);

    sqlx::query("UPDATE auth_passkeys SET counter = 2 WHERE user_id = $1")
        .bind(&user)
        .execute(pool)
        .await
        .unwrap();
    let started = auth_start(&base, None, json!({})).await;
    expect_ok(&started);
    let assertion = token.authenticate(&started.body, &cred);
    let signed = auth_complete(&base, &take_str(&started.body, "id"), &assertion).await;
    expect_ok(&signed);
    assert_no_amr(&take_str(&signed.body, "accessToken"));
    assert_eq!(counter_of(pool, &user).await, 3);
    assert_eq!(open_sessions(pool, &user).await, sessions + 1);

    sqlx::query("UPDATE auth_passkeys SET rp_id = 'other.test' WHERE user_id = $1")
        .bind(&user)
        .execute(pool)
        .await
        .unwrap();
    let started = auth_start(&base, None, json!({})).await;
    expect_ok(&started);
    let assertion = token.authenticate(&started.body, &cred);
    let rejected = auth_complete(&base, &take_str(&started.body, "id"), &assertion).await;
    assert_eq!(rejected.status, 400);
    assert_eq!(error_text(&rejected.body), "invalid code");
    assert!(rejected.body.get("accessToken").is_none());
    assert_eq!(counter_of(pool, &user).await, 3);
    assert_eq!(open_sessions(pool, &user).await, sessions + 1);
    server.shutdown().await;
}

#[tokio::test]
async fn rp_id_required_and_foreign_origin_fails() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start_with(&["passkey"], None, &[ORIGIN]).await;
    let base = http_base(&server.url);
    let missing = auth_start(&base, None, json!({})).await;
    assert_eq!(missing.status, 400);
    assert_eq!(error_text(&missing.body), "passkey is not configured");
    let register = post_json(
        &format!("{base}/auth/passkey/register/start"),
        None,
        None,
        Some(json!({})),
    )
    .await;
    assert_eq!(register.status, 400);
    assert_eq!(error_text(&register.body), "passkey is not configured");
    server.shutdown().await;

    let (_scene, server) = start_with(&["passkey"], Some("https://app.test"), &[ORIGIN]).await;
    let base = http_base(&server.url);
    let invalid = auth_start(&base, None, json!({})).await;
    assert_eq!(invalid.status, 400);
    assert_eq!(error_text(&invalid.body), "passkey is not configured");
    server.shutdown().await;

    let (_scene, server) = start_with(&["password"], Some(RP_ID), &[ORIGIN]).await;
    let base = http_base(&server.url);
    let closed = auth_start(&base, None, json!({})).await;
    assert_eq!(closed.status, 400);
    assert_eq!(error_text(&closed.body), "method unavailable");
    server.shutdown().await;
}

#[tokio::test]
async fn step_up_renews_access_for_same_session() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start_with(&["password", "passkey"], Some(RP_ID), &[ORIGIN]).await;
    let base = http_base(&server.url);
    let pool = server.pool();
    let (user, access, refresh) = open_account(&base, pool, "ana@x.test").await;
    let sid = take_str(&payload(&access), "sid");
    let sessions = open_sessions(pool, &user).await;
    let mut token = Token::new();
    let (_id, cred) = add_passkey(&base, &access, &user, &mut token, Some("key"), "").await;

    let started = auth_start_bearer(&base, &access, json!({"stepUp": true})).await;
    expect_ok(&started);
    assert_request(&started.body);
    let challenge = take_str(&started.body, "id");
    let assertion = token.authenticate(&started.body, &cred);
    let stepped = post_json(
        &format!("{base}/auth/passkey/authenticate/complete"),
        None,
        Some(&access),
        Some(json!({ "id": challenge, "credential": assertion })),
    )
    .await;
    expect_ok(&stepped);
    assert!(stepped.body.get("refreshToken").is_none(), "the step-up rotated the refresh token");
    let stepped_access = take_str(&stepped.body, "accessToken");
    assert_amr(&stepped_access, &["passkey"]);
    assert_eq!(take_str(&payload(&stepped_access), "sid"), sid);
    assert_eq!(open_sessions(pool, &user).await, sessions);
    assert_eq!(audit_count(pool, &user, "sign_in_success").await, 1);
    let me = whoami(&base, &stepped_access).await;
    expect_ok(&me);
    assert_eq!(me.body["value"]["amr"], json!(["passkey"]));
    assert!(me.body["value"]["auth_time"].as_u64().is_some());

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
    server.shutdown().await;
}

#[tokio::test]
async fn old_session_cannot_add_or_remove_passkey() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start_with(&["password", "passkey"], Some(RP_ID), &[ORIGIN]).await;
    let base = http_base(&server.url);
    let pool = server.pool();
    let (user, access, _) = open_account(&base, pool, "ana@x.test").await;
    assert_no_amr(&access);
    let sid = take_str(&payload(&access), "sid");
    let mut token = Token::new();
    let (id, _cred) = add_passkey(&base, &access, &user, &mut token, Some("key"), "").await;
    let started = register_start(&base, &access, Some(ORIGIN)).await;
    expect_ok(&started);
    let challenge = take_str(&started.body, "id");
    let credential = token.register(&started.body);
    let aged = sqlx::query(
        "UPDATE auth_sessions SET created_at = now() - interval '15 minutes' WHERE id = $1",
    )
    .bind(&sid)
    .execute(pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(aged, 1);

    let open_before = count(
        pool,
        "SELECT count(*)::bigint FROM auth_passkey_challenges WHERE user_id = $1 AND consumed_at IS NULL",
        &[&user],
    )
    .await;
    let again = register_start(&base, &access, Some(ORIGIN)).await;
    assert_eq!(again.status, 401);
    assert_eq!(error_text(&again.body), "reauthentication required");
    let done = register_complete(&base, &access, &challenge, &credential, Some("other")).await;
    assert_eq!(done.status, 401);
    assert_eq!(error_text(&done.body), "reauthentication required");
    let removed = remove_passkey(&base, &access, &id).await;
    assert_eq!(removed.status, 401);
    assert_eq!(error_text(&removed.body), "reauthentication required");
    assert_eq!(passkey_count(pool, &user).await, 1);
    assert_eq!(
        count(
            pool,
            "SELECT count(*)::bigint FROM auth_passkey_challenges WHERE user_id = $1 AND consumed_at IS NULL",
            &[&user],
        )
        .await,
        open_before
    );
    let listed = list_passkeys(&base, &access).await;
    expect_ok(&listed);
    let renamed = rename_passkey(&base, &access, &id, "kept").await;
    expect_ok(&renamed);
    assert_eq!(renamed.body["name"], json!("kept"));
    server.shutdown().await;
}

#[tokio::test]
async fn recent_step_up_allows_registering_another_key() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start_with(&["password", "passkey", "totp"], Some(RP_ID), &[ORIGIN]).await;
    let base = http_base(&server.url);
    let pool = server.pool();
    let (user, access, _) = open_account(&base, pool, "ana@x.test").await;
    let sid = take_str(&payload(&access), "sid");
    let mut laptop = Token::new();
    let (_id, cred) = add_passkey(&base, &access, &user, &mut laptop, Some("key"), "").await;
    let aged = sqlx::query(
        "UPDATE auth_sessions SET created_at = now() - interval '15 minutes' WHERE id = $1",
    )
    .bind(&sid)
    .execute(pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(aged, 1);
    let denied = register_start(&base, &access, None).await;
    assert_eq!(denied.status, 401);
    assert_eq!(error_text(&denied.body), "reauthentication required");

    let started = auth_start_bearer(&base, &access, json!({"stepUp": true})).await;
    expect_ok(&started);
    let challenge = take_str(&started.body, "id");
    let assertion = laptop.authenticate(&started.body, &cred);
    let stepped = post_json(
        &format!("{base}/auth/passkey/authenticate/complete"),
        None,
        Some(&access),
        Some(json!({ "id": challenge, "credential": assertion })),
    )
    .await;
    expect_ok(&stepped);
    let stepped_access = take_str(&stepped.body, "accessToken");
    assert_amr(&stepped_access, &["passkey"]);
    let still_old: bool = sqlx::query_scalar(
        "SELECT created_at <= now() - interval '10 minutes' FROM auth_sessions WHERE id = $1",
    )
    .bind(&sid)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(still_old, "the session was rewritten");

    let mut phone = Token::new();
    let (_second, _) = add_passkey(&base, &stepped_access, &user, &mut phone, Some("another"), &cred).await;
    assert_eq!(passkey_count(pool, &user).await, 2);

    // TOTP enroll makes the same check: the old token is refused and the stepped-up one is not.
    let enroll = format!("{base}/auth/totp/enroll");
    let denied = post_json(&enroll, None, Some(&access), Some(json!({}))).await;
    assert_eq!(denied.status, 401);
    assert_eq!(error_text(&denied.body), "reauthentication required");
    expect_ok(&post_json(&enroll, None, Some(&stepped_access), Some(json!({}))).await);
    server.shutdown().await;
}

#[tokio::test]
async fn sixth_bad_complete_is_429_and_success_resets_buckets() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start_with(&["password", "passkey"], Some(RP_ID), &[ORIGIN]).await;
    let base = http_base(&server.url);
    let pool = server.pool();
    let (user, access, _) = open_account(&base, pool, "ana@x.test").await;
    let mut token = Token::new();
    let (_id, cred) = add_passkey(&base, &access, &user, &mut token, None, "").await;
    sqlx::query("DELETE FROM auth_rate_limits").execute(pool).await.unwrap();

    let started = auth_start(&base, None, json!({})).await;
    expect_ok(&started);
    assert_eq!(passkey_bucket(pool, "ip", "127.0.0.1").await, 1);
    assert_eq!(passkey_bucket(pool, "account", &user).await, 0);
    let challenge = take_str(&started.body, "id");
    let assertion = token.authenticate(&started.body, &cred);
    let bad = corrupt_signature(&assertion);
    let mut tries = Vec::new();
    for _ in 0..6 {
        tries.push(auth_complete(&base, &challenge, &bad).await);
    }
    for (index, reply) in tries.iter().enumerate().take(5) {
        assert_eq!(reply.status, 400, "attempt {}", index + 1);
        assert_eq!(error_text(&reply.body), "invalid code");
        assert!(reply.body.get("accessToken").is_none());
    }
    let sixth = &tries[5];
    assert_eq!(sixth.status, 429);
    assert_eq!(error_text(&sixth.body), "too many attempts");
    assert!(sixth.retry_after.is_some());
    assert_eq!(passkey_bucket(pool, "ip", "127.0.0.1").await, 7);
    assert_eq!(passkey_bucket(pool, "account", &user).await, 5);
    assert_eq!(open_sessions(pool, &user).await, 1);
    let open: i64 = count(
        pool,
        "SELECT count(*)::bigint FROM auth_passkey_challenges WHERE id = $1 AND consumed_at IS NULL",
        &[&challenge],
    )
    .await;
    assert_eq!(open, 1);

    sqlx::query("DELETE FROM auth_rate_limits").execute(pool).await.unwrap();
    let signed = auth_complete(&base, &challenge, &assertion).await;
    expect_ok(&signed);
    assert_no_amr(&take_str(&signed.body, "accessToken"));
    assert_eq!(passkey_bucket(pool, "ip", "127.0.0.1").await, 0);
    assert_eq!(passkey_bucket(pool, "account", &user).await, 0);
    assert_eq!(open_sessions(pool, &user).await, 2);

    sqlx::query("DELETE FROM auth_rate_limits").execute(pool).await.unwrap();
    for index in 0..5 {
        let started = register_start(&base, &access, None).await;
        assert_eq!(started.status, 200, "start {}", index + 1);
    }
    let sixth_start = register_start(&base, &access, None).await;
    assert_eq!(sixth_start.status, 429);
    assert_eq!(error_text(&sixth_start.body), "too many attempts");
    assert!(sixth_start.retry_after.is_some());
    server.shutdown().await;
}

#[tokio::test]
async fn disabled_user_is_rejected_and_cap_is_ten() {
    let _env = env_lock().lock().await;
    let (_scene, server) = start_with(&["password", "passkey"], Some(RP_ID), &[ORIGIN]).await;
    let base = http_base(&server.url);
    let pool = server.pool();
    let (user, access, _) = open_account(&base, pool, "ana@x.test").await;
    let mut token = Token::new();
    let (_id, cred) = add_passkey(&base, &access, &user, &mut token, Some("key"), "").await;
    sqlx::query("INSERT INTO auth_users (user_id, disabled_at) VALUES ($1, now())")
        .bind(&user)
        .execute(pool)
        .await
        .unwrap();

    let listed = list_passkeys(&base, &access).await;
    assert_eq!(listed.status, 401);
    assert_eq!(error_text(&listed.body), "NOT_LOGGED_IN");
    let started = register_start(&base, &access, None).await;
    assert_eq!(started.status, 401);
    assert_eq!(error_text(&started.body), "NOT_LOGGED_IN");
    let renamed = rename_passkey(&base, &access, "0123456789abcdef0123456789abcdef", "other").await;
    assert_eq!(renamed.status, 401);
    assert_eq!(error_text(&renamed.body), "NOT_LOGGED_IN");
    assert_eq!(passkey_count(pool, &user).await, 1);

    let sessions = open_sessions(pool, &user).await;
    let started = auth_start(&base, None, json!({})).await;
    expect_ok(&started);
    let challenge = take_str(&started.body, "id");
    let assertion = token.authenticate(&started.body, &cred);
    let rejected = auth_complete(&base, &challenge, &assertion).await;
    assert_eq!(rejected.status, 401);
    assert_eq!(error_text(&rejected.body), "NOT_LOGGED_IN");
    assert!(rejected.body.get("accessToken").is_none());
    assert_eq!(counter_of(pool, &user).await, 0);
    assert_eq!(open_sessions(pool, &user).await, sessions);
    assert_eq!(audit_count(pool, &user, "sign_in_failure").await, 1);
    let replay = auth_complete(&base, &challenge, &assertion).await;
    assert_eq!(replay.status, 400);
    assert_eq!(error_text(&replay.body), "invalid code");

    let (other, other_access, _) = open_account(&base, pool, "other@x.test").await;
    for index in 0..10 {
        let id = format!("{index:032x}");
        let cred_bytes = vec![u8::try_from(index).unwrap_or(0); 16];
        sqlx::query(
            "INSERT INTO auth_passkeys \
                (id, user_id, credential_id, public_key, counter, transports, name, rp_id) \
             VALUES ($1, $2, $3, '{}'::jsonb, 0, '{}', 'Passkey', $4)",
        )
        .bind(&id)
        .bind(&other)
        .bind(cred_bytes)
        .bind(RP_ID)
        .execute(pool)
        .await
        .unwrap();
    }
    let capped = register_start(&base, &other_access, None).await;
    assert_eq!(capped.status, 409);
    assert_eq!(error_text(&capped.body), "too many passkeys");
    assert_eq!(
        count(
            pool,
            "SELECT count(*)::bigint FROM auth_passkey_challenges WHERE user_id = $1 AND kind = 'register' AND consumed_at IS NULL",
            &[&other],
        )
        .await,
        0
    );

    let expired = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let fresh = "cccccccccccccccccccccccccccccccc";
    let expired_done = "dddddddddddddddddddddddddddddddd";
    let fresh_done = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    sqlx::query(
        "INSERT INTO auth_passkey_challenges (id, user_id, kind, state, expires_at) \
         VALUES ($1, $2, 'authenticate', '{}'::jsonb, now() - interval '1 minute')",
    )
    .bind(expired)
    .bind(&user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO auth_passkey_challenges (id, user_id, kind, state, expires_at) \
         VALUES ($1, $2, 'authenticate', '{}'::jsonb, now() + interval '5 minutes')",
    )
    .bind(fresh)
    .bind(&user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO auth_passkey_challenges (id, user_id, kind, state, expires_at, consumed_at) \
         VALUES ($1, $2, 'register', '{}'::jsonb, now() - interval '1 minute', now())",
    )
    .bind(expired_done)
    .bind(&user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO auth_passkey_challenges (id, user_id, kind, state, expires_at, consumed_at) \
         VALUES ($1, $2, 'register', '{}'::jsonb, now() + interval '5 minutes', now())",
    )
    .bind(fresh_done)
    .bind(&user)
    .execute(pool)
    .await
    .unwrap();
    auth_passkey::sweep(pool).await.unwrap();
    assert_eq!(
        count(pool, "SELECT count(*)::bigint FROM auth_passkey_challenges WHERE id = $1", &[expired]).await,
        0
    );
    assert_eq!(
        count(pool, "SELECT count(*)::bigint FROM auth_passkey_challenges WHERE id = $1", &[fresh]).await,
        1
    );
    assert_eq!(
        count(
            pool,
            "SELECT count(*)::bigint FROM auth_passkey_challenges WHERE id = $1",
            &[expired_done],
        )
        .await,
        0
    );
    assert_eq!(
        count(
            pool,
            "SELECT count(*)::bigint FROM auth_passkey_challenges WHERE id = $1",
            &[fresh_done],
        )
        .await,
        1
    );
    server.shutdown().await;
}
