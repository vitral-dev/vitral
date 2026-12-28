//! Sign in with Claude. The provider is a local HTTP server that answers with the `id_token` and the
//! JWKS each case sets: no real Claude app takes part. It never prints tokens, verifiers or secrets.
#![allow(clippy::await_holding_lock)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use vitral::auth_oauth::TestSigner;
use vitral::auth_session;
use vitral::harness::TestServer;

use crate::support::{
    EnvGuard, GithubMock, REDIRECT, Reply, Scene, env_lock, http_base, notices, now_step, post, remove_var,
    seed_password_user, send, set_var, start,
};

const ISSUER: &str = "https://identity.anthropic.com/users";
const CLIENT_ID: &str = "vitral-test-claude";
const CLIENT_SECRET: &str = "vitral-test-secret-claude";
const GOOGLE_ISSUER: &str = "https://accounts.google.com";
const GOOGLE_ID: &str = "vitral-test-google";
const METHODS: &[&str] = &["password", "totp", "claude"];

const RSA_PEM: &[u8] = include_bytes!("../fixtures/auth/rsa-test-key.pem");
/// Public modulus of `rsa-test-key.pem`.
const RSA_N: &str = "tRTARqDPrnDWjVdeb6saLYowbN8h3VeRg671AwjDSk5qT-WInbXckgpj79e8_UpO4P1QHL10NfFLmlFTY3rRRWloqG0wEIB6nA4ta2Csr5IJcLjaC9BrK9wk9MMGmfk5L9QPrFahWnDeNi23pxgHaHAIhEKIBlZr0kZgB-9kbIwprvlWXJ1Q7NGSToppxqpKOiLYmckZ-9cm5zoacD9lzQl767PJombyBMnD2PvrW43kp5nIaCqcPO121AWIJJyenZcns1A6Axdq4Ru_2qjcOxTQA70oCRKPO4i0DsTQe6h1cPR4c-iqGp17DLaAplSRyzDEkWjKgI9avifsBebqXQ";

fn rsa_jwk(alg: Option<&str>) -> Value {
    let mut jwk = json!({"kty": "RSA", "use": "sig", "kid": "rsa-1", "n": RSA_N, "e": "AQAB"});
    if let Some(alg) = alg {
        jwk["alg"] = json!(alg);
    }
    jwk
}

fn sign_rsa(alg: Algorithm, kid: &str, claims: &Value) -> String {
    let mut header = Header::new(alg);
    header.kid = Some(kid.to_string());
    jsonwebtoken::encode(&header, claims, &EncodingKey::from_rsa_pem(RSA_PEM).unwrap()).unwrap()
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

// ---------------------------------------------------------------------------------------------
// The provider.

#[derive(Default)]
struct MockState {
    jwks: String,
    id_token: Option<String>,
    /// Headers and body of every token request.
    token_requests: Vec<(String, Vec<u8>)>,
}

struct Mock {
    base: String,
    signer: TestSigner,
    state: Arc<Mutex<MockState>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Mock {
    /// Starts the provider and points the Claude variables at it.
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let state = Arc::new(Mutex::new(MockState::default()));
        let shared = Arc::clone(&state);
        let task = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let _ = serve(&mut socket, &shared).await;
            }
        });
        for (key, value) in [
            ("VITRAL_OAUTH_CLAUDE_CLIENT_ID", CLIENT_ID.to_string()),
            ("VITRAL_OAUTH_CLAUDE_CLIENT_SECRET", CLIENT_SECRET.to_string()),
            ("VITRAL_OAUTH_CLAUDE_REDIRECT_URI", REDIRECT.to_string()),
            ("VITRAL_OAUTH_CLAUDE_AUTHORIZE_URL", format!("{base}/authorize")),
            ("VITRAL_OAUTH_CLAUDE_TOKEN_URL", format!("{base}/token")),
            ("VITRAL_OAUTH_CLAUDE_JWKS_URL", format!("{base}/jwks")),
        ] {
            set_var(key, &value);
        }
        let mock = Self { base, signer: TestSigner::generate(), state, task };
        mock.publish(rsa_jwk(Some("RS256")));
        mock
    }

    /// Google on the same server, for the cases that compare both providers.
    fn install_google(&self) {
        for (key, value) in [
            ("VITRAL_OAUTH_GOOGLE_CLIENT_ID", GOOGLE_ID.to_string()),
            ("VITRAL_OAUTH_GOOGLE_CLIENT_SECRET", "vitral-test-secret-google".to_string()),
            ("VITRAL_OAUTH_GOOGLE_REDIRECT_URI", REDIRECT.to_string()),
            ("VITRAL_OAUTH_GOOGLE_AUTHORIZE_URL", format!("{}/authorize", self.base)),
            ("VITRAL_OAUTH_GOOGLE_TOKEN_URL", format!("{}/token", self.base)),
            ("VITRAL_OAUTH_GOOGLE_JWKS_URL", format!("{}/jwks", self.base)),
        ] {
            set_var(key, &value);
        }
    }

    /// The key set: the P-256 key of the signer and that RSA key.
    fn publish(&self, rsa: Value) {
        let mut set: Value = serde_json::from_str(self.signer.jwks_json()).unwrap();
        set["keys"].as_array_mut().unwrap().push(rsa);
        self.state.lock().unwrap().jwks = set.to_string();
    }

    fn answer(&self, id_token: Option<String>) {
        self.state.lock().unwrap().id_token = id_token;
    }

    fn hits(&self) -> usize {
        self.state.lock().unwrap().token_requests.len()
    }

    fn last_request(&self) -> (String, Vec<u8>) {
        self.state.lock().unwrap().token_requests.last().unwrap().clone()
    }

    /// A whole sign-in with an ES256 token of the default claims, after `edit`.
    async fn sign_in(&self, base: &str, sub: &str, email: &str, edit: impl FnOnce(&mut Value)) -> Reply {
        let ticket = begin(base, "claude").await;
        let mut claims = claims_for(&ticket, sub, email);
        edit(&mut claims);
        self.answer(Some(self.signer.sign(&claims).unwrap()));
        ticket.callback(base, Some(json!(ISSUER))).await
    }
}

