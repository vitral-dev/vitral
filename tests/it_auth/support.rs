//! Helpers for the `it_auth` tests: the settings each test starts its engine with, `/admin/auth/*`,
//! import and the redacted view. `tests/auth_alerts.rs` and `tests/auth_hash_slots.rs` use them too.
//! Never prints tokens, passwords, codes or secrets.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use vitral::auth_config::AuthAdminConfig;
use vitral::auth_limits::TrustedProxy;
use vitral::auth_session::{self, NewSession};
use vitral::envvars;
use vitral::harness::TestServer;
use vitral::subscribe::Engine;

pub const ADMIN: &str = "admin-token-for-tests-m10-0123456789";
pub const TEST_MASTER_KEY: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
pub const PASSWORD: &str = "secure-password-m10";
pub const GITHUB_ID: &str = "vitral-test-github";
pub const GITHUB_SECRET: &str = "vitral-test-secret-github";
pub const REDIRECT: &str = "http://127.0.0.1/cb";

pub const SCENE: &str = r#"
internalMutation("users:createFromAuth", {
  args: { email: v.string() },
  returns: v.string(),
  handler: async (ctx, args) => {
    const id = ctx.newId();
    await ctx.db.insert("people", { id, tenantId: "auth-test", email: args.email });
    return id;
  },
});

internalAction("email:sendAuthEmail", {
  args: { email: v.string(), template: v.string(), code: v.optional(v.string()), id: v.optional(v.string()), device: v.optional(v.string()) },
  handler: async () => null,
});

query("whoami", {
  access: { public: "identity for the admin test" },
  args: {},
  handler: async (ctx) => await ctx.auth.getUserIdentity(),
});

mutation("notes:add", {
  access: { public: "document for the admin test" },
  args: { tenantId: v.string(), title: v.string() },
  handler: async (ctx, args) => {
    const id = ctx.newId();
    await ctx.db.insert("notes", { id, tenantId: args.tenantId, title: args.title });
    return { id };
  },
});
"#;

