//! Google and GitHub OAuth. Each test opens its own schema and pool.
//! The provider is a local HTTP server. It never prints tokens, verifiers or secrets.
#![allow(clippy::await_holding_lock)]

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use vitral::auth_oauth::{self, TestSigner};
use vitral::auth_session;
use vitral::harness::TestServer;
use crate::support::{env_lock, TEST_MASTER_KEY};

const GOOGLE_ID: &str = "vitral-test-google";
const GITHUB_ID: &str = "vitral-test-github";
const GOOGLE_SECRET: &str = "vitral-test-secret-google";
const GITHUB_SECRET: &str = "vitral-test-secret-github";
const REDIRECT: &str = "http://127.0.0.1/cb";
const PASSWORD: &str = "secure-password-1";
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
      throw new Error("signup rejected");
    }
    if (args.email === "taken@x.test") throw new Error("should not have created");
    return id;
  },
});

internalAction("email:sendAuthEmail", {
  args: { email: v.string(), template: v.string(), code: v.optional(v.string()) },
  handler: async () => null,
});

query("whoami", {
  access: { public: "oauth test identity" },
  args: {},
  handler: async (ctx) => await ctx.auth.getUserIdentity(),
});
"#;

struct EnvGuard {
    saved: Vec<(&'static str, Option<String>)>,
}

impl EnvGuard {
    fn take() -> Self {
        let saved = ENV_KEYS.iter().map(|key| (*key, std::env::var(key).ok())).collect();
        Self { saved }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, value) in &self.saved {
            unsafe {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

const ENV_KEYS: &[&str] = &[
    "VITRAL_MASTER_KEY",
    "VITRAL_OAUTH_GOOGLE_CLIENT_ID",
    "VITRAL_OAUTH_GOOGLE_CLIENT_SECRET",
    "VITRAL_OAUTH_GOOGLE_REDIRECT_URI",
    "VITRAL_OAUTH_GOOGLE_AUTHORIZE_URL",
    "VITRAL_OAUTH_GOOGLE_TOKEN_URL",
    "VITRAL_OAUTH_GOOGLE_JWKS_URL",
    "VITRAL_OAUTH_GITHUB_CLIENT_ID",
    "VITRAL_OAUTH_GITHUB_CLIENT_SECRET",
    "VITRAL_OAUTH_GITHUB_REDIRECT_URI",
    "VITRAL_OAUTH_GITHUB_AUTHORIZE_URL",
    "VITRAL_OAUTH_GITHUB_TOKEN_URL",
    "VITRAL_OAUTH_GITHUB_USER_URL",
    "VITRAL_OAUTH_GITHUB_EMAILS_URL",
    "VITRAL_OAUTH_CLAUDE_CLIENT_ID",
    "VITRAL_OAUTH_CLAUDE_CLIENT_SECRET",
    "VITRAL_OAUTH_CLAUDE_REDIRECT_URI",
    "VITRAL_OAUTH_CLAUDE_AUTHORIZE_URL",
    "VITRAL_OAUTH_CLAUDE_TOKEN_URL",
    "VITRAL_OAUTH_CLAUDE_JWKS_URL",
    "VITRAL_TRUSTED_PROXIES",
    "VITRAL_TRUSTED_PROXY_HEADER",
];

fn set_var(key: &str, value: &str) {
    unsafe { std::env::set_var(key, value) };
}

fn unset(key: &str) {
    unsafe { std::env::remove_var(key) };
}

fn clear_oauth_env() {
    for key in ENV_KEYS.iter().skip(1) {
        unset(key);
    }
}

struct Scene {
    path: PathBuf,
}

impl Scene {
    fn write(config: &str, source: &str) -> Self {
        let path = std::env::temp_dir().join(format!("vitral-auth-m6-{}-{}", std::process::id(), ulid::Ulid::new()));
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("auth.config.json"), config).unwrap();
        std::fs::write(path.join("oauth.ts"), source).unwrap();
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
    value.to_string()
}

fn native_with(methods: &[&str]) -> Value {
    json!({
        "applicationID": "native-app",
        "methods": methods,
        "createUser": "users:createFromAuth",
        "sendEmail": "email:sendAuthEmail"
    })
}

fn http_base(ws: &str) -> String {
    ws.replacen("ws://", "http://", 1).trim_end_matches('/').to_string()
}

fn error_text(body: &Value) -> &str {
    body.get("error").or_else(|| body.get("errorMessage")).and_then(Value::as_str).unwrap_or("")
}

fn keys_of(body: &Value) -> BTreeSet<String> {
    body.as_object().map(|map| map.keys().cloned().collect()).unwrap_or_default()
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

async fn post_json(url: &str, origin: Option<&str>, body: Option<Value>) -> Reply {
    let client = reqwest::Client::new();
    let mut req = client.post(url);
    if let Some(origin) = origin {
        req = req.header("origin", origin);
    }
    if let Some(body) = body {
        req = req.header("content-type", "application/json").body(body.to_string());
    }
    let res = req.send().await.unwrap();
    let status = res.status().as_u16();
    let retry_after = res.headers().get(reqwest::header::RETRY_AFTER).and_then(|value| value.to_str().ok()).map(str::to_string);
    let allow_origin = res
        .headers()
        .get(reqwest::header::ACCESS_CONTROL_ALLOW_ORIGIN)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let bytes = res.bytes().await.unwrap();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Reply { status, body, retry_after, allow_origin }
}

async fn count(pool: &sqlx::PgPool, sql: &str, binds: &[&str]) -> i64 {
    let mut query = sqlx::query_scalar::<_, i64>(sql);
    for bind in binds {
        query = query.bind(*bind);
    }
    query.fetch_one(pool).await.unwrap()
}

async fn bucket(pool: &sqlx::PgPool, kind: &str, subject: &str) -> i32 {
    let n: Option<i32> = sqlx::query_scalar(
        "SELECT count FROM auth_rate_limits WHERE scope = 'oauth' AND subject_kind = $1 AND subject = $2",
    )
    .bind(kind)
    .bind(subject)
    .fetch_optional(pool)
    .await
    .unwrap();
    n.unwrap_or(0)
}

async fn start_bucket(pool: &sqlx::PgPool, subject: &str) -> i32 {
    let n: Option<i32> = sqlx::query_scalar(
        "SELECT count FROM auth_rate_limits WHERE scope = 'oauth_start' AND subject_kind = 'ip' AND subject = $1",
    )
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

async fn user_of(pool: &sqlx::PgPool, email: &str) -> Option<String> {
    sqlx::query_scalar("SELECT user_id FROM auth_verified_emails WHERE email = $1")
        .bind(email)
        .fetch_optional(pool)
        .await
        .unwrap()
}

async fn request_row(pool: &sqlx::PgPool, state: &str) -> Option<(String, String)> {
    sqlx::query_as("SELECT verifier_hash, nonce_hash FROM auth_oauth_requests WHERE state_hash = $1")
        .bind(auth_session::token_hash(state))
        .fetch_optional(pool)
        .await
        .unwrap()
}

async fn sessions_of(pool: &sqlx::PgPool, user_id: &str) -> i64 {
    count(
        pool,
        "SELECT count(*)::bigint FROM auth_sessions WHERE user_id = $1 AND revoked_at IS NULL",
        &[user_id],
    )
    .await
}

async fn factor_adds(pool: &sqlx::PgPool, user_id: &str) -> i64 {
    count(
        pool,
        "SELECT count(*)::bigint FROM auth_audit WHERE event = 'factor_add' AND user_id = $1",
        &[user_id],
    )
    .await
}

async fn failure_audits(pool: &sqlx::PgPool) -> i64 {
    count(
        pool,
        "SELECT count(*)::bigint FROM auth_audit WHERE event = 'sign_in_failure' AND user_id IS NULL",
        &[],
    )
    .await
}

struct Expect {
    provider: String,
    account_id: String,
    email: Option<String>,
    email_verified: bool,
    name: Option<String>,
    nonce: String,
    token_nonce: Option<String>,
    verifier: String,
    emails: Option<Vec<Value>>,
    verified_as_string: bool,
}

struct MockState {
    signer: TestSigner,
    expects: HashMap<String, Expect>,
    token_hits: u64,
    github_code: Option<String>,
    saw_ua: bool,
}

struct Mock {
    base: String,
    state: Arc<Mutex<MockState>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Mock {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(MockState {
            signer: TestSigner::generate(),
            expects: HashMap::new(),
            token_hits: 0,
            github_code: None,
            saw_ua: false,
        }));
        let shared = Arc::clone(&state);
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let shared = Arc::clone(&shared);
                let _ = handle_mock(&mut socket, &shared).await;
            }
        });
        Self { base: format!("http://127.0.0.1:{port}"), state, task }
    }

    fn hits(&self) -> u64 {
        self.state.lock().unwrap().token_hits
    }

    fn saw_ua(&self) -> bool {
        self.state.lock().unwrap().saw_ua
    }

    fn jwks_has_no_private(&self) -> bool {
        let jwks = self.state.lock().unwrap().signer.jwks_json().to_string();
        !jwks.contains("\"d\"")
    }

}

struct Profile {
    code: String,
    provider: &'static str,
    account_id: String,
    email: Option<String>,
    email_verified: bool,
    name: Option<String>,
    emails: Option<Vec<Value>>,
    token_nonce: Option<String>,
    verified_as_string: bool,
}

async fn install_oauth(mock: &Mock) {
    set_var("VITRAL_MASTER_KEY", TEST_MASTER_KEY);
    set_var("VITRAL_OAUTH_GOOGLE_CLIENT_ID", GOOGLE_ID);
    set_var("VITRAL_OAUTH_GOOGLE_CLIENT_SECRET", GOOGLE_SECRET);
    set_var("VITRAL_OAUTH_GOOGLE_REDIRECT_URI", REDIRECT);
    set_var("VITRAL_OAUTH_GOOGLE_AUTHORIZE_URL", &format!("{}/google/authorize", mock.base));
    set_var("VITRAL_OAUTH_GOOGLE_TOKEN_URL", &format!("{}/google/token", mock.base));
    set_var("VITRAL_OAUTH_GOOGLE_JWKS_URL", &format!("{}/google/certs", mock.base));
    set_var("VITRAL_OAUTH_GITHUB_CLIENT_ID", GITHUB_ID);
    set_var("VITRAL_OAUTH_GITHUB_CLIENT_SECRET", GITHUB_SECRET);
    set_var("VITRAL_OAUTH_GITHUB_REDIRECT_URI", REDIRECT);
    set_var("VITRAL_OAUTH_GITHUB_AUTHORIZE_URL", &format!("{}/github/authorize", mock.base));
    set_var("VITRAL_OAUTH_GITHUB_TOKEN_URL", &format!("{}/github/token", mock.base));
    set_var("VITRAL_OAUTH_GITHUB_USER_URL", &format!("{}/github/user", mock.base));
    set_var("VITRAL_OAUTH_GITHUB_EMAILS_URL", &format!("{}/github/emails", mock.base));
}

struct Ticket {
    state: String,
    nonce: String,
    verifier: String,
    url: String,
}

async fn start(base: &str, provider: &str, origin: Option<&str>) -> Reply {
    post_json(&format!("{base}/auth/oauth/{provider}/start"), origin, Some(json!({}))).await
}

fn ticket_from(body: &Value) -> Ticket {
    Ticket {
        state: take_str(body, "state"),
        nonce: take_str(body, "nonce"),
        verifier: take_str(body, "codeVerifier"),
        url: take_str(body, "authorizationUrl"),
    }
}

async fn register(mock: &Mock, profile: &Profile, ticket: &Ticket) {
    let reply = post_json(
        &format!("{}/expect", mock.base),
        None,
        Some(json!({
            "code": profile.code,
            "provider": profile.provider,
            "accountId": profile.account_id,
            "email": profile.email,
            "emailVerified": profile.email_verified,
            "name": profile.name,
            "nonce": ticket.nonce,
            "tokenNonce": profile.token_nonce,
            "verifier": ticket.verifier,
            "emails": profile.emails,
            "verifiedAsString": profile.verified_as_string,
        })),
    )
    .await;
    assert_eq!(reply.status, 204, "{}", error_text(&reply.body));
}

async fn callback_with(
    base: &str,
    provider: &str,
    code: &str,
    state: &str,
    verifier: &str,
    nonce: &str,
    origin: Option<&str>,
) -> Reply {
    post_json(
        &format!("{base}/auth/oauth/{provider}/callback"),
        origin,
        Some(json!({
            "code": code,
            "state": state,
            "codeVerifier": verifier,
            "nonce": nonce,
        })),
    )
    .await
}

async fn finish(base: &str, mock: &Mock, profile: Profile) -> Reply {
    let started = start(base, profile.provider, Some("https://app.test")).await;
    assert_eq!(started.status, 200, "{}", error_text(&started.body));
    assert_eq!(started.allow_origin.as_deref(), Some("https://app.test"));
    let ticket = ticket_from(&started.body);
    register(mock, &profile, &ticket).await;
    callback_with(
        base,
        profile.provider,
        &profile.code,
        &ticket.state,
        &ticket.verifier,
        &ticket.nonce,
        Some("https://app.test"),
    )
    .await
}

fn tokens(reply: &Reply) -> (String, String) {
    assert_eq!(reply.status, 200, "{}", error_text(&reply.body));
    assert_eq!(keys_of(&reply.body), BTreeSet::from(["accessToken".into(), "refreshToken".into()]));
    (take_str(&reply.body, "accessToken"), take_str(&reply.body, "refreshToken"))
}

async fn whoami(base: &str, access: &str) -> Reply {
    let client = reqwest::Client::new();
    let res = client
        .post(format!("{base}/api/query"))
        .header("authorization", format!("Bearer {access}"))
        .header("content-type", "application/json")
        .body(json!({"path": "whoami"}).to_string())
        .send()
        .await
        .unwrap();
    let status = res.status().as_u16();
    let bytes = res.bytes().await.unwrap();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Reply { status, body, retry_after: None, allow_origin: None }
}

fn challenge_of(verifier: &str) -> String {
    use sha2::{Digest, Sha256};
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn assert_authorize(url: &str, provider: &str, state: &str, nonce: &str, verifier: &str) {
    assert!(!url.contains(verifier), "the url carries the verifier");
    assert!(!url.contains("code_verifier"), "the url carries code_verifier");
    assert!(!url.contains(GOOGLE_SECRET), "the url carries the secret");
    assert!(!url.contains(GITHUB_SECRET), "the url carries the secret");
    let query = url.split_once('?').expect("the url has no query").1;
    let pairs: Vec<(String, String)> = form_urlencoded::parse(query.as_bytes()).map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
    let get = |key: &str| pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone());
    assert_eq!(get("response_type").as_deref(), Some("code"));
    assert_eq!(get("code_challenge_method").as_deref(), Some("S256"));
    assert_eq!(get("code_challenge").as_deref(), Some(challenge_of(verifier).as_str()));
    assert_eq!(get("state").as_deref(), Some(state));
    assert_eq!(get("nonce").as_deref(), Some(nonce));
    assert_eq!(get("redirect_uri").as_deref(), Some(REDIRECT));
    let scope = if provider == "google" { "openid email profile" } else { "read:user user:email" };
    assert_eq!(get("scope").as_deref(), Some(scope));
    let client = if provider == "google" { GOOGLE_ID } else { GITHUB_ID };
    assert_eq!(get("client_id").as_deref(), Some(client));
}

async fn raw_exchange(host: &str, head: &str, body: &str) -> (u16, Value) {
    let request = format!("{head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    let mut stream = tokio::net::TcpStream::connect(host).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8_lossy(&buf);
    let status: u16 = text.lines().next().and_then(|line| line.split_whitespace().nth(1)).and_then(|code| code.parse().ok()).expect("http response");
    let raw = text.split_once("\r\n\r\n").map(|(_, body)| body).unwrap_or("");
    let parsed = serde_json::from_str(raw).unwrap_or(Value::Null);
    (status, parsed)
}

async fn no_residue(pool: &sqlx::PgPool, email: &str, account_id: &str, sessions_before: i64) {
    assert_eq!(people(pool, email).await, 0);
    assert_eq!(count(pool, "SELECT count(*)::bigint FROM auth_accounts WHERE provider_account_id = $1", &[account_id]).await, 0);
    assert_eq!(count(pool, "SELECT count(*)::bigint FROM auth_verified_emails WHERE email = $1", &[email]).await, 0);
    assert_eq!(count(pool, "SELECT count(*)::bigint FROM auth_sessions", &[]).await, sessions_before);
    assert_eq!(
        count(pool, "SELECT count(*)::bigint FROM jobs WHERE args->>'email' = 'rollback@x.test'", &[]).await,
        0
    );
    assert_eq!(count(pool, "SELECT count(*)::bigint FROM auth_users", &[]).await, 0);
}

fn secret_eq(got: &str, expect: &str) -> bool {
    got.len() == expect.len() && bool::from(got.as_bytes().ct_eq(expect.as_bytes()))
}

async fn handle_mock(socket: &mut tokio::net::TcpStream, state: &Mutex<MockState>) -> Result<(), ()> {
    let (start_line, headers, body) = read_http(socket).await?;
    let mut parts = start_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("").split('?').next().unwrap_or("");
    let ua_ok = headers.lines().any(|line| line.eq_ignore_ascii_case("user-agent: vitral"));
    let response = dispatch(method, path, &headers, &body, state, ua_ok);
    socket.write_all(&response).await.map_err(|_| ())?;
    let _ = socket.shutdown().await;
    Ok(())
}

fn dispatch(method: &str, path: &str, headers: &str, body: &[u8], state: &Mutex<MockState>, ua_ok: bool) -> Vec<u8> {
    match (method, path) {
        ("POST", "/expect") => store_expect(body, state),
        ("POST", "/google/token") => token(body, headers, state, "google", ua_ok),
        ("POST", "/github/token") => token(body, headers, state, "github", ua_ok),
        ("GET", "/google/certs") => {
            let jwks = state.lock().unwrap().signer.jwks_json().to_string();
            http_bytes(200, "application/json", jwks.into_bytes())
        }
        ("GET", "/github/user") => github_user(headers, state),
        ("GET", "/github/emails") => github_emails(headers, state),
        _ => http_json(404, &json!({"error": "not_found"})),
    }
}

fn store_expect(body: &[u8], state: &Mutex<MockState>) -> Vec<u8> {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return http_json(400, &json!({"error": "json"}));
    };
    let Some(code) = value.get("code").and_then(Value::as_str) else {
        return http_json(400, &json!({"error": "code"}));
    };
    let expect = Expect {
        provider: value.get("provider").and_then(Value::as_str).unwrap_or("").to_string(),
        account_id: value.get("accountId").and_then(Value::as_str).unwrap_or("").to_string(),
        email: value.get("email").and_then(Value::as_str).map(str::to_string),
        email_verified: value.get("emailVerified") == Some(&Value::Bool(true)),
        name: value.get("name").and_then(Value::as_str).map(str::to_string),
        nonce: value.get("nonce").and_then(Value::as_str).unwrap_or("").to_string(),
        token_nonce: value.get("tokenNonce").and_then(Value::as_str).map(str::to_string),
        verifier: value.get("verifier").and_then(Value::as_str).unwrap_or("").to_string(),
        emails: value.get("emails").and_then(Value::as_array).cloned(),
        verified_as_string: value.get("verifiedAsString") == Some(&Value::Bool(true)),
    };
    state.lock().unwrap().expects.insert(code.to_string(), expect);
    http_bytes(204, "application/json", Vec::new())
}

fn token(body: &[u8], headers: &str, state: &Mutex<MockState>, provider: &str, ua_ok: bool) -> Vec<u8> {
    if !ua_ok || !headers.to_ascii_lowercase().contains("accept: application/json") {
        return http_json(400, &json!({"error": "headers"}));
    }
    let form = form_urlencoded::parse(body).collect::<Vec<_>>();
    let get = |key: &str| form.iter().find(|(k, _)| k == key).map(|(_, v)| v.to_string());
    let secret = get("client_secret").unwrap_or_default();
    let code = get("code").unwrap_or_default();
    let verifier = get("code_verifier").unwrap_or_default();
    let client_id = get("client_id").unwrap_or_default();
    let redirect = get("redirect_uri").unwrap_or_default();
    let grant = get("grant_type").unwrap_or_default();
    let mut guard = state.lock().unwrap();
    guard.token_hits += 1;
    guard.saw_ua = true;
    let expect_secret = if provider == "google" { GOOGLE_SECRET } else { GITHUB_SECRET };
    let expect_id = if provider == "google" { GOOGLE_ID } else { GITHUB_ID };
    if !secret_eq(&secret, expect_secret) || client_id != expect_id || redirect != REDIRECT || grant != "authorization_code" {
        drop(secret);
        return http_json(400, &json!({"error": "invalid_client"}));
    }
    drop(secret);
    let snapshot = {
        let Some(expect) = guard.expects.get(&code) else {
            return http_json(400, &json!({"error": "invalid_grant"}));
        };
        if expect.provider != provider || !secret_eq(&verifier, &expect.verifier) {
            return http_json(400, &json!({"error": "invalid_grant"}));
        };
        (
            expect.account_id.clone(),
            expect.email.clone(),
            expect.email_verified,
            expect.name.clone(),
            expect.token_nonce.clone().unwrap_or_else(|| expect.nonce.clone()),
            expect.verified_as_string,
        )
    };
    if provider == "github" {
        guard.github_code = Some(code);
        return http_json(200, &json!({"access_token": "mock-access", "token_type": "bearer"}));
    }
    let (account_id, email, email_verified, name, nonce, verified_as_string) = snapshot;
    let mut claims = json!({
        "iss": "https://accounts.google.com",
        "aud": GOOGLE_ID,
        "sub": account_id,
        "exp": now_secs() + 600,
        "iat": now_secs(),
        "nonce": nonce,
    });
    if let Some(email) = email {
        claims["email"] = json!(email);
    }
    claims["email_verified"] = if verified_as_string { json!("true") } else { json!(email_verified) };
    if let Some(name) = name {
        claims["name"] = json!(name);
    }
    let signed = guard.signer.sign(&claims).unwrap_or_default();
    http_json(200, &json!({"id_token": signed, "access_token": "mock-access", "token_type": "Bearer"}))
}

fn github_user(headers: &str, state: &Mutex<MockState>) -> Vec<u8> {
    let guard = state.lock().unwrap();
    let Some(expect) = bearer_expect(&guard, headers) else {
        return http_json(401, &json!({"error": "unauthorized"}));
    };
    let id: u64 = expect.account_id.parse().unwrap_or(0);
    http_json(200, &json!({"id": id, "login": "octocat", "name": expect.name, "email": "decoy@x.test"}))
}

fn github_emails(headers: &str, state: &Mutex<MockState>) -> Vec<u8> {
    let guard = state.lock().unwrap();
    let Some(expect) = bearer_expect(&guard, headers) else {
        return http_json(401, &json!({"error": "unauthorized"}));
    };
    if let Some(emails) = &expect.emails {
        return http_json(200, &Value::Array(emails.clone()));
    }
    let list = match &expect.email {
        Some(email) => json!([{ "email": email, "primary": true, "verified": expect.email_verified }]),
        None => json!([]),
    };
    http_json(200, &list)
}

fn bearer_expect<'a>(guard: &'a MockState, headers: &str) -> Option<&'a Expect> {
    let code = guard.github_code.clone()?;
    let line = headers.lines().find(|line| line.to_ascii_lowercase().starts_with("authorization:"))?;
    let token = line.split_once(':')?.1.trim();
    if token != "Bearer mock-access" {
        return None;
    }
    guard.expects.get(&code)
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

async fn read_http(socket: &mut tokio::net::TcpStream) -> Result<(String, String, Vec<u8>), ()> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        let n = socket.read(&mut tmp).await.map_err(|_| ())?;
        if n == 0 {
            return Err(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|mark| mark == b"\r\n\r\n") {
            let header = String::from_utf8_lossy(&buf[..pos]).to_string();
            let mut rest = buf[pos + 4..].to_vec();
            let len = content_length(&header);
            while rest.len() < len {
                let n = socket.read(&mut tmp).await.map_err(|_| ())?;
                if n == 0 {
                    break;
                }
                rest.extend_from_slice(&tmp[..n]);
            }
            rest.truncate(len);
            let start = header.lines().next().unwrap_or("").to_string();
            return Ok((start, header, rest));
        }
        if buf.len() > 1024 * 1024 {
            return Err(());
        }
    }
}