async fn serve(socket: &mut tokio::net::TcpStream, state: &Mutex<MockState>) -> Result<(), ()> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let (head, body) = loop {
        let n = socket.read(&mut tmp).await.map_err(|_| ())?;
        if n == 0 {
            return Err(());
        }
        buf.extend_from_slice(&tmp[..n]);
        let Some(pos) = buf.windows(4).position(|mark| mark == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&buf[..pos]).to_string();
        let len = head
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, value)| value.trim().parse::<usize>().ok())
            .unwrap_or(0);
        if buf.len() >= pos + 4 + len {
            break (head, buf[pos + 4..pos + 4 + len].to_vec());
        }
    };
    let reply = {
        let mut guard = state.lock().unwrap();
        match head.split_whitespace().nth(1).unwrap_or("") {
            "/token" => {
                guard.token_requests.push((head.clone(), body));
                let mut reply = json!({"access_token": "mock-access", "token_type": "Bearer", "expires_in": 3600});
                if let Some(id_token) = &guard.id_token {
                    reply["id_token"] = json!(id_token);
                }
                reply.to_string()
            }
            "/jwks" => guard.jwks.clone(),
            _ => json!({"error": "not_found"}).to_string(),
        }
    };
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        reply.len()
    );
    socket.write_all(head.as_bytes()).await.map_err(|_| ())?;
    socket.write_all(reply.as_bytes()).await.map_err(|_| ())?;
    let _ = socket.shutdown().await;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// The browser.

struct Ticket {
    provider: String,
    url: String,
    state: String,
    nonce: String,
    verifier: String,
}

impl Ticket {
    /// Posts the callback. `iss` is what the redirect carried, or `None` when the app did not pass it.
    async fn callback(&self, base: &str, iss: Option<Value>) -> Reply {
        let mut body = json!({
            "code": "mock-code",
            "state": self.state,
            "codeVerifier": self.verifier,
            "nonce": self.nonce,
        });
        if let Some(iss) = iss {
            body["iss"] = iss;
        }
        callback_to(base, &self.provider, &body).await
    }
}

async fn callback_to(base: &str, provider: &str, body: &Value) -> Reply {
    let url = format!("{base}/auth/oauth/{provider}/callback");
    send("POST", &url, None, Some(body.to_string().into_bytes()), &[]).await
}