/// Variables of one test by name (`VITRAL_OAUTH_*`), instead of the environment of the process.
pub type Vars = Vec<(&'static str, String)>;

pub fn test_master_key() -> envvars::MasterKey {
    envvars::parse_key(TEST_MASTER_KEY).map(Some)
}

/// Settings with the test master key and everything else off, the admin token included.
pub fn key_settings() -> AuthAdminConfig {
    AuthAdminConfig {
        master_key: test_master_key(),
        ..Default::default()
    }
}

/// [`key_settings`] with the admin token.
pub fn settings() -> AuthAdminConfig {
    AuthAdminConfig {
        admin_token: Some(ADMIN.into()),
        ..key_settings()
    }
}

/// The OAuth providers those variables configure, read as the process reads the environment.
pub fn oauth_from(vars: &[(&'static str, String)]) -> vitral::auth_oauth::Settings {
    vitral::auth_oauth::Settings::from_lookup(&|name| {
        vars.iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.clone())
    })
}

/// The proxy of the forwarded-address tests: 127.0.0.1 with `x-forwarded-for`.
pub fn local_proxy() -> TrustedProxy {
    TrustedProxy::parse("127.0.0.1", "x-forwarded-for").unwrap()
}

/// An engine with those settings on a pool of the test's own, without a `TestServer`: `enforce`, no
/// worker, scenes from `dir`.
pub async fn boot_engine(
    pool: sqlx::PgPool,
    dir: &Path,
    file_root: PathBuf,
    config: AuthAdminConfig,
) -> Result<Arc<Engine>, String> {
    Engine::boot_with_config(
        pool,
        dir,
        false,
        file_root,
        vitral::access::Mode::Enforce,
        vitral::deploy::ScenesSource::Dir,
        vitral::extwrites::Config::from_env()?,
        vitral::node::runtime::NodeRuntime::off(),
        vitral::clock::system(),
        config,
        None,
    )
    .await
}

pub struct Scene {
    pub path: PathBuf,
}

impl Scene {
    pub fn write(config: &str) -> Self {
        Self::write_source(config, SCENE)
    }

    pub fn write_source(config: &str, source: &str) -> Self {
        let path = std::env::temp_dir().join(format!("vitral-auth-m10-{}-{}", std::process::id(), ulid::Ulid::new()));
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("auth.config.json"), config).unwrap();
        std::fs::write(path.join("admin.ts"), source).unwrap();
        Self { path }
    }
}

impl Drop for Scene {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// The fixture `auth.config.json` with `native` (or without it if `methods` is `None`).
pub fn config(methods: Option<&[&str]>) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/auth/auth.config.json");
    let mut value: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    if let Some(methods) = methods {
        value["native"] = json!({
            "applicationID": "native-app",
            "methods": methods,
            "createUser": "users:createFromAuth",
            "sendEmail": "email:sendAuthEmail",
            "rpID": "app.test",
        });
    }
    value["allowedOrigins"] = json!(["https://app.test"]);
    value.to_string()
}

/// With [`settings`].
pub async fn start(methods: Option<&[&str]>) -> (Scene, TestServer) {
    start_with(methods, settings()).await
}

pub async fn start_with(
    methods: Option<&[&str]>,
    settings: AuthAdminConfig,
) -> (Scene, TestServer) {
    let scene = Scene::write(&config(methods));
    let server = TestServer::start_with_config(&scene.path, false, settings)
        .await
        .unwrap();
    (scene, server)
}

/// With [`settings`].
pub async fn start_native() -> (Scene, TestServer) {
    start_native_with(settings()).await
}

pub async fn start_native_with(settings: AuthAdminConfig) -> (Scene, TestServer) {
    start_with(Some(&["password", "totp", "github", "passkey"]), settings).await
}

pub fn http_base(server: &TestServer) -> String {
    server.url.replacen("ws://", "http://", 1).trim_end_matches('/').to_string()
}

pub struct Reply {
    pub status: u16,
    pub headers: reqwest::header::HeaderMap,
    pub text: String,
    pub body: Value,
}

impl Reply {
    pub fn code(&self) -> &str {
        self.body["error"]["code"].as_str().unwrap_or("")
    }

    pub fn header(&self, name: &str) -> Option<String> {
        self.headers.get(name).and_then(|value| value.to_str().ok()).map(str::to_string)
    }

    /// Body and headers as a single string, for searching for sentinels.
    pub fn dump(&self) -> String {
        let mut out = self.text.clone();
        for (name, value) in &self.headers {
            out.push('\n');
            out.push_str(name.as_str());
            out.push_str(": ");
            out.push_str(&String::from_utf8_lossy(value.as_bytes()));
        }
        out
    }
}

pub fn client() -> reqwest::Client {
    reqwest::Client::builder().timeout(Duration::from_secs(120)).build().unwrap()
}

pub async fn send(
    method: &str,
    url: &str,
    bearer: Option<&str>,
    body: Option<Vec<u8>>,
    headers: &[(&str, &str)],
) -> Reply {
    let mut req = client().request(method.parse().unwrap(), url);
    if let Some(bearer) = bearer {
        req = req.header("authorization", format!("Bearer {bearer}"));
    }
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    if let Some(body) = body {
        req = req.header("content-type", "application/json").body(body);
    }
    let res = req.send().await.unwrap();
    let status = res.status().as_u16();
    let headers = res.headers().clone();
    let text = res.text().await.unwrap();
    let body = serde_json::from_str(&text).unwrap_or(Value::Null);
    Reply { status, headers, text, body }
}

pub async fn get(url: &str, bearer: &str) -> Reply {
    send("GET", url, Some(bearer), None, &[]).await
}

pub async fn post(url: &str, bearer: &str, body: &str) -> Reply {
    send("POST", url, Some(bearer), Some(body.as_bytes().to_vec()), &[]).await
}

/// A `vak_` key with that scope. Returns the id and the plaintext.
pub async fn admin_key(server: &TestServer, name: &str, scope: &str) -> (String, String) {
    let issued = vitral::adminkeys::create(server.pool(), name, scope).await.unwrap();
    (issued.id.clone(), issued.plaintext.clone())
}

/// User with a verified email and an argon2id password, without going through sign-up.
pub async fn seed_password_user(server: &TestServer, user_id: &str, email: &str) {
    let phc = vitral::auth_password::hash_password(PASSWORD).await.unwrap();
    sqlx::query("INSERT INTO auth_passwords (user_id, phc) VALUES ($1, $2)")
        .bind(user_id)
        .bind(&phc)
        .execute(server.pool())
        .await
        .unwrap();
    sqlx::query("INSERT INTO auth_verified_emails (email, user_id) VALUES ($1, $2)")
        .bind(email)
        .bind(user_id)
        .execute(server.pool())
        .await
        .unwrap();
}

/// Session with the given refresh token, plus its access token.
pub async fn seed_session(server: &TestServer, user_id: &str, refresh: &str) -> (String, String) {
    let created = auth_session::create_session_with(
        server.pool(),
        NewSession {
            user_id: user_id.to_string(),
            session_id: None,
            refresh_token: Some(refresh.to_string()),
            device: Default::default(),
        },
    )
    .await
    .unwrap();
    let access = server
        .engine
        .issue_access_token(user_id, &created.session_id, &Default::default())
        .await
        .unwrap();
    (created.session_id, access)
}

pub async fn sign_in(base: &str, email: &str, password: &str) -> Reply {
    sign_in_with(base, email, password, &[]).await
}

/// [`sign_in`] with that `User-Agent`.
pub async fn sign_in_from(base: &str, email: &str, user_agent: &str) -> Reply {
    sign_in_with(base, email, PASSWORD, &[("user-agent", user_agent)]).await
}

async fn sign_in_with(base: &str, email: &str, password: &str, headers: &[(&str, &str)]) -> Reply {
    send(
        "POST",
        &format!("{base}/auth/password/sign-in"),
        None,
        Some(json!({"email": email, "password": password}).to_string().into_bytes()),
        headers,
    )
    .await
}

pub async fn refresh(base: &str, token: &str) -> Reply {
    send(
        "POST",
        &format!("{base}/auth/token/refresh"),
        None,
        Some(json!({"refreshToken": token}).to_string().into_bytes()),
        &[],
    )
    .await
}

pub async fn count(pool: &sqlx::PgPool, sql: &str) -> i64 {
    sqlx::query_scalar::<_, i64>(sql).fetch_one(pool).await.unwrap()
}

/// Templates of the pending security notices for that address, oldest first. A notice is a
/// `sendEmail` job with `email` and `template` and nothing else: no code, no token, no id. Only
/// `new_device` adds `device`.
pub async fn notices(pool: &sqlx::PgPool, email: &str) -> Vec<String> {
    let rows: Vec<(String, sqlx::types::Json<Value>)> = sqlx::query_as(
        "SELECT status, args FROM jobs WHERE name = 'email:sendAuthEmail' AND args->>'email' = $1 \
         AND args->>'template' NOT IN ('verify_email', 'sign_up_notice', 'recovery', 'magic', 'otp') \
         ORDER BY run_at",
    )
    .bind(email)
    .fetch_all(pool)
    .await
    .unwrap();
    rows.iter()
        .map(|(status, args)| {
            assert_eq!(status, "pending");
            let mut keys: Vec<&str> = args.as_object().unwrap().keys().map(String::as_str).collect();
            keys.sort_unstable();
            let template = args["template"].as_str().unwrap();
            let expected: &[&str] = match template {
                "new_device" => &["device", "email", "template"],
                _ => &["email", "template"],
            };
            assert_eq!(keys, expected);
            template.to_string()
        })
        .collect()
}

pub fn now_step() -> u64 {
    vitral::auth_totp::current_step()
}

// ---------------------------------------------------------------------------------------------
// Local GitHub provider: a single profile, fixed at startup.

pub struct GithubMock {
    pub base: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for GithubMock {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl GithubMock {
    /// `id` is the numeric GitHub `id`; `email` is reported as primary and verified.
    pub async fn start(id: u64, email: &str) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let email = email.to_string();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let Ok(start) = read_start_line(&mut socket).await else {
                    continue;
                };
                let path = start.split_whitespace().nth(1).unwrap_or("").split('?').next().unwrap_or("").to_string();
                let body = match path.as_str() {
                    "/github/token" => json!({"access_token": "mock-access", "token_type": "bearer"}),
                    "/github/user" => json!({"id": id, "login": "octocat", "name": "Octo"}),
                    "/github/emails" => json!([{ "email": email, "primary": true, "verified": true }]),
                    _ => json!({"error": "not_found"}),
                };
                let text = body.to_string();
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    text.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(text.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        Self {
            base: format!("http://127.0.0.1:{port}"),
            task,
        }
    }

    /// The GitHub variables that point the engine at this provider.
    pub fn vars(&self) -> Vars {
        let base = &self.base;
        vec![
            ("VITRAL_OAUTH_GITHUB_CLIENT_ID", GITHUB_ID.to_string()),
            (
                "VITRAL_OAUTH_GITHUB_CLIENT_SECRET",
                GITHUB_SECRET.to_string(),
            ),
            ("VITRAL_OAUTH_GITHUB_REDIRECT_URI", REDIRECT.to_string()),
            (
                "VITRAL_OAUTH_GITHUB_AUTHORIZE_URL",
                format!("{base}/github/authorize"),
            ),
            (
                "VITRAL_OAUTH_GITHUB_TOKEN_URL",
                format!("{base}/github/token"),
            ),
            (
                "VITRAL_OAUTH_GITHUB_USER_URL",
                format!("{base}/github/user"),
            ),
            (
                "VITRAL_OAUTH_GITHUB_EMAILS_URL",
                format!("{base}/github/emails"),
            ),
        ]
    }

    /// [`settings`] with this provider.
    pub fn settings(&self) -> AuthAdminConfig {
        AuthAdminConfig {
            oauth: oauth_from(&self.vars()),
            ..settings()
        }
    }
}

/// Reads the whole request (headers and body) and returns the first line.
async fn read_start_line(socket: &mut tokio::net::TcpStream) -> Result<String, ()> {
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
            let len = header
                .lines()
                .find(|line| line.to_ascii_lowercase().starts_with("content-length:"))
                .and_then(|line| line.split_once(':'))
                .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            let mut have = buf.len() - (pos + 4);
            while have < len {
                let n = socket.read(&mut tmp).await.map_err(|_| ())?;
                if n == 0 {
                    break;
                }
                have += n;
            }
            return Ok(header.lines().next().unwrap_or("").to_string());
        }
        if buf.len() > 1024 * 1024 {
            return Err(());
        }
    }
}

/// Full GitHub OAuth flow against the mock. Returns the callback body.
pub async fn github_sign_in(base: &str) -> Reply {
    github_sign_in_with(base, &[]).await
}

/// [`github_sign_in`] with those headers on the callback.
pub async fn github_sign_in_with(base: &str, headers: &[(&str, &str)]) -> Reply {
    let started = send(
        "POST",
        &format!("{base}/auth/oauth/github/start"),
        None,
        Some(b"{}".to_vec()),
        &[],
    )
    .await;
    assert_eq!(started.status, 200, "{}", started.text);
    let field = |key: &str| started.body[key].as_str().unwrap().to_string();
    send(
        "POST",
        &format!("{base}/auth/oauth/github/callback"),
        None,
        Some(
            json!({
                "code": "mock-code",
                "state": field("state"),
                "codeVerifier": field("codeVerifier"),
                "nonce": field("nonce"),
            })
            .to_string()
            .into_bytes(),
        ),
        headers,
    )
    .await
}