fn content_length(header: &str) -> usize {
    header
        .lines()
        .find(|line| line.to_ascii_lowercase().starts_with("content-length:"))
        .and_then(|line| line.split_once(':'))
        .and_then(|(_, value)| value.trim().parse().ok())
        .unwrap_or(0)
}

fn http_json(status: u16, body: &Value) -> Vec<u8> {
    http_bytes(status, "application/json", body.to_string().into_bytes())
}

fn http_bytes(status: u16, content_type: &str, body: Vec<u8>) -> Vec<u8> {
    let head = format!("HTTP/1.1 {status} X\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
    let mut out = head.into_bytes();
    out.extend(body);
    out
}

#[tokio::test]
async fn oauth_requires_pkce_and_links_only_verified_email() {
    let _env = env_lock().lock().await;
    let _restore = EnvGuard::take();
    let mock = Mock::start().await;
    install_oauth(&mock).await;
    let scene = Scene::write(&config_with(native_with(&["password", "google", "github"])), SCENE);
    let server = TestServer::start(&scene.path, false).await.unwrap();
    let base = http_base(&server.url);
    let pool = server.pool();
    assert!(mock.jwks_has_no_private());

    let bad_json = post_json(&format!("{base}/auth/oauth/google/start"), None, None).await;
    assert_eq!(bad_json.status, 400);
    assert_eq!(error_text(&bad_json.body), "invalid json");
    let not_object = post_json(&format!("{base}/auth/oauth/google/start"), None, Some(json!([]))).await;
    assert_eq!(error_text(&not_object.body), "invalid json");
    let evil = start(&base, "google", Some("https://evil.test")).await;
    assert_eq!(evil.status, 403);
    assert_eq!(error_text(&evil.body), "origin not allowed");
    let missing = post_json(
        &format!("{base}/auth/oauth/google/callback"),
        None,
        Some(json!({"code": "x"})),
    )
    .await;
    assert_eq!(missing.status, 400);
    assert_eq!(error_text(&missing.body), "invalid json");
    assert_eq!(bucket(pool, "ip", "127.0.0.1").await, 0);
    assert_eq!(mock.hits(), 0);

    let first = start(&base, "google", None).await;
    assert_eq!(first.status, 200, "{}", error_text(&first.body));
    assert_eq!(keys_of(&first.body), BTreeSet::from(["authorizationUrl".into(), "state".into(), "nonce".into(), "codeVerifier".into()]));
    let tab_a = ticket_from(&first.body);
    assert_authorize(&tab_a.url, "google", &tab_a.state, &tab_a.nonce, &tab_a.verifier);
    let second = start(&base, "google", None).await;
    let tab_b = ticket_from(&second.body);
    assert_ne!(tab_a.state, tab_b.state);
    assert_ne!(tab_a.nonce, tab_b.nonce);
    assert_ne!(tab_a.verifier, tab_b.verifier);
    let stored_a = request_row(pool, &tab_a.state).await.expect("request a is required");
    let stored_b = request_row(pool, &tab_b.state).await.expect("request b is required");
    assert_eq!(stored_a.0, auth_session::token_hash(&tab_a.verifier));
    assert_eq!(stored_a.1, auth_session::token_hash(&tab_a.nonce));
    assert_ne!(stored_a.0, tab_a.verifier);
    assert_eq!(stored_b.0, auth_session::token_hash(&tab_b.verifier));
    let ttl: i64 = sqlx::query_scalar(
        "SELECT EXTRACT(EPOCH FROM (expires_at - created_at))::bigint FROM auth_oauth_requests WHERE state_hash = $1",
    )
    .bind(auth_session::token_hash(&tab_a.state))
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(ttl, auth_oauth::REQUEST_TTL_MINUTES * 60);

    let cross_a = callback_with(&base, "google", "code-a", &tab_a.state, &tab_b.verifier, &tab_a.nonce, None).await;
    assert_eq!(cross_a.status, 400);
    assert_eq!(error_text(&cross_a.body), "invalid pkce");
    let cross_b = callback_with(&base, "google", "code-b", &tab_b.state, &tab_a.verifier, &tab_b.nonce, None).await;
    assert_eq!(error_text(&cross_b.body), "invalid pkce");
    assert!(request_row(pool, &tab_a.state).await.is_some());
    assert!(request_row(pool, &tab_b.state).await.is_some());
    assert_eq!(mock.hits(), 0);

    let bad_state = callback_with(&base, "google", "code-a", "state-that-does-not-exist", &tab_a.verifier, &tab_a.nonce, None).await;
    assert_eq!(error_text(&bad_state.body), "invalid state");
    assert!(request_row(pool, &tab_a.state).await.is_some());
    let bad_nonce = callback_with(&base, "google", "code-a", &tab_a.state, &tab_a.verifier, "nonce-that-does-not-match", None).await;
    assert_eq!(error_text(&bad_nonce.body), "invalid nonce");
    assert!(request_row(pool, &tab_a.state).await.is_some());
    assert_eq!(mock.hits(), 0);

    let github_state = callback_with(&base, "github", "code-a", &tab_a.state, &tab_a.verifier, &tab_a.nonce, None).await;
    assert_eq!(error_text(&github_state.body), "invalid state");
    assert!(request_row(pool, &tab_a.state).await.is_some());

    register(
        &mock,
        &Profile {
            code: "code-a".into(),
            provider: "google",
            account_id: "g-tab-a".into(),
            email: Some("tab-a@x.test".into()),
            email_verified: true,
            name: Some("Ada".into()),
            emails: None,
            token_nonce: None,
            verified_as_string: false,
        },
        &tab_a,
    )
    .await;
    register(
        &mock,
        &Profile {
            code: "code-b".into(),
            provider: "google",
            account_id: "g-tab-b".into(),
            email: Some("tab-b@x.test".into()),
            email_verified: true,
            name: Some("Bea".into()),
            emails: None,
            token_nonce: None,
            verified_as_string: false,
        },
        &tab_b,
    )
    .await;
    let done_a = callback_with(&base, "google", "code-a", &tab_a.state, &tab_a.verifier, &tab_a.nonce, None).await;
    let done_b = callback_with(&base, "google", "code-b", &tab_b.state, &tab_b.verifier, &tab_b.nonce, None).await;
    let (access_a, _) = tokens(&done_a);
    let (access_b, _) = tokens(&done_b);
    assert_ne!(access_a, access_b);
    let me_a = whoami(&base, &access_a).await;
    let me_b = whoami(&base, &access_b).await;
    assert_eq!(me_a.status, 200, "{}", error_text(&me_a.body));
    assert_eq!(me_a.body["value"]["email"], "tab-a@x.test");
    assert_eq!(me_a.body["value"]["name"], "Ada");
    assert!(me_a.body["value"].get("sid").is_none());
    assert_eq!(me_b.body["value"]["email"], "tab-b@x.test");
    assert_ne!(me_a.body["value"]["subject"], me_b.body["value"]["subject"]);
    assert!(request_row(pool, &tab_a.state).await.is_none());
    assert!(request_row(pool, &tab_b.state).await.is_none());
    assert_eq!(people(pool, "tab-a@x.test").await, 1);
    assert!(mock.saw_ua());
    let user_a = me_a.body["value"]["subject"].as_str().unwrap().to_string();
    assert_eq!(factor_adds(pool, &user_a).await, 1);
    let meta: Value = sqlx::query_scalar("SELECT meta FROM auth_audit WHERE event = 'factor_add' AND user_id = $1")
        .bind(&user_a)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(meta, json!({"provider": "google"}));

    let abandoned = start(&base, "google", None).await;
    let abandoned_ticket = ticket_from(&abandoned.body);
    let fresh = start(&base, "github", None).await;
    let fresh_ticket = ticket_from(&fresh.body);
    sqlx::query("UPDATE auth_oauth_requests SET expires_at = now() - interval '1 minute' WHERE state_hash = $1")
        .bind(auth_session::token_hash(&abandoned_ticket.state))
        .execute(pool)
        .await
        .unwrap();
    auth_oauth::sweep(pool).await.unwrap();
    assert!(request_row(pool, &abandoned_ticket.state).await.is_none());
    assert!(request_row(pool, &fresh_ticket.state).await.is_some());
    sqlx::query("UPDATE auth_oauth_requests SET expires_at = now() - interval '1 minute' WHERE state_hash = $1")
        .bind(auth_session::token_hash(&fresh_ticket.state))
        .execute(pool)
        .await
        .unwrap();
    let hits = mock.hits();
    let expired = callback_with(
        &base,
        "github",
        "code-expired",
        &fresh_ticket.state,
        "different-verifier",
        &fresh_ticket.nonce,
        None,
    )
    .await;
    assert_eq!(expired.status, 400);
    assert_eq!(error_text(&expired.body), "request expired");
    assert!(request_row(pool, &fresh_ticket.state).await.is_none());
    assert_eq!(mock.hits(), hits);

    let mismatched = finish(
        &base,
        &mock,
        Profile {
            code: "code-nonce".into(),
            provider: "google",
            account_id: "g-nonce".into(),
            email: Some("nonce@x.test".into()),
            email_verified: true,
            name: None,
            emails: None,
            token_nonce: Some("other-nonce".into()),
            verified_as_string: false,
        },
    )
    .await;
    assert_eq!(mismatched.status, 400);
    assert_eq!(error_text(&mismatched.body), "invalid nonce");
    assert_eq!(people(pool, "nonce@x.test").await, 0);

    let gh = finish(
        &base,
        &mock,
        Profile {
            code: "code-gh".into(),
            provider: "github",
            account_id: "2002".into(),
            email: Some("gh@x.test".into()),
            email_verified: true,
            name: Some("Octo".into()),
            emails: None,
            token_nonce: None,
            verified_as_string: false,
        },
    )
    .await;
    let (access_gh, refresh_gh) = tokens(&gh);
    let me_gh = whoami(&base, &access_gh).await;
    assert_eq!(me_gh.body["value"]["email"], "gh@x.test");
    assert_eq!(me_gh.body["value"]["name"], "Octo");
    let gh_user = me_gh.body["value"]["subject"].as_str().unwrap().to_string();
    let gh_meta: Value = sqlx::query_scalar("SELECT meta FROM auth_audit WHERE event = 'factor_add' AND user_id = $1")
        .bind(&gh_user)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(gh_meta, json!({"provider": "github"}));
    let refresh_hash = auth_session::token_hash(&refresh_gh);
    assert_eq!(
        count(pool, "SELECT count(*)::bigint FROM auth_refresh_tokens WHERE token_hash = $1", &[&refresh_hash]).await,
        1
    );
    assert_eq!(
        count(
            pool,
            "SELECT count(*)::bigint FROM information_schema.columns WHERE table_schema = current_schema() AND table_name = 'auth_accounts' AND column_name ILIKE '%token%'",
            &[],
        )
        .await,
        0
    );
    assert_eq!(
        count(pool, "SELECT count(*)::bigint FROM auth_audit WHERE meta::text LIKE '%mock-access%'", &[]).await,
        0
    );
    assert_eq!(
        count(pool, "SELECT count(*)::bigint FROM auth_accounts WHERE provider_account_id = 'mock-access'", &[]).await,
        0
    );

    let unverified = finish(
        &base,
        &mock,
        Profile {
            code: "code-no".into(),
            provider: "google",
            account_id: "g-no".into(),
            email: Some("no@x.test".into()),
            email_verified: false,
            name: None,
            emails: None,
            token_nonce: None,
            verified_as_string: false,
        },
    )
    .await;
    assert_eq!(unverified.status, 400);
    assert_eq!(error_text(&unverified.body), "email not verified");
    assert_eq!(people(pool, "no@x.test").await, 0);
    assert_eq!(count(pool, "SELECT count(*)::bigint FROM auth_accounts WHERE provider_account_id = 'g-no'", &[]).await, 0);
    let textual = finish(
        &base,
        &mock,
        Profile {
            code: "code-text".into(),
            provider: "google",
            account_id: "g-text".into(),
            email: Some("text@x.test".into()),
            email_verified: false,
            name: None,
            emails: None,
            token_nonce: None,
            verified_as_string: true,
        },
    )
    .await;
    assert_eq!(error_text(&textual.body), "email not verified");
    assert_eq!(people(pool, "text@x.test").await, 0);
    let primary = finish(
        &base,
        &mock,
        Profile {
            code: "code-primary".into(),
            provider: "github",
            account_id: "3003".into(),
            email: None,
            email_verified: false,
            name: None,
            emails: Some(vec![
                json!({"email": "primary@x.test", "primary": true, "verified": false}),
                json!({"email": "other-verified@x.test", "primary": false, "verified": true}),
            ]),
            token_nonce: None,
            verified_as_string: false,
        },
    )
    .await;
    assert_eq!(error_text(&primary.body), "email not verified");
    assert_eq!(people(pool, "primary@x.test").await, 0);
    assert_eq!(people(pool, "other-verified@x.test").await, 0);
    assert_eq!(count(pool, "SELECT count(*)::bigint FROM auth_accounts WHERE provider_account_id = '3003'", &[]).await, 0);
    let last_meta: Value = sqlx::query_scalar(
        "SELECT meta FROM auth_audit WHERE event = 'sign_in_failure' AND user_id IS NULL ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(last_meta, json!({}));

    let signed = post_json(
        &format!("{base}/auth/password/sign-up"),
        None,
        Some(json!({"email": "ana@x.test", "password": PASSWORD})),
    )
    .await;
    assert_eq!(signed.status, 200, "{}", error_text(&signed.body));
    let challenge_id = take_str(&signed.body, "id");
    let browser_secret = take_str(&signed.body, "browserSecret");
    let code: String = sqlx::query_scalar(
        "SELECT args->>'code' FROM jobs WHERE name = $1 AND args->>'email' = 'ana@x.test' AND args->>'template' = 'verify_email'",
    )
    .bind(SEND)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(code.len(), 8);
    let verified = post_json(
        &format!("{base}/auth/password/verify"),
        None,
        Some(json!({"id": challenge_id, "browserSecret": browser_secret, "code": code})),
    )
    .await;
    let (password_access, _) = tokens(&verified);
    let password_user = user_of(pool, "ana@x.test").await.unwrap();
    assert_eq!(whoami(&base, &password_access).await.body["value"]["subject"], password_user);
    let linked = finish(
        &base,
        &mock,
        Profile {
            code: "code-link".into(),
            provider: "google",
            account_id: "g-ana".into(),
            email: Some("ana@x.test".into()),
            email_verified: true,
            name: Some("Ana".into()),
            emails: None,
            token_nonce: None,
            verified_as_string: false,
        },
    )
    .await;
    let (linked_access, _) = tokens(&linked);
    assert_eq!(whoami(&base, &linked_access).await.body["value"]["subject"], password_user);
    assert_eq!(people(pool, "ana@x.test").await, 1);
    assert_eq!(crate::support::notices(pool, "ana@x.test").await, ["google_linked"]);
    assert_eq!(
        count(pool, "SELECT count(*)::bigint FROM auth_accounts WHERE provider = 'google' AND provider_account_id = 'g-ana' AND user_id = $1", &[&password_user]).await,
        1
    );

    let base_user = finish(
        &base,
        &mock,
        Profile {
            code: "code-taken-base".into(),
            provider: "github",
            account_id: "4004".into(),
            email: Some("base@x.test".into()),
            email_verified: true,
            name: None,
            emails: None,
            token_nonce: None,
            verified_as_string: false,
        },
    )
    .await;
    let (base_access, _) = tokens(&base_user);
    let taken_user = whoami(&base, &base_access).await.body["value"]["subject"].as_str().unwrap().to_string();
    sqlx::query("UPDATE auth_verified_emails SET email = 'taken@x.test' WHERE user_id = $1")
        .bind(&taken_user)
        .execute(pool)
        .await
        .unwrap();
    let factors = factor_adds(pool, &taken_user).await;
    let relink = finish(
        &base,
        &mock,
        Profile {
            code: "code-taken".into(),
            provider: "google",
            account_id: "g-taken".into(),
            email: Some("taken@x.test".into()),
            email_verified: true,
            name: None,
            emails: None,
            token_nonce: None,
            verified_as_string: false,
        },
    )
    .await;
    let (taken_access, _) = tokens(&relink);
    assert_eq!(whoami(&base, &taken_access).await.body["value"]["subject"], taken_user);
    assert_eq!(whoami(&base, &taken_access).await.body["value"]["email"], "taken@x.test");
    assert_eq!(people(pool, "base@x.test").await, 1);
    assert_eq!(people(pool, "taken@x.test").await, 0);
    assert_eq!(factor_adds(pool, &taken_user).await, factors + 1);

    let gap = finish(
        &base,
        &mock,
        Profile {
            code: "code-gap".into(),
            provider: "google",
            account_id: "g-gap".into(),
            email: Some("gap@x.test".into()),
            email_verified: true,
            name: Some("Gap".into()),
            emails: None,
            token_nonce: None,
            verified_as_string: false,
        },
    )
    .await;
    let _ = tokens(&gap);
    let gap_user = user_of(pool, "gap@x.test").await.unwrap();
    let gap_factors = factor_adds(pool, &gap_user).await;
    sqlx::query("DELETE FROM auth_verified_emails WHERE email = 'gap@x.test'").execute(pool).await.unwrap();
    let again = finish(
        &base,
        &mock,
        Profile {
            code: "code-gap-2".into(),
            provider: "google",
            account_id: "g-gap".into(),
            email: Some("gap@x.test".into()),
            email_verified: true,
            name: Some("Gap".into()),
            emails: None,
            token_nonce: None,
            verified_as_string: false,
        },
    )
    .await;
    let (gap_access, _) = tokens(&again);
    let gap_me = whoami(&base, &gap_access).await;
    assert_eq!(gap_me.body["value"]["subject"], gap_user);
    assert!(gap_me.body["value"].get("email").is_none());
    assert_eq!(factor_adds(pool, &gap_user).await, gap_factors);
    assert!(user_of(pool, "gap@x.test").await.is_none());

    let sessions_before = count(pool, "SELECT count(*)::bigint FROM auth_sessions", &[]).await;
    let thrown = finish(
        &base,
        &mock,
        Profile {
            code: "code-fail".into(),
            provider: "google",
            account_id: "g-fail".into(),
            email: Some("fail@x.test".into()),
            email_verified: true,
            name: None,
            emails: None,
            token_nonce: None,
            verified_as_string: false,
        },
    )
    .await;
    assert_eq!(thrown.status, 400);
    assert_eq!(error_text(&thrown.body), "signup rejected");
    no_residue(pool, "fail@x.test", "g-fail", sessions_before).await;

    let left = finish(
        &base,
        &mock,
        Profile {
            code: "code-left".into(),
            provider: "google",
            account_id: "g-left".into(),
            email: Some("left@x.test".into()),
            email_verified: true,
            name: None,
            emails: None,
            token_nonce: None,
            verified_as_string: false,
        },
    )
    .await;
    let right = finish(
        &base,
        &mock,
        Profile {
            code: "code-right".into(),
            provider: "github",
            account_id: "5005".into(),
            email: Some("right@x.test".into()),
            email_verified: true,
            name: None,
            emails: None,
            token_nonce: None,
            verified_as_string: false,
        },
    )
    .await;
    let left_user = user_of(pool, "left@x.test").await.unwrap();
    let right_user = user_of(pool, "right@x.test").await.unwrap();
    let _ = (tokens(&left), tokens(&right));
    sqlx::query("UPDATE auth_verified_emails SET user_id = $1 WHERE email = 'left@x.test'")
        .bind(&right_user)
        .execute(pool)
        .await
        .unwrap();
    let sessions_left = sessions_of(pool, &left_user).await;
    let clash = finish(
        &base,
        &mock,
        Profile {
            code: "code-clash".into(),
            provider: "google",
            account_id: "g-left".into(),
            email: Some("left@x.test".into()),
            email_verified: true,
            name: None,
            emails: None,
            token_nonce: None,
            verified_as_string: false,
        },
    )
    .await;
    assert_eq!(clash.status, 409);
    assert_eq!(error_text(&clash.body), "this account is already linked");
    assert_eq!(sessions_of(pool, &left_user).await, sessions_left);
    assert_eq!(sessions_of(pool, &right_user).await, 1);

    let off = finish(
        &base,
        &mock,
        Profile {
            code: "code-off".into(),
            provider: "google",
            account_id: "g-off".into(),
            email: Some("off@x.test".into()),
            email_verified: true,
            name: None,
            emails: None,
            token_nonce: None,
            verified_as_string: false,
        },
    )
    .await;
    let (off_access, _) = tokens(&off);
    let off_user = user_of(pool, "off@x.test").await.unwrap();
    sqlx::query("INSERT INTO auth_users (user_id, disabled_at) VALUES ($1, now())")
        .bind(&off_user)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM auth_accounts WHERE provider = 'google' AND provider_account_id = 'g-off'")
        .execute(pool)
        .await
        .unwrap();
    let off_sessions = sessions_of(pool, &off_user).await;
    let blocked = finish(
        &base,
        &mock,
        Profile {
            code: "code-off-2".into(),
            provider: "google",
            account_id: "g-off-2".into(),
            email: Some("off@x.test".into()),
            email_verified: true,
            name: None,
            emails: None,
            token_nonce: None,
            verified_as_string: false,
        },
    )
    .await;
    assert_eq!(blocked.status, 401);
    assert_eq!(error_text(&blocked.body), "NOT_LOGGED_IN");
    assert_eq!(sessions_of(pool, &off_user).await, off_sessions);
    assert_eq!(count(pool, "SELECT count(*)::bigint FROM auth_accounts WHERE user_id = $1", &[&off_user]).await, 0);
    assert_eq!(whoami(&base, &off_access).await.status, 401);

    let host = base.trim_start_matches("http://");
    let xff_body = r#"{"code":"x","state":"state-xff","codeVerifier":"verifier-xff","nonce":"nonce-xff"}"#;
    let (xff_status, xff_body_value) = raw_exchange(
        host,
        &format!(
            "POST /auth/oauth/google/callback HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nX-Forwarded-For: 6.6.6.6, 1.1.1.1\r\nX-Forwarded-For: 198.51.100.9\r\nX-Real-IP: 203.0.113.8"
        ),
        xff_body,
    )
    .await;
    assert_eq!(xff_status, 400);
    assert_eq!(error_text(&xff_body_value), "invalid state");
    assert!(bucket(pool, "ip", "127.0.0.1").await > 0);
    assert_eq!(bucket(pool, "ip", "198.51.100.9").await, 0);

    let failures_before = failure_audits(pool).await;
    for n in 0..10 {
        let reply = finish(
            &base,
            &mock,
            Profile {
                code: format!("cap-{n}"),
                provider: "google",
                account_id: format!("g-cap-{n}"),
                email: Some("cap@x.test".into()),
                email_verified: false,
                name: None,
                emails: None,
                token_nonce: None,
                verified_as_string: false,
            },
        )
        .await;
        assert_eq!(reply.status, 400, "{}", error_text(&reply.body));
        assert_eq!(error_text(&reply.body), "email not verified");
    }
    assert_eq!(bucket(pool, "account", &auth_session::token_hash("cap@x.test")).await, 10);
    let hits_before = mock.hits();
    let limited = finish(
        &base,
        &mock,
        Profile {
            code: "cap-ok".into(),
            provider: "google",
            account_id: "g-cap-ok".into(),
            email: Some("cap@x.test".into()),
            email_verified: true,
            name: None,
            emails: None,
            token_nonce: None,
            verified_as_string: false,
        },
    )
    .await;
    assert_eq!(limited.status, 429);
    assert_eq!(error_text(&limited.body), "too many attempts");
    assert!(limited.retry_after.is_some());
    assert!(mock.hits() > hits_before);
    assert_eq!(people(pool, "cap@x.test").await, 0);
    assert_eq!(failure_audits(pool).await, failures_before + 10);
    assert_eq!(bucket(pool, "account", &auth_session::token_hash("cap@x.test")).await, 10);

    let ip_now = bucket(pool, "ip", "127.0.0.1").await;
    assert!(ip_now < 30, "the IP quota filled up too early: {ip_now}");
    let held = start(&base, "google", None).await;
    assert_eq!(held.status, 200, "{}", error_text(&held.body));
    let held_ticket = ticket_from(&held.body);
    let held_hits = mock.hits();
    loop {
        if bucket(pool, "ip", "127.0.0.1").await >= 30 {
            break;
        }
        let burned = callback_with(&base, "google", "nothing", "filler-state", "filler-verifier", "filler-nonce", None).await;
        assert_eq!(burned.status, 400, "{}", error_text(&burned.body));
    }
    let blocked_ip = callback_with(
        &base,
        "google",
        "code-held",
        &held_ticket.state,
        &held_ticket.verifier,
        &held_ticket.nonce,
        None,
    )
    .await;
    assert_eq!(blocked_ip.status, 429);
    assert_eq!(error_text(&blocked_ip.body), "too many attempts");
    assert!(request_row(pool, &held_ticket.state).await.is_some());
    assert_eq!(mock.hits(), held_hits);

    server.shutdown().await;
}

#[tokio::test]
async fn routes_close_without_method_or_without_config() {
    let _env = env_lock().lock().await;
    let _restore = EnvGuard::take();
    set_var("VITRAL_MASTER_KEY", TEST_MASTER_KEY);
    set_var("VITRAL_OAUTH_GOOGLE_CLIENT_ID", GOOGLE_ID);
    set_var("VITRAL_OAUTH_GOOGLE_CLIENT_SECRET", GOOGLE_SECRET);
    set_var("VITRAL_OAUTH_GOOGLE_REDIRECT_URI", REDIRECT);
    let scene = Scene::write(&config_with(native_with(&["password"])), SCENE);
    let server = TestServer::start(&scene.path, false).await.unwrap();
    let base = http_base(&server.url);
    let closed = start(&base, "google", None).await;
    assert_eq!(closed.status, 400);
    assert_eq!(error_text(&closed.body), "method unavailable");
    let github = start(&base, "github", None).await;
    assert_eq!(error_text(&github.body), "method unavailable");
    server.shutdown().await;

    clear_oauth_env();
    set_var("VITRAL_MASTER_KEY", TEST_MASTER_KEY);
    let scene = Scene::write(&config_with(native_with(&["google"])), SCENE);
    let server = TestServer::start(&scene.path, false).await.unwrap();
    let base = http_base(&server.url);
    let missing = start(&base, "google", None).await;
    assert_eq!(missing.status, 400);
    assert_eq!(error_text(&missing.body), "oauth is not configured");
    server.shutdown().await;

    set_var("VITRAL_OAUTH_GOOGLE_CLIENT_ID", GOOGLE_ID);
    set_var("VITRAL_OAUTH_GOOGLE_CLIENT_SECRET", GOOGLE_SECRET);
    set_var("VITRAL_OAUTH_GOOGLE_REDIRECT_URI", "http://evil.example/cb");
    let scene = Scene::write(&config_with(native_with(&["google"])), SCENE);
    let server = TestServer::start(&scene.path, false).await.unwrap();
    let base = http_base(&server.url);
    let malformed = start(&base, "google", None).await;
    assert_eq!(malformed.status, 400);
    assert_eq!(error_text(&malformed.body), "oauth is not configured");
    server.shutdown().await;

    clear_oauth_env();
    unset("VITRAL_MASTER_KEY");
    set_var("VITRAL_OAUTH_GOOGLE_CLIENT_ID", GOOGLE_ID);
    set_var("VITRAL_OAUTH_GOOGLE_CLIENT_SECRET", GOOGLE_SECRET);
    set_var("VITRAL_OAUTH_GOOGLE_REDIRECT_URI", REDIRECT);
    let scene = Scene::write(&config_with(native_with(&["google"])), SCENE);
    let server = TestServer::start(&scene.path, false).await.unwrap();
    let base = http_base(&server.url);
    let off = start(&base, "google", None).await;
    assert_eq!(off.status, 400);
    assert_eq!(error_text(&off.body), "native auth is off");
    server.shutdown().await;
}

#[tokio::test]
async fn oauth_ip_is_last_forwarded_hop() {
    let _env = env_lock().lock().await;
    let _restore = EnvGuard::take();
    let mock = Mock::start().await;
    install_oauth(&mock).await;
    set_var("VITRAL_TRUSTED_PROXIES", "127.0.0.1");
    set_var("VITRAL_TRUSTED_PROXY_HEADER", "x-forwarded-for");
    let scene = Scene::write(&config_with(native_with(&["google"])), SCENE);
    let server = TestServer::start(&scene.path, false).await.unwrap();
    let base = http_base(&server.url);
    let host = base.trim_start_matches("http://");
    let body = r#"{"code":"x","state":"state-proxy","codeVerifier":"verifier-proxy","nonce":"nonce-proxy"}"#;
    let (status, parsed) = raw_exchange(
        host,
        &format!(
            "POST /auth/oauth/google/callback HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nX-Forwarded-For: 6.6.6.6, 1.1.1.1\r\nX-Forwarded-For: 198.51.100.9\r\nX-Real-IP: 203.0.113.8"
        ),
        body,
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(error_text(&parsed), "invalid state");
    assert_eq!(bucket(server.pool(), "ip", "198.51.100.9").await, 1);
    assert_eq!(bucket(server.pool(), "ip", "127.0.0.1").await, 0);
    assert_eq!(bucket(server.pool(), "ip", "6.6.6.6").await, 0);
    assert_eq!(bucket(server.pool(), "ip", "203.0.113.8").await, 0);
    assert_eq!(mock.hits(), 0);
    server.shutdown().await;
}

#[tokio::test]
async fn start_counts_attempt_and_sweep_runs_in_batches() {
    let _env = env_lock().lock().await;
    let _restore = EnvGuard::take();
    clear_oauth_env();
    set_var("VITRAL_MASTER_KEY", TEST_MASTER_KEY);
    set_var("VITRAL_OAUTH_GOOGLE_CLIENT_ID", GOOGLE_ID);
    set_var("VITRAL_OAUTH_GOOGLE_CLIENT_SECRET", GOOGLE_SECRET);
    set_var("VITRAL_OAUTH_GOOGLE_REDIRECT_URI", REDIRECT);
    let scene = Scene::write(&config_with(native_with(&["google"])), SCENE);
    let server = TestServer::start(&scene.path, false).await.unwrap();
    let base = http_base(&server.url);
    let pool = server.pool();
    let max = vitral::auth_limits::Scope::OauthStart.policy().max_ip;
    for n in 1..=max {
        let reply = start(&base, "google", None).await;
        assert_eq!(reply.status, 200, "start {n}: {}", error_text(&reply.body));
    }
    assert_eq!(start_bucket(pool, "127.0.0.1").await, max);
    assert_eq!(bucket(pool, "ip", "127.0.0.1").await, 0);
    let limited = start(&base, "google", None).await;
    assert_eq!(limited.status, 429);
    assert_eq!(error_text(&limited.body), "too many attempts");
    assert!(limited.retry_after.is_some());
    assert_eq!(start_bucket(pool, "127.0.0.1").await, max);
    let live = count(pool, "SELECT count(*)::bigint FROM auth_oauth_requests WHERE expires_at > now()", &[]).await;
    assert_eq!(live, i64::from(max));

    let extra = auth_oauth::SWEEP_MAX_BATCHES * auth_oauth::SWEEP_BATCH + 1;
    let inserted = sqlx::query(
        "INSERT INTO auth_oauth_requests (state_hash, provider, verifier_hash, nonce_hash, expires_at) \
         SELECT 'sweep-' || g::text, 'google', 'v', 'n', now() - interval '1 minute' \
         FROM generate_series(1, $1) AS g",
    )
    .bind(extra)
    .execute(pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(inserted, extra as u64);
    let expired_before = count(pool, "SELECT count(*)::bigint FROM auth_oauth_requests WHERE expires_at <= now()", &[]).await;
    assert_eq!(expired_before, extra);
    auth_oauth::sweep(pool).await.unwrap();
    let expired_after = count(pool, "SELECT count(*)::bigint FROM auth_oauth_requests WHERE expires_at <= now()", &[]).await;
    let live_after = count(pool, "SELECT count(*)::bigint FROM auth_oauth_requests WHERE expires_at > now()", &[]).await;
    assert_eq!(live_after, live);
    assert!(expired_before - expired_after > auth_oauth::SWEEP_BATCH);
    assert_eq!(expired_after, 1);
    server.shutdown().await;
}