async fn start_route(base: &str, provider: &str) -> Reply {
    send("POST", &format!("{base}/auth/oauth/{provider}/start"), None, Some(b"{}".to_vec()), &[]).await
}

async fn begin(base: &str, provider: &str) -> Ticket {
    let started = start_route(base, provider).await;
    assert_eq!(started.status, 200, "{}", error_of(&started));
    let field = |key: &str| started.body[key].as_str().unwrap().to_string();
    Ticket {
        provider: provider.to_string(),
        url: field("authorizationUrl"),
        state: field("state"),
        nonce: field("nonce"),
        verifier: field("codeVerifier"),
    }
}

/// The claims of a verified person, as Claude documents them.
fn claims_for(ticket: &Ticket, sub: &str, email: &str) -> Value {
    let now = now_secs();
    json!({
        "iss": ISSUER,
        "aud": CLIENT_ID,
        "sub": sub,
        "iat": now,
        "nbf": now,
        "exp": now + 600,
        "auth_time": now,
        "jti": "jti-1",
        "amr": ["otp"],
        "nonce": ticket.nonce,
        "email": email,
        "email_verified": true,
        "name": "Ana",
    })
}

/// Claude never sends `false`: an unverified address has no `email_verified`.
fn unverified(claims: &mut Value) {
    claims.as_object_mut().unwrap().remove("email_verified");
}

fn error_of(reply: &Reply) -> &str {
    reply.body["error"].as_str().unwrap_or("")
}

fn access_of(reply: &Reply) -> String {
    assert_eq!(reply.status, 200, "{}", error_of(reply));
    assert!(reply.body["refreshToken"].is_string());
    reply.body["accessToken"].as_str().expect("an access token").to_string()
}

async fn whoami(base: &str, access: &str) -> Value {
    let reply = post(&format!("{base}/api/query"), access, r#"{"path":"whoami"}"#).await;
    assert_eq!(reply.status, 200, "{}", reply.text);
    reply.body["value"].clone()
}

async fn count(pool: &sqlx::PgPool, sql: &str, bind: &str) -> i64 {
    sqlx::query_scalar(sql).bind(bind).fetch_one(pool).await.unwrap()
}

async fn owner(pool: &sqlx::PgPool, sub: &str) -> Option<String> {
    sqlx::query_scalar("SELECT user_id FROM auth_accounts WHERE provider = 'claude' AND provider_account_id = $1")
        .bind(sub)
        .fetch_optional(pool)
        .await
        .unwrap()
}

async fn email_owner(pool: &sqlx::PgPool, email: &str) -> Option<String> {
    sqlx::query_scalar("SELECT user_id FROM auth_verified_emails WHERE email = $1")
        .bind(email)
        .fetch_optional(pool)
        .await
        .unwrap()
}

/// Rows a sign-in could create: accounts, emails, sessions, challenges and app users.
async fn written(pool: &sqlx::PgPool) -> i64 {
    sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM auth_accounts) + (SELECT count(*) FROM auth_verified_emails) \
              + (SELECT count(*) FROM auth_sessions) + (SELECT count(*) FROM auth_mfa_challenges) \
              + (SELECT count(*) FROM documents WHERE table_name = 'people')",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn sessions_of(pool: &sqlx::PgPool, user: &str) -> i64 {
    count(pool, "SELECT count(*) FROM auth_sessions WHERE user_id = $1 AND revoked_at IS NULL", user).await
}

// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn claude_signs_up_with_es256_or_rs256() {
    let _env = env_lock().lock().await;
    let _restore = EnvGuard::take();
    let mock = Mock::start().await;
    let (_scene, server) = start(Some(METHODS)).await;
    let base = http_base(&server);
    let pool = server.pool();

    let ticket = begin(&base, "claude").await;
    let (endpoint, query) = ticket.url.split_once('?').unwrap();
    assert_eq!(endpoint, format!("{}/authorize", mock.base));
    let sent: HashMap<String, String> = form_urlencoded::parse(query.as_bytes()).into_owned().collect();
    let challenge = {
        use base64::Engine as _;
        use sha2::{Digest, Sha256};
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(ticket.verifier.as_bytes()))
    };
    let expected = [
        ("response_type", "code"),
        ("client_id", CLIENT_ID),
        ("redirect_uri", REDIRECT),
        ("scope", "openid email profile"),
        ("state", ticket.state.as_str()),
        ("nonce", ticket.nonce.as_str()),
        ("code_challenge", challenge.as_str()),
        ("code_challenge_method", "S256"),
    ];
    assert_eq!(sent, expected.map(|(key, value)| (key.to_string(), value.to_string())).into());

    mock.answer(Some(mock.signer.sign(&claims_for(&ticket, "Sub-ana", "Ana@x.test")).unwrap()));
    let done = ticket.callback(&base, Some(json!(ISSUER))).await;
    let me = whoami(&base, &access_of(&done)).await;
    assert_eq!(me["email"], "ana@x.test");
    assert_eq!(me["name"], "Ana");
    let user = me["subject"].as_str().unwrap().to_string();
    assert_eq!(owner(pool, "Sub-ana").await.as_deref(), Some(user.as_str()));
    assert_eq!(email_owner(pool, "ana@x.test").await.as_deref(), Some(user.as_str()));
    let meta: Value = sqlx::query_scalar("SELECT meta FROM auth_audit WHERE event = 'factor_add' AND user_id = $1")
        .bind(&user)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(meta, json!({"provider": "claude"}));

    // `client_secret_post`: everything in the form body and no HTTP Basic.
    let (head, body) = mock.last_request();
    let head = head.to_ascii_lowercase();
    assert!(head.starts_with("post /token "));
    assert!(head.contains("content-type: application/x-www-form-urlencoded"));
    assert!(!head.contains("authorization:"), "the token request carries an Authorization header");
    let form: HashMap<String, String> = form_urlencoded::parse(&body).into_owned().collect();
    let expected = [
        ("grant_type", "authorization_code"),
        ("code", "mock-code"),
        ("redirect_uri", REDIRECT),
        ("client_id", CLIENT_ID),
        ("client_secret", CLIENT_SECRET),
        ("code_verifier", ticket.verifier.as_str()),
    ];
    assert!(form == expected.map(|(key, value)| (key.to_string(), value.to_string())).into(), "token request form");

    // An app switched to RS256 in the Claude Console. The account is the same one.
    let ticket = begin(&base, "claude").await;
    mock.answer(Some(sign_rsa(Algorithm::RS256, "rsa-1", &claims_for(&ticket, "Sub-ana", "ana@x.test"))));
    let again = ticket.callback(&base, Some(json!(ISSUER))).await;
    assert_eq!(whoami(&base, &access_of(&again)).await["subject"], user.as_str());

    // `sub` is case-sensitive: this one is another person.
    let other = mock.sign_in(&base, "sub-ana", "other@x.test", |_| {}).await;
    assert_ne!(whoami(&base, &access_of(&other)).await["subject"], user.as_str());
    server.shutdown().await;
}

#[tokio::test]
async fn an_id_token_that_does_not_check_out_is_rejected() {
    let _env = env_lock().lock().await;
    let _restore = EnvGuard::take();
    let mock = Mock::start().await;
    let (_scene, server) = start(Some(METHODS)).await;
    let base = http_base(&server);
    let before = written(server.pool()).await;

    type Edit = fn(&mut Value);
    let claims: &[(&str, Edit, &str)] = &[
        ("another issuer", |c| c["iss"] = json!("https://auth.claude.com"), "provider unavailable"),
        ("the issuer of Google", |c| c["iss"] = json!(GOOGLE_ISSUER), "provider unavailable"),
        ("a trailing slash", |c| c["iss"] = json!(format!("{ISSUER}/")), "provider unavailable"),
        ("another audience", |c| c["aud"] = json!("another-app"), "provider unavailable"),
        ("expired", |c| c["exp"] = json!(now_secs() - 600), "provider unavailable"),
        ("not valid yet", |c| c["nbf"] = json!(now_secs() + 600), "provider unavailable"),
        ("no sub", |c| drop(c.as_object_mut().unwrap().remove("sub")), "provider unavailable"),
        ("another nonce", |c| c["nonce"] = json!("another-nonce"), "invalid nonce"),
        ("no nonce", |c| drop(c.as_object_mut().unwrap().remove("nonce")), "invalid nonce"),
    ];
    for (case, edit, expected) in claims {
        let reply = mock.sign_in(&base, "sub-1", "a@x.test", edit).await;
        assert_eq!((reply.status, error_of(&reply)), (400, *expected), "{case}");
    }

    type Token = fn(&Mock, &Value) -> Option<String>;
    let tokens: &[(&str, Option<&str>, Token)] = &[
        ("no id_token", Some("RS256"), |_, _| None),
        ("signed by another key", Some("RS256"), |_, c| Some(TestSigner::generate().sign(c).unwrap())),
        ("an unknown kid", Some("RS256"), |_, c| Some(sign_rsa(Algorithm::RS256, "rsa-2", c))),
        ("not the alg of its key", Some("RS256"), |_, c| Some(sign_rsa(Algorithm::RS384, "rsa-1", c))),
        // Keys that would allow it: only ES256 and RS256 are accepted for Claude.
        ("RS384", Some("RS384"), |_, c| Some(sign_rsa(Algorithm::RS384, "rsa-1", c))),
        ("RS384, key without alg", None, |_, c| Some(sign_rsa(Algorithm::RS384, "rsa-1", c))),
        ("PS256, key without alg", None, |_, c| Some(sign_rsa(Algorithm::PS256, "rsa-1", c))),
    ];
    for (case, alg, token) in tokens {
        mock.publish(rsa_jwk(*alg));
        let ticket = begin(&base, "claude").await;
        mock.answer(token(&mock, &claims_for(&ticket, "sub-1", "a@x.test")));
        let reply = ticket.callback(&base, Some(json!(ISSUER))).await;
        assert_eq!((reply.status, error_of(&reply)), (400, "provider unavailable"), "{case}");
    }
    assert_eq!(written(server.pool()).await, before);
    server.shutdown().await;
}

#[tokio::test]
async fn the_callback_checks_state_pkce_nonce_and_the_issuer_before_the_exchange() {
    let _env = env_lock().lock().await;
    let _restore = EnvGuard::take();
    let mock = Mock::start().await;
    mock.install_google();
    let (_scene, server) = start(Some(&["claude", "google"])).await;
    let base = http_base(&server);

    let ticket = begin(&base, "claude").await;
    let with = |key: &str, value: &str| {
        let mut body = json!({
            "code": "mock-code",
            "state": ticket.state,
            "codeVerifier": ticket.verifier,
            "nonce": ticket.nonce,
            "iss": ISSUER,
        });
        body[key] = json!(value);
        body
    };
    for (key, expected) in [("state", "invalid state"), ("codeVerifier", "invalid pkce"), ("nonce", "invalid nonce")] {
        let reply = callback_to(&base, "claude", &with(key, "something-else")).await;
        assert_eq!((reply.status, error_of(&reply)), (400, expected));
    }
    // `state` is checked first, so a wrong issuer does not say whether the state exists.
    let mut both = with("state", "something-else");
    both["iss"] = json!("https://evil.example");
    assert_eq!(error_of(&callback_to(&base, "claude", &both).await), "invalid state");
    // The state of one provider is not good for the other.
    assert_eq!(error_of(&callback_to(&base, "google", &with("code", "mock-code")).await), "invalid state");
    let google = begin(&base, "google").await;
    let crossed = Ticket { provider: "claude".into(), ..google };
    assert_eq!(error_of(&crossed.callback(&base, Some(json!(ISSUER))).await), "invalid state");

    for iss in [
        None,
        Some(Value::Null),
        Some(json!("")),
        Some(json!([ISSUER])),
        Some(json!(format!("{ISSUER}/"))),
        Some(json!("https://auth.claude.com")),
        Some(json!(GOOGLE_ISSUER)),
    ] {
        let ticket = begin(&base, "claude").await;
        let reply = ticket.callback(&base, iss.clone()).await;
        assert_eq!((reply.status, error_of(&reply)), (400, "invalid issuer"), "{iss:?}");
        // The request is spent: the right issuer does not bring it back.
        let retry = ticket.callback(&base, Some(json!(ISSUER))).await;
        assert_eq!(error_of(&retry), "invalid state", "{iss:?}");
    }
    assert_eq!(mock.hits(), 0, "the code reached the token endpoint");
    server.shutdown().await;
}

#[tokio::test]
async fn only_a_verified_email_creates_or_links() {
    let _env = env_lock().lock().await;
    let _restore = EnvGuard::take();
    let mock = Mock::start().await;
    let (_scene, server) = start(Some(METHODS)).await;
    let base = http_base(&server);
    let pool = server.pool();
    seed_password_user(&server, "usr_ana", "ana@x.test").await;
    seed_password_user(&server, "usr_kim", "kim@x.test").await;
    let before = written(pool).await;

    type Edit = fn(&mut Value);
    let cases: &[(&str, Edit)] = &[
        ("absent", unverified),
        ("false", |c| c["email_verified"] = json!(false)),
        ("text", |c| c["email_verified"] = json!("true")),
        ("no email", |c| drop(c.as_object_mut().unwrap().remove("email"))),
    ];
    for (case, edit) in cases {
        // An address nobody has, and one that belongs to a user.
        for email in ["new@x.test", "ana@x.test"] {
            let reply = mock.sign_in(&base, "sub-ana", email, edit).await;
            assert_eq!((reply.status, error_of(&reply)), (400, "email not verified"), "{case} {email}");
        }
    }
    // U+212A (Kelvin sign) becomes `k` in Unicode lowercase. It is not the address of `kim@x.test`.
    let kelvin = mock.sign_in(&base, "sub-kelvin", "\u{212A}im@x.test", |_| {}).await;
    assert_eq!((kelvin.status, error_of(&kelvin)), (400, "email not verified"));
    assert_eq!(written(pool).await, before);

    // Verified: linked to the user that has the address, with its audit row and its notice.
    let linked = mock.sign_in(&base, "sub-ana", "ANA@x.test", |_| {}).await;
    let me = whoami(&base, &access_of(&linked)).await;
    assert_eq!(me["subject"], "usr_ana");
    assert_eq!(me["email"], "ana@x.test");
    assert_eq!(owner(pool, "sub-ana").await.as_deref(), Some("usr_ana"));
    assert_eq!(notices(pool, "ana@x.test").await, ["claude_linked"]);
    let added = "SELECT count(*) FROM auth_audit WHERE event = 'factor_add' AND user_id = $1 AND meta = '{\"provider\":\"claude\"}'";
    assert_eq!(count(pool, added, "usr_ana").await, 1);
    let _ = access_of(&mock.sign_in(&base, "sub-ana", "ana@x.test", |_| {}).await);
    assert_eq!(count(pool, added, "usr_ana").await, 1, "the second sign-in does not link again");
    assert_eq!(notices(pool, "ana@x.test").await, ["claude_linked"]);

    // The account is of one user and its verified address of another: nobody signs in.
    let clash = mock.sign_in(&base, "sub-ana", "kim@x.test", |_| {}).await;
    assert_eq!((clash.status, error_of(&clash)), (409, "this account is already linked"));
    assert_eq!(sessions_of(pool, "usr_kim").await, 0);
    assert_eq!(owner(pool, "sub-ana").await.as_deref(), Some("usr_ana"));
    server.shutdown().await;
}

#[tokio::test]
async fn a_linked_account_signs_in_when_the_email_is_not_verified() {
    let _env = env_lock().lock().await;
    let _restore = EnvGuard::take();
    let mock = Mock::start().await;
    let (_scene, server) = start(Some(METHODS)).await;
    let base = http_base(&server);
    let pool = server.pool();
    seed_password_user(&server, "usr_kim", "kim@x.test").await;
    let first = access_of(&mock.sign_in(&base, "sub-ana", "ana@x.test", |_| {}).await);
    let ana = whoami(&base, &first).await["subject"].as_str().unwrap().to_string();
    let rows = "SELECT count(*) FROM auth_accounts WHERE provider = $1";
    let emails = "SELECT count(*) FROM auth_verified_emails WHERE email LIKE $1";

    type Edit = fn(&mut Value);
    let cases: &[(&str, &str, Edit)] = &[
        ("the same address", "ana@x.test", unverified),
        ("a new address", "moved@x.test", unverified),
        // Neither linked to Kim nor a conflict: an unverified address is not looked up.
        ("the address of another user", "kim@x.test", unverified),
        ("no address", "", |c| drop(c.as_object_mut().unwrap().remove("email"))),
        ("an address that folds to another one", "\u{212A}im@x.test", |_| {}),
    ];
    for (case, email, edit) in cases {
        let reply = mock.sign_in(&base, "sub-ana", email, edit).await;
        let me = whoami(&base, &access_of(&reply)).await;
        assert_eq!(me["subject"], ana.as_str(), "{case}");
        assert!(me.get("email").is_none(), "{case}: the access token carries the email");
        assert_eq!(me["name"], "Ana", "{case}");
    }
    assert_eq!(count(pool, rows, "claude").await, 1);
    assert_eq!(count(pool, emails, "%").await, 2, "an unverified address was stored");
    assert_eq!(sessions_of(pool, "usr_kim").await, 0);
    let audit = "SELECT count(*) FROM auth_audit WHERE event = 'sign_in_success' AND user_id = $1";
    assert_eq!(count(pool, audit, &ana).await, 6);

    // The account limit is the one of the user, and a success gives the attempt back.
    let bucket = "SELECT coalesce(sum(count), 0)::bigint FROM auth_rate_limits \
                  WHERE scope = 'oauth' AND subject_kind = 'account' AND subject = $1";
    assert_eq!(count(pool, bucket, &ana).await, 0);

    // A disabled user does not get in, and it counts against that limit.
    sqlx::query("INSERT INTO auth_users (user_id, disabled_at) VALUES ($1, now())").bind(&ana).execute(pool).await.unwrap();
    let sessions = sessions_of(pool, &ana).await;
    let failures = "SELECT count(*) FROM auth_audit WHERE event = 'sign_in_failure' AND user_id = $1";
    for attempt in 1..=10 {
        let reply = mock.sign_in(&base, "sub-ana", "ana@x.test", unverified).await;
        assert_eq!((reply.status, error_of(&reply)), (401, "NOT_LOGGED_IN"));
        assert_eq!(count(pool, failures, &ana).await, attempt);
    }
    sqlx::query("UPDATE auth_users SET disabled_at = NULL WHERE user_id = $1").bind(&ana).execute(pool).await.unwrap();
    let limited = mock.sign_in(&base, "sub-ana", "ana@x.test", unverified).await;
    assert_eq!((limited.status, error_of(&limited)), (429, "too many attempts"));
    assert!(limited.header("retry-after").is_some());
    assert_eq!(sessions_of(pool, &ana).await, sessions);
    server.shutdown().await;
}

#[tokio::test]
async fn an_active_totp_still_asks_for_the_second_factor() {
    let _env = env_lock().lock().await;
    let _restore = EnvGuard::take();
    let mock = Mock::start().await;
    let (_scene, server) = start(Some(METHODS)).await;
    let base = http_base(&server);
    let pool = server.pool();
    let access = access_of(&mock.sign_in(&base, "sub-ana", "ana@x.test", |_| {}).await);
    let enroll = post(&format!("{base}/auth/totp/enroll"), &access, "{}").await;
    let secret = enroll.body["secret"].as_str().unwrap();
    let code = vitral::auth_totp::code_for_step_b32(secret, now_step()).unwrap();
    let complete = format!("{base}/auth/totp/enroll/complete");
    let enrolled = post(&complete, &access, &json!({"code": code}).to_string()).await;
    let backup = enrolled.body["backupCodes"].as_array().expect("backup codes").clone();

    // With the email verified, and by the linked account alone.
    let edits: [fn(&mut Value); 2] = [|_| {}, unverified];
    for (edit, backup) in edits.into_iter().zip(backup) {
        let before: i64 = sqlx::query_scalar("SELECT count(*) FROM auth_sessions").fetch_one(pool).await.unwrap();
        let challenged = mock.sign_in(&base, "sub-ana", "ana@x.test", edit).await;
        assert_eq!(challenged.status, 200, "{}", error_of(&challenged));
        assert_eq!(challenged.body["mfaRequired"], true);
        assert!(challenged.body.get("accessToken").is_none());
        let after: i64 = sqlx::query_scalar("SELECT count(*) FROM auth_sessions").fetch_one(pool).await.unwrap();
        assert_eq!(after, before, "the first factor opened a session");
        let factor: String = sqlx::query_scalar("SELECT factor FROM auth_mfa_challenges WHERE id = $1")
            .bind(challenged.body["id"].as_str().unwrap())
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(factor, "claude");
        let proof = json!({
            "id": challenged.body["id"],
            "mfaToken": challenged.body["mfaToken"],
            "backupCode": backup,
        });
        let url = format!("{base}/auth/totp/verify");
        let done = send("POST", &url, None, Some(proof.to_string().into_bytes()), &[]).await;
        assert_eq!(whoami(&base, &access_of(&done)).await["amr"], json!(["claude", "totp"]));
    }
    server.shutdown().await;
}

#[tokio::test]
async fn the_routes_stay_closed_without_the_method_or_the_variables() {
    let _env = env_lock().lock().await;
    let _restore = EnvGuard::take();
    let mock = Mock::start().await;
    let (_scene, server) = start(Some(&["password"])).await;
    let base = http_base(&server);
    let body = json!({"code": "c", "state": "s", "codeVerifier": "v", "nonce": "n", "iss": ISSUER});
    assert_eq!(error_of(&start_route(&base, "claude").await), "method unavailable");
    assert_eq!(error_of(&callback_to(&base, "claude", &body).await), "method unavailable");
    server.shutdown().await;

    // One variable missing, an override that is not HTTPS, and nothing at all.
    let closed: [fn(); 3] = [
        || remove_var("VITRAL_OAUTH_CLAUDE_CLIENT_SECRET"),
        || {
            set_var("VITRAL_OAUTH_CLAUDE_CLIENT_SECRET", CLIENT_SECRET);
            set_var("VITRAL_OAUTH_CLAUDE_TOKEN_URL", "http://claude.example/token");
        },
        || {
            for name in ["CLIENT_ID", "CLIENT_SECRET", "REDIRECT_URI", "AUTHORIZE_URL", "TOKEN_URL", "JWKS_URL"] {
                remove_var(&format!("VITRAL_OAUTH_CLAUDE_{name}"));
            }
        },
    ];
    for close in closed {
        close();
        let (_scene, server) = start(Some(METHODS)).await;
        let base = http_base(&server);
        assert_eq!(error_of(&start_route(&base, "claude").await), "oauth is not configured");
        assert_eq!(error_of(&callback_to(&base, "claude", &body).await), "oauth is not configured");
        server.shutdown().await;
    }
    assert_eq!(mock.hits(), 0);
}

#[tokio::test]
async fn google_and_github_keep_their_rules() {
    let _env = env_lock().lock().await;
    let _restore = EnvGuard::take();
    let mock = Mock::start().await;
    mock.install_google();
    let _github = GithubMock::start(4242, "octo@x.test").await;
    let config = crate::support::config(Some(&["google", "github", "claude"]));
    let scene = Scene::write(&config);
    let server = TestServer::start(&scene.path, false).await.unwrap();
    let base = http_base(&server);
    let google = async |iss: Option<Value>, edit: fn(&mut Value)| {
        let ticket = begin(&base, "google").await;
        let mut claims = claims_for(&ticket, "g-1", "gus@x.test");
        claims["iss"] = json!(GOOGLE_ISSUER);
        claims["aud"] = json!(GOOGLE_ID);
        edit(&mut claims);
        mock.answer(Some(mock.signer.sign(&claims).unwrap()));
        ticket.callback(&base, iss).await
    };
    // `iss` in the callback is Claude's: the others ignore it, whatever it says.
    for iss in [None, Some(json!("https://evil.example")), Some(json!(7))] {
        let _ = access_of(&google(iss.clone(), |_| {}).await);
        let _ = access_of(&begin(&base, "github").await.callback(&base, iss).await);
    }
    // A token of Claude is not one of Google.
    let foreign = google(None, |c| c["iss"] = json!(ISSUER)).await;
    assert_eq!(error_of(&foreign), "provider unavailable");
    // Linked or not, Google needs a verified email at every sign-in.
    let refused = google(None, unverified).await;
    assert_eq!((refused.status, error_of(&refused)), (400, "email not verified"));
    let subject = auth_session::token_hash("gus@x.test");
    let spent = "SELECT count(*) FROM auth_rate_limits WHERE scope = 'oauth' AND subject_kind = 'account' AND subject = $1";
    assert_eq!(count(server.pool(), spent, &subject).await, 1);
    server.shutdown().await;
}
