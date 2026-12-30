//! Google, GitHub and Claude OAuth. The routes are POST. If `Origin` is present, it must
//! be in `allowedOrigins`. `state`, the PKCE verifier, and the nonce are stored only
//! as SHA-256. The provider access token is not stored and is not written to the log.
//!
//! An `auth_oauth_requests` row lives [`REQUEST_TTL_MINUTES`] minutes. The callback
//! deletes it when redeeming it or when it is expired, before talking to the provider. The hourly
//! sweep deletes those nobody redeemed, [`SWEEP_BATCH`] at a time, while the batch comes back full
//! and up to [`SWEEP_MAX_BATCHES`] batches. Each `start` spends an IP attempt of
//! `oauth_start` and does not refund it. The callback uses `oauth` and refunds the attempt only
//! when it issues tokens. Several can be open at once.
//!
//! Signing up a new email runs `createUser` in the same transaction as the account,
//! the verified email, and the session. An email the provider does not mark verified does not
//! link or create a user.
//!
//! Google and Claude are OpenID Connect: the profile comes from the `id_token`, checked here
//! ([`OidcRules`]). Claude differs in two ways. The callback must carry the `iss` of the redirect
//! (RFC 9207), and a Claude account that is already linked signs in by its `sub` alone when the
//! email is not verified, because that claim depends on how the person signed in to Claude.

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use base64::Engine as _;
use jsonwebtoken::jwk::{
    AlgorithmParameters, CommonParameters, EllipticCurve, EllipticCurveKeyParameters,
    EllipticCurveKeyType, Jwk, JwkSet, KeyAlgorithm, KeyOperations, PublicKeyUse,
};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, decode_header, encode};
use p256::ecdsa::SigningKey;
use p256::pkcs8::{EncodePrivateKey, LineEnding};
use rand::RngCore;
use rand::rngs::OsRng;
use serde_json::{Map, Value, json};
use subtle::ConstantTimeEq;

use crate::auth_audit::{self, Event};
use crate::auth_device::Device;
use crate::auth_http::{allowed_origin, error, finish, json_body, json_ok};
use crate::auth_limits::{self, Attempt, Scope, SubjectKind};
use crate::auth_notice::{self, Notice};
use crate::auth_session::{self, SessionErr};
use crate::isolate::CallFail;
use crate::mutate::{AttemptHook, HookErr};
use crate::registry::Kind;
use crate::subscribe::Engine;

/// Lifetime of an in-progress authorization. The sweep and the callback use the same limit.
pub const REQUEST_TTL_MINUTES: i64 = 10;

/// One batch of the hourly sweep. The pass repeats while batches come back full.
pub const SWEEP_BATCH: i64 = 5000;
/// Cap on batches per pass. 8 × 5000 covers about 36,000 rows (10 abandoned
/// sign-ups per second for an hour). The next hour continues.
pub const SWEEP_MAX_BATCHES: i64 = 8;
/// Lock on the provider account + email pair. Taken before the session insert lock (`7243006`).
const OAUTH_LOCK_CLASS: i32 = 7_243_008;
const LEEWAY_SECS: u64 = 60;
const PROVIDER_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PROVIDER_BODY: usize = 64 * 1024;
const MAX_JWKS_BODY: usize = 512 * 1024;
const MAX_ID_TOKEN: usize = 16 * 1024;
const GOOGLE_ISS: &str = "https://accounts.google.com";
/// The `iss` of the `id_token` and of the redirect. It is not the host of the endpoints.
const CLAUDE_ISS: &str = "https://identity.anthropic.com/users";
const USER_AGENT: &str = "vitral";
const TEST_KID: &str = "oauth-test";

const MSG_TAKEN: &str = "this email is already registered";
const MSG_LINKED: &str = "this account is already linked";
const MSG_BIND: &str = "could not link the account";
const MSG_UNVERIFIED: &str = "email not verified";
const MSG_STATE: &str = "invalid state";
const MSG_PKCE: &str = "invalid pkce";
const MSG_NONCE: &str = "invalid nonce";
const MSG_ISSUER: &str = "invalid issuer";
const MSG_EXPIRED: &str = "request expired";
const MSG_PROVIDER: &str = "provider unavailable";
const MSG_DUP_STATE: &str = "duplicate state (23505)";

const INSERT_REQUEST_SQL: &str = "\
INSERT INTO auth_oauth_requests (state_hash, provider, verifier_hash, nonce_hash, expires_at) \
VALUES ($1, $2, $3, $4, now() + ($5::bigint * interval '1 minute'))";

const INSERT_ACCOUNT_SQL: &str =
    "INSERT INTO auth_accounts (provider, provider_account_id, user_id) VALUES ($1, $2, $3)";

const INSERT_EMAIL_SQL: &str = "INSERT INTO auth_verified_emails (email, user_id) VALUES ($1, $2)";

const SWEEP_SQL: &str = "\
DELETE FROM auth_oauth_requests WHERE state_hash IN ( \
    SELECT state_hash FROM auth_oauth_requests \
    WHERE expires_at <= now() \
    ORDER BY expires_at \
    LIMIT $1)";

const GOOGLE_AUTHORIZE: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const GOOGLE_TOKEN: &str = "https://oauth2.googleapis.com/token";
const GOOGLE_JWKS: &str = "https://www.googleapis.com/oauth2/v3/certs";
const GITHUB_AUTHORIZE: &str = "https://github.com/login/oauth/authorize";
const GITHUB_TOKEN: &str = "https://github.com/login/oauth/access_token";
const GITHUB_USER: &str = "https://api.github.com/user";
const GITHUB_EMAILS: &str = "https://api.github.com/user/emails";
const CLAUDE_AUTHORIZE: &str = "https://auth.claude.com/oauth/authorize";
const CLAUDE_TOKEN: &str = "https://auth.claude.com/v1/oauth/token";
const CLAUDE_JWKS: &str = "https://identity.anthropic.com/users/jwks.json";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Provider {
    Google,
    Github,
    Claude,
}

/// What an `id_token` must satisfy besides the signature, the audience, the times and the nonce.
struct OidcRules {
    issuer: &'static str,
    /// `None`: any algorithm the key allows ([`crate::auth::algorithm_for`]).
    algs: Option<&'static [Algorithm]>,
}

const GOOGLE_RULES: OidcRules = OidcRules { issuer: GOOGLE_ISS, algs: None };
/// ES256, or RS256 for an app switched to it in the Claude Console. During the switch either arrives.
const CLAUDE_RULES: OidcRules =
    OidcRules { issuer: CLAUDE_ISS, algs: Some(&[Algorithm::ES256, Algorithm::RS256]) };

impl Provider {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Google => "google",
            Self::Github => "github",
            Self::Claude => "claude",
        }
    }

    const fn scope(self) -> &'static str {
        match self {
            Self::Google | Self::Claude => "openid email profile",
            Self::Github => "read:user user:email",
        }
    }
}

#[derive(Clone)]
struct ProviderCfg {
    client_id: String,
    client_secret: String,
    redirect_uri: String,
    authorize_url: String,
    token_url: String,
    jwks_url: String,
    user_url: String,
    emails_url: String,
}

#[derive(Clone)]
enum Slot {
    Off,
    Closed,
    Ready(ProviderCfg),
}

/// Configuration read at startup. `Debug` does not show the secret.
#[derive(Clone)]
pub struct Settings {
    google: Slot,
    github: Slot,
    claude: Slot,
}

impl std::fmt::Debug for Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Settings")
            .field("google", &self.google.ready())
            .field("github", &self.github.ready())
            .field("claude", &self.claude.ready())
            .finish()
    }
}

impl Slot {
    const fn ready(&self) -> bool {
        matches!(self, Self::Ready(_))
    }

    fn note(&self, name: &str, method_on: bool) {
        match self {
            Self::Off if method_on => {
                eprintln!("vitral: oauth {name}: missing configuration; the route stays closed");
            }
            Self::Closed => {
                eprintln!("vitral: oauth {name}: invalid configuration; the route stays closed");
            }
            Self::Off | Self::Ready(_) => {}
        }
    }
}

/// No provider, as with no variable set.
impl Default for Settings {
    fn default() -> Self {
        Self { google: Slot::Off, github: Slot::Off, claude: Slot::Off }
    }
}

impl Settings {
    /// Reads the environment once. A partial or malformed provider stays closed and the
    /// process continues. It does not log the values.
    pub fn from_env() -> Self {
        Self::from_lookup(&env_string)
    }

    /// [`Self::from_env`] with the `VITRAL_OAUTH_*` values coming from `get` (tests pass their own).
    pub fn from_lookup(get: &dyn Fn(&str) -> Option<String>) -> Self {
        Self { google: google_slot(get), github: github_slot(get), claude: claude_slot(get) }
    }

    /// Startup notice. `Off` only if the method is requested. `Closed` always.
    pub fn note_closed(&self, google: bool, github: bool, claude: bool) {
        self.google.note("google", google);
        self.github.note("github", github);
        self.claude.note("claude", claude);
    }

    fn ready(&self, provider: Provider) -> Option<&ProviderCfg> {
        let slot = match provider {
            Provider::Google => &self.google,
            Provider::Github => &self.github,
            Provider::Claude => &self.claude,
        };
        match slot {
            Slot::Ready(cfg) => Some(cfg),
            Slot::Off | Slot::Closed => None,
        }
    }
}

/// Value of a variable by name. `None`: not set.
type Lookup<'a> = &'a dyn Fn(&str) -> Option<String>;

fn google_slot(get: Lookup<'_>) -> Slot {
    slot_from(
        get("VITRAL_OAUTH_GOOGLE_CLIENT_ID"),
        get("VITRAL_OAUTH_GOOGLE_CLIENT_SECRET"),
        get("VITRAL_OAUTH_GOOGLE_REDIRECT_URI"),
        &[
            (get("VITRAL_OAUTH_GOOGLE_AUTHORIZE_URL"), GOOGLE_AUTHORIZE),
            (get("VITRAL_OAUTH_GOOGLE_TOKEN_URL"), GOOGLE_TOKEN),
            (get("VITRAL_OAUTH_GOOGLE_JWKS_URL"), GOOGLE_JWKS),
        ],
        Provider::Google,
    )
}

fn github_slot(get: Lookup<'_>) -> Slot {
    slot_from(
        get("VITRAL_OAUTH_GITHUB_CLIENT_ID"),
        get("VITRAL_OAUTH_GITHUB_CLIENT_SECRET"),
        get("VITRAL_OAUTH_GITHUB_REDIRECT_URI"),
        &[
            (get("VITRAL_OAUTH_GITHUB_AUTHORIZE_URL"), GITHUB_AUTHORIZE),
            (get("VITRAL_OAUTH_GITHUB_TOKEN_URL"), GITHUB_TOKEN),
            (get("VITRAL_OAUTH_GITHUB_USER_URL"), GITHUB_USER),
            (get("VITRAL_OAUTH_GITHUB_EMAILS_URL"), GITHUB_EMAILS),
        ],
        Provider::Github,
    )
}

fn claude_slot(get: Lookup<'_>) -> Slot {
    slot_from(
        get("VITRAL_OAUTH_CLAUDE_CLIENT_ID"),
        get("VITRAL_OAUTH_CLAUDE_CLIENT_SECRET"),
        get("VITRAL_OAUTH_CLAUDE_REDIRECT_URI"),
        &[
            (get("VITRAL_OAUTH_CLAUDE_AUTHORIZE_URL"), CLAUDE_AUTHORIZE),
            (get("VITRAL_OAUTH_CLAUDE_TOKEN_URL"), CLAUDE_TOKEN),
            (get("VITRAL_OAUTH_CLAUDE_JWKS_URL"), CLAUDE_JWKS),
        ],
        Provider::Claude,
    )
}

/// `NotUnicode` counts as a present but invalid value: the provider stays closed.
fn env_string(name: &str) -> Option<String> {
    match std::env::var(name) {
        Ok(value) => Some(value),
        Err(std::env::VarError::NotPresent) => None,
        Err(std::env::VarError::NotUnicode(_)) => Some(String::new()),
    }
}

fn slot_from(
    client_id: Option<String>,
    client_secret: Option<String>,
    redirect_uri: Option<String>,
    overrides: &[(Option<String>, &str)],
    provider: Provider,
) -> Slot {
    let any = client_id.is_some()
        || client_secret.is_some()
        || redirect_uri.is_some()
        || overrides.iter().any(|(value, _)| value.is_some());
    if !any {
        return Slot::Off;
    }
    let (Some(client_id), Some(client_secret), Some(redirect_uri)) = (client_id, client_secret, redirect_uri) else {
        return Slot::Closed;
    };
    if !credential_ok(&client_id) || !credential_ok(&client_secret) || !oauth_url_ok(&redirect_uri) {
        return Slot::Closed;
    }
    let mut urls = Vec::with_capacity(overrides.len());
    for (value, default) in overrides {
        match value {
            None => urls.push((*default).to_string()),
            Some(value) if oauth_url_ok(value) => urls.push(value.clone()),
            Some(_) => return Slot::Closed,
        }
    }
    let cfg = match provider {
        Provider::Google | Provider::Claude => ProviderCfg {
            client_id,
            client_secret,
            redirect_uri,
            authorize_url: urls[0].clone(),
            token_url: urls[1].clone(),
            jwks_url: urls[2].clone(),
            user_url: String::new(),
            emails_url: String::new(),
        },
        Provider::Github => ProviderCfg {
            client_id,
            client_secret,
            redirect_uri,
            authorize_url: urls[0].clone(),
            token_url: urls[1].clone(),
            jwks_url: String::new(),
            user_url: urls[2].clone(),
            emails_url: urls[3].clone(),
        },
    };
    Slot::Ready(cfg)
}

fn credential_ok(value: &str) -> bool {
    !value.is_empty() && value.len() <= 512 && !value.chars().any(|ch| ch.is_whitespace() || ch.is_control())
}

fn oauth_url_ok(url: &str) -> bool {
    if url.is_empty() || url.len() > 2048 || url.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return false;
    }
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    if !parsed.username().is_empty() || parsed.password().is_some() || parsed.fragment().is_some() {
        return false;
    }
    match parsed.scheme() {
        "https" => parsed.host_str().is_some(),
        "http" => matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")),
        _ => false,
    }
}



struct CallbackIn {
    code: String,
    state: String,
    verifier: String,
    nonce: String,
    /// `iss` of the provider's redirect. Only Claude reads it: for the others any value is ignored.
    iss: Option<String>,
}

struct Profile {
    account_id: String,
    email: Option<String>,
    email_verified: bool,
    name: Option<String>,
}

#[derive(Debug)]
enum ExchangeFail {
    Provider,
    Nonce,
}

enum RequestFate {
    Ready,
    Missing,
    Expired,
    Pkce,
    Nonce,
}

#[derive(sqlx::FromRow)]
struct RequestRow {
    verifier_hash: String,
    nonce_hash: String,
    expired: bool,
}

#[derive(Clone)]
struct GhEmail {
    email: String,
    primary: bool,
    verified: bool,
}

struct CreateHook {
    engine: Arc<Engine>,
    provider: Provider,
    account_id: String,
    email: String,
    name: Option<String>,
    device: Device,
    issued: Mutex<Option<crate::auth_totp::SignInReady>>,
}

pub async fn google_start(
    State(engine): State<Arc<Engine>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    start(Provider::Google, engine, peer, request).await
}

pub async fn google_callback(
    State(engine): State<Arc<Engine>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    callback(Provider::Google, engine, peer, request).await
}

pub async fn github_start(
    State(engine): State<Arc<Engine>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    start(Provider::Github, engine, peer, request).await
}

pub async fn github_callback(
    State(engine): State<Arc<Engine>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    callback(Provider::Github, engine, peer, request).await
}

pub async fn claude_start(
    State(engine): State<Arc<Engine>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    start(Provider::Claude, engine, peer, request).await
}

pub async fn claude_callback(
    State(engine): State<Arc<Engine>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    callback(Provider::Claude, engine, peer, request).await
}

/// Deletes requests whose `expires_at` has passed. Repeats while a batch deletes
/// [`SWEEP_BATCH`] rows, up to [`SWEEP_MAX_BATCHES`] batches.
pub async fn sweep(pool: &sqlx::PgPool) -> Result<(), String> {
    let mut total = 0u64;
    let mut full = 0i64;
    for _ in 0..SWEEP_MAX_BATCHES {
        let done = sqlx::query(SWEEP_SQL)
            .bind(SWEEP_BATCH)
            .execute(pool)
            .await
            .map_err(|_| "database error".to_string())?
            .rows_affected();
        total += done;
        if done < SWEEP_BATCH as u64 {
            break;
        }
        full += 1;
    }
    if full == SWEEP_MAX_BATCHES {
        eprintln!("oauth request sweep: {total} rows (pass cap reached; the rest continues next pass)");
    } else if total > 0 {
        eprintln!("oauth request sweep: {total} rows");
    }
    Ok(())
}

async fn start(provider: Provider, engine: Arc<Engine>, peer: SocketAddr, request: Request) -> Response {
    let (origin, headers, value) = match read_json(&engine, request).await {
        Ok(read) => read,
        Err(response) => return *response,
    };
    if !value.is_object() {
        return finish(origin.as_deref(), error(StatusCode::BAD_REQUEST, "invalid json"));
    }
    let cfg = match require_open(&engine, provider) {
        Ok(cfg) => cfg,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    let ip = client_ip(&engine, peer.ip(), &headers);
    if let Err(response) = take_ip(&engine, Scope::OauthStart, &ip).await {
        return finish(origin.as_deref(), *response);
    }
    let state = random_token();
    let nonce = random_token();
    let verifier = random_token();
    if let Err(response) = insert_request(
        engine.pool(),
        provider,
        &auth_session::token_hash(&state),
        &auth_session::token_hash(&verifier),
        &auth_session::token_hash(&nonce),
    )
    .await
    {
        return finish(origin.as_deref(), *response);
    }
    let authorization_url = authorization_url(&cfg, provider, &state, &nonce, &verifier);
    finish(
        origin.as_deref(),
        json_ok(json!({
            "authorizationUrl": authorization_url,
            "state": state,
            "nonce": nonce,
            "codeVerifier": verifier,
        })),
    )
}

async fn callback(provider: Provider, engine: Arc<Engine>, peer: SocketAddr, request: Request) -> Response {
    let (origin, headers, value) = match read_json(&engine, request).await {
        Ok(read) => read,
        Err(response) => return *response,
    };
    if !value.is_object() {
        return finish(origin.as_deref(), error(StatusCode::BAD_REQUEST, "invalid json"));
    }
    let cfg = match require_open(&engine, provider) {
        Ok(cfg) => cfg,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    let Some(fields) = callback_fields(&value) else {
        return finish(origin.as_deref(), error(StatusCode::BAD_REQUEST, "invalid json"));
    };
    let ip = client_ip(&engine, peer.ip(), &headers);
    if let Err(response) = take_ip(&engine, Scope::Oauth, &ip).await {
        return finish(origin.as_deref(), *response);
    }
    let fate = match consume_request(
        engine.pool(),
        provider,
        &auth_session::token_hash(&fields.state),
        &auth_session::token_hash(&fields.verifier),
        &auth_session::token_hash(&fields.nonce),
    )
    .await
    {
        Ok(fate) => fate,
        Err(()) => {
            log_db();
            return finish(origin.as_deref(), error(StatusCode::INTERNAL_SERVER_ERROR, "internal error"));
        }
    };
    if !matches!(fate, RequestFate::Ready) {
        return finish(origin.as_deref(), fate_error(fate));
    }
    // After `state` and before the exchange: a code from another issuer never reaches the token
    // endpoint. A missing `iss` is a mismatch.
    if provider == Provider::Claude && fields.iss.as_deref() != Some(CLAUDE_ISS) {
        return finish(origin.as_deref(), error(StatusCode::BAD_REQUEST, MSG_ISSUER));
    }
    let profile = match exchange(&cfg, provider, &fields).await {
        Ok(profile) => profile,
        Err(ExchangeFail::Nonce) => {
            return finish(origin.as_deref(), error(StatusCode::BAD_REQUEST, MSG_NONCE));
        }
        Err(ExchangeFail::Provider) => {
            return finish(origin.as_deref(), error(StatusCode::BAD_REQUEST, MSG_PROVIDER));
        }
    };
    finish(origin.as_deref(), complete(engine, provider, profile, &ip, Device::from_headers(&headers)).await)
}

fn fate_error(fate: RequestFate) -> Response {
    let message = match fate {
        RequestFate::Missing => MSG_STATE,
        RequestFate::Expired => MSG_EXPIRED,
        RequestFate::Pkce => MSG_PKCE,
        RequestFate::Nonce => MSG_NONCE,
        RequestFate::Ready => MSG_STATE,
    };
    error(StatusCode::BAD_REQUEST, message)
}

async fn complete(engine: Arc<Engine>, provider: Provider, profile: Profile, ip: &str, device: Device) -> Response {
    let raw = profile.email.clone();
    let email = raw.as_deref().filter(|_| profile.email_verified).and_then(|value| verified_email(provider, value));
    let name = profile_name(profile.name);
    let signed = match email {
        Some(email) => sign_in_verified(&engine, provider, &profile.account_id, &email, name, device).await.map(Some),
        None if provider == Provider::Claude => sign_in_linked(&engine, provider, &profile.account_id, name, device).await,
        None => Ok(None),
    };
    match signed {
        Ok(Some(body)) => {
            refund_ip(&engine, ip).await;
            json_ok(body)
        }
        Ok(None) => reject_unverified(&engine, raw.as_deref()).await,
        Err(response) => *response,
    }
}

/// The address to look up, or `None` when it is not usable. Claude asks to compare addresses folding
/// only A-Z: one that Unicode lowercasing changes further (the Kelvin sign U+212A becomes `k`) could
/// match the account of someone else, so it counts as unverified.
fn verified_email(provider: Provider, raw: &str) -> Option<String> {
    if provider == Provider::Claude && raw.to_lowercase() != raw.to_ascii_lowercase() {
        return None;
    }
    normalize_email(raw).ok()
}

async fn reject_unverified(engine: &Engine, raw_email: Option<&str>) -> Response {
    if let Some(raw) = raw_email.map(str::trim).filter(|value| !value.is_empty()) {
        let subject = auth_session::token_hash(&raw.to_lowercase());
        if let Err(response) = take_account(engine, &subject).await {
            return *response;
        }
    }
    let _ = audit(engine.pool(), Event::SignInFailure, None, None).await;
    error(StatusCode::BAD_REQUEST, MSG_UNVERIFIED)
}

async fn sign_in_verified(
    engine: &Arc<Engine>,
    provider: Provider,
    account_id: &str,
    email: &str,
    name: Option<String>,
    device: Device,
) -> Result<Value, Box<Response>> {
    let account_user = find_account(engine.pool(), provider, account_id).await.map_err(|_| {
        log_db();
        Box::new(error(StatusCode::INTERNAL_SERVER_ERROR, "internal error"))
    })?;
    let email_user = find_email(engine.pool(), email).await.map_err(|_| {
        log_db();
        Box::new(error(StatusCode::INTERNAL_SERVER_ERROR, "internal error"))
    })?;
    let subject = account_subject(account_user.as_deref(), email_user.as_deref(), email);
    take_account(engine, &subject).await?;
    let body = if account_user.is_none() && email_user.is_none() {
        let callback = require_create_user(engine)?;
        create_user(engine, provider, account_id, email, name, device, &callback).await?
    } else {
        existing_user(engine, provider, account_id, Some(email), name, device).await?
    };
    refund_account(engine, &subject).await;
    Ok(body)
}

/// Sign-in by the provider account alone, when it is already linked: the email is not looked up,
/// linked, stored or put in the access token. `None` if the account is not linked to anyone.
async fn sign_in_linked(
    engine: &Engine,
    provider: Provider,
    account_id: &str,
    name: Option<String>,
    device: Device,
) -> Result<Option<Value>, Box<Response>> {
    let user = find_account(engine.pool(), provider, account_id).await.map_err(|_| internal_response())?;
    let Some(user) = user else {
        return Ok(None);
    };
    let subject = account_subject(Some(&user), None, &account_lock_key(provider.as_str(), account_id));
    take_account(engine, &subject).await?;
    let body = existing_user(engine, provider, account_id, None, name, device).await?;
    refund_account(engine, &subject).await;
    Ok(Some(body))
}

async fn create_user(
    engine: &Arc<Engine>,
    provider: Provider,
    account_id: &str,
    email: &str,
    name: Option<String>,
    device: Device,
    callback: &str,
) -> Result<Value, Box<Response>> {
    let hook = CreateHook {
        engine: Arc::clone(engine),
        provider,
        account_id: account_id.to_string(),
        email: email.to_string(),
        name,
        device,
        issued: Mutex::new(None),
    };
    let args = json!({ "email": email });
    let ran = engine.commit_auth_mutation(callback, &args, &hook).await;
    match ran {
        Ok(_) => {
            let issued = hook.issued.lock().unwrap_or_else(|err| err.into_inner()).take();
            let Some(issued) = issued else {
                eprintln!("vitral: oauth: sign-up did not return a token");
                return Err(Box::new(error(StatusCode::INTERNAL_SERVER_ERROR, "internal error")));
            };
            Ok(crate::auth_totp::committed_body(issued))
        }
        Err(err) => Err(Box::new(mutation_error(err))),
    }
}

/// `email` is the verified address, or `None` to sign in by the linked account alone.
async fn existing_user(
    engine: &Engine,
    provider: Provider,
    account_id: &str,
    email: Option<&str>,
    name: Option<String>,
    device: Device,
) -> Result<Value, Box<Response>> {
    let mut tx = engine.pool().begin().await.map_err(|_| internal_response())?;
    lock_pair(&mut tx, provider, account_id, email).await.map_err(|_| internal_response())?;
    let account_user = find_account(&mut *tx, provider, account_id).await.map_err(|_| internal_response())?;
    let email_user = match email {
        Some(email) => find_email(&mut *tx, email).await.map_err(|_| internal_response())?,
        None => None,
    };
    let (user_id, link, include_email) = match (account_user, email_user) {
        (Some(account_user), Some(email_user)) if account_user != email_user => {
            let _ = tx.rollback().await;
            let _ = audit(engine.pool(), Event::SignInFailure, Some(&account_user), None).await;
            return Err(Box::new(error(StatusCode::CONFLICT, MSG_LINKED)));
        }
        (None, None) => {
            let _ = tx.rollback().await;
            let _ = audit(engine.pool(), Event::SignInFailure, None, None).await;
            return Err(Box::new(match email {
                Some(_) => error(StatusCode::CONFLICT, MSG_BIND),
                // Unlinked since the first lookup: what is left is an unverified email.
                None => error(StatusCode::BAD_REQUEST, MSG_UNVERIFIED),
            }));
        }
        // The account already exists: sign in; do not link it again or create the email.
        (Some(user_id), email_user) => (user_id, false, email_user.is_some()),
        (None, Some(user_id)) => (user_id, true, true),
    };
    if auth_session::user_disabled(&mut *tx, &user_id).await.map_err(|_| internal_response())? {
        let _ = tx.rollback().await;
        let _ = audit(engine.pool(), Event::SignInFailure, Some(&user_id), None).await;
        return Err(Box::new(error(StatusCode::UNAUTHORIZED, "NOT_LOGGED_IN")));
    }
    let mut notice = None;
    if link {
        insert_account(&mut tx, provider, account_id, &user_id).await.map_err(hook_response)?;
        let factor = json!({ "provider": provider.as_str() });
        auth_audit::append(&mut *tx, Event::FactorAdd, Some(&user_id), None, &factor)
            .await
            .map_err(|_| internal_response())?;
        let linked = match provider {
            Provider::Google => Notice::GoogleLinked,
            Provider::Github => Notice::GithubLinked,
            Provider::Claude => Notice::ClaudeLinked,
        };
        notice = Some(auth_notice::queue(engine, &mut tx, &user_id, linked).await);
    }
    let profile = access_profile(email.filter(|_| include_email), &name);
    let ready = crate::auth_totp::finish_sign_in(engine, &mut tx, &user_id, provider.as_str(), &profile, device)
        .await
        .map_err(|err| hook_response(gate_hook(err)))?;
    tx.commit().await.map_err(|_| internal_response())?;
    if let Some(notice) = notice {
        notice.committed();
    }
    Ok(crate::auth_totp::committed_body(ready))
}

impl AttemptHook for CreateHook {
    fn prepare<'a>(
        &'a self,
        tx: &'a mut sqlx::Transaction<'static, sqlx::Postgres>,
        _session: &'a mut crate::db::Session,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<(), HookErr>> + Send + 'a>> {
        Box::pin(async move {
            lock_pair(tx, self.provider, &self.account_id, Some(&self.email)).await.map_err(|_| db_internal())?;
            let account_user = find_account(&mut **tx, self.provider, &self.account_id).await.map_err(db_hook)?;
            let email_user = find_email(&mut **tx, &self.email).await.map_err(db_hook)?;
            match (account_user, email_user) {
                (Some(left), Some(right)) if left != right => Err(HookErr::Conflict(MSG_LINKED.into())),
                (_, Some(_)) => Err(HookErr::Conflict(MSG_TAKEN.into())),
                (Some(_), None) => Err(HookErr::Conflict(MSG_LINKED.into())),
                (None, None) => Ok(()),
            }
        })
    }

    fn finish<'a>(
        &'a self,
        tx: &'a mut sqlx::Transaction<'static, sqlx::Postgres>,
        _session: &'a mut crate::db::Session,
        result: &'a Value,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<(), HookErr>> + Send + 'a>> {
        Box::pin(async move {
            let Some(user_id) = result.as_str().filter(|id| valid_user_id(id)) else {
                return Err(HookErr::Caller("createUser did not return an id".into()));
            };
            insert_email(tx, &self.email, user_id).await?;
            insert_account(tx, self.provider, &self.account_id, user_id).await?;
            let factor = json!({ "provider": self.provider.as_str() });
            auth_audit::append(&mut **tx, Event::FactorAdd, Some(user_id), None, &factor)
                .await
                .map_err(|_| db_internal())?;
            let profile = access_profile(Some(&self.email), &self.name);
            let ready = crate::auth_totp::finish_sign_in(
                &self.engine,
                tx,
                user_id,
                self.provider.as_str(),
                &profile,
                self.device,
            )
            .await
            .map_err(gate_hook)?;
            *self.issued.lock().unwrap_or_else(|err| err.into_inner()) = Some(ready);
            Ok(())
        })
    }
}

async fn exchange(cfg: &ProviderCfg, provider: Provider, fields: &CallbackIn) -> Result<Profile, ExchangeFail> {
    let client = reqwest::Client::builder()
        .timeout(PROVIDER_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| ExchangeFail::Provider)?;
    let token = post_token(&client, cfg, &fields.code, &fields.verifier).await?;
    match provider {
        Provider::Google => oidc_profile(&client, cfg, token, &fields.nonce, &GOOGLE_RULES).await,
        Provider::Claude => oidc_profile(&client, cfg, token, &fields.nonce, &CLAUDE_RULES).await,
        Provider::Github => github_profile(&client, cfg, token).await,
    }
}

async fn post_token(client: &reqwest::Client, cfg: &ProviderCfg, code: &str, verifier: &str) -> Result<Value, ExchangeFail> {
    let secret = cfg.client_secret.clone();
    let body = form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "authorization_code")
        .append_pair("code", code)
        .append_pair("redirect_uri", &cfg.redirect_uri)
        .append_pair("client_id", &cfg.client_id)
        .append_pair("client_secret", &secret)
        .append_pair("code_verifier", verifier)
        .finish();
    drop(secret);
    let response = client
        .post(&cfg.token_url)
        .header(header::USER_AGENT, USER_AGENT)
        .header(header::ACCEPT, "application/json")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .map_err(|_| ExchangeFail::Provider)?;
    let value = read_provider_json(response).await?;
    if value.get("error").is_some() {
        return Err(ExchangeFail::Provider);
    }
    Ok(value)
}

async fn oidc_profile(
    client: &reqwest::Client,
    cfg: &ProviderCfg,
    token: Value,
    nonce: &str,
    rules: &OidcRules,
) -> Result<Profile, ExchangeFail> {
    let id_token = token
        .get("id_token")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && value.len() <= MAX_ID_TOKEN)
        .ok_or(ExchangeFail::Provider)?
        .to_string();
    drop(token);
    let jwks = fetch_jwks(client, &cfg.jwks_url).await?;
    verify_id_token(&id_token, &jwks, &cfg.client_id, nonce, rules)
}

async fn github_profile(client: &reqwest::Client, cfg: &ProviderCfg, token: Value) -> Result<Profile, ExchangeFail> {
    let access = token
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|value| bearer_ok(value))
        .ok_or(ExchangeFail::Provider)?
        .to_string();
    drop(token);
    let user = get_bearer(client, &cfg.user_url, &access).await?;
    let emails = get_bearer(client, &cfg.emails_url, &access).await?;
    drop(access);
    let account_id = json_account_id(user.get("id")).ok_or(ExchangeFail::Provider)?;
    let name = user.get("name").and_then(Value::as_str).map(str::to_string);
    let list = parse_gh_emails(&emails)?;
    let (email, email_verified) = match pick_github_email(&list) {
        Some((email, verified)) => (Some(email), verified),
        None => (None, false),
    };
    Ok(Profile { account_id, email, email_verified, name })
}

async fn get_bearer(client: &reqwest::Client, url: &str, access: &str) -> Result<Value, ExchangeFail> {
    let response = client
        .get(url)
        .header(header::USER_AGENT, USER_AGENT)
        .header(header::ACCEPT, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {access}"))
        .send()
        .await
        .map_err(|_| ExchangeFail::Provider)?;
    read_provider_json(response).await
}

async fn fetch_jwks(client: &reqwest::Client, url: &str) -> Result<Vec<u8>, ExchangeFail> {
    let response = client
        .get(url)
        .header(header::USER_AGENT, USER_AGENT)
        .header(header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|_| {
            eprintln!("vitral: oauth: could not read the jwks");
            ExchangeFail::Provider
        })?;
    if !response.status().is_success() {
        eprintln!("vitral: oauth: could not read the jwks");
        return Err(ExchangeFail::Provider);
    }
    read_capped(response, MAX_JWKS_BODY).await
}

async fn read_provider_json(response: reqwest::Response) -> Result<Value, ExchangeFail> {
    if !response.status().is_success() {
        eprintln!("vitral: oauth: the provider responded {}", response.status().as_u16());
        return Err(ExchangeFail::Provider);
    }
    let bytes = read_capped(response, MAX_PROVIDER_BODY).await?;
    serde_json::from_slice(&bytes).map_err(|_| ExchangeFail::Provider)
}

async fn read_capped(response: reqwest::Response, cap: usize) -> Result<Vec<u8>, ExchangeFail> {
    if response.content_length().is_some_and(|len| len > cap as u64) {
        eprintln!("vitral: oauth: provider response too large");
        return Err(ExchangeFail::Provider);
    }
    let bytes = response.bytes().await.map_err(|_| ExchangeFail::Provider)?;
    if bytes.len() > cap {
        eprintln!("vitral: oauth: provider response too large");
        return Err(ExchangeFail::Provider);
    }
    Ok(bytes.to_vec())
}

fn verify_id_token(
    token: &str,
    jwks_body: &[u8],
    client_id: &str,
    nonce: &str,
    rules: &OidcRules,
) -> Result<Profile, ExchangeFail> {
    if token.len() > MAX_ID_TOKEN || crate::auth::has_crit(token) {
        return Err(ExchangeFail::Provider);
    }
    let header = decode_header(token).map_err(|_| ExchangeFail::Provider)?;
    let set: JwkSet = serde_json::from_slice(jwks_body).map_err(|_| ExchangeFail::Provider)?;
    let jwk = signing_jwk(&set, header.kid.as_deref()).ok_or(ExchangeFail::Provider)?;
    let alg = crate::auth::algorithm_for(&jwk, header.alg).ok_or(ExchangeFail::Provider)?;
    if rules.algs.is_some_and(|algs| !algs.contains(&alg)) {
        return Err(ExchangeFail::Provider);
    }
    let key = DecodingKey::from_jwk(&jwk).map_err(|_| ExchangeFail::Provider)?;
    let mut validation = Validation::new(alg);
    validation.leeway = LEEWAY_SECS;
    validation.validate_nbf = true;
    validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
    validation.set_issuer(&[rules.issuer]);
    validation.set_audience(&[client_id]);
    let data = decode::<Map<String, Value>>(token, &key, &validation).map_err(|_| ExchangeFail::Provider)?;
    let token_nonce = data.claims.get("nonce").and_then(Value::as_str).unwrap_or("");
    if !ct_str(token_nonce, nonce) {
        return Err(ExchangeFail::Nonce);
    }
    profile_from_claims(&data.claims)
}

fn profile_from_claims(claims: &Map<String, Value>) -> Result<Profile, ExchangeFail> {
    let Some(account_id) = claims.get("sub").and_then(Value::as_str).filter(|id| account_id_ok(id)) else {
        return Err(ExchangeFail::Provider);
    };
    let email = claims.get("email").and_then(Value::as_str).map(str::to_string);
    let email_verified = claims.get("email_verified") == Some(&Value::Bool(true));
    let name = claims.get("name").and_then(Value::as_str).map(str::to_string);
    Ok(Profile { account_id: account_id.to_string(), email, email_verified, name })
}

fn signing_jwk(set: &JwkSet, kid: Option<&str>) -> Option<Jwk> {
    let signing: Vec<&Jwk> = set
        .keys
        .iter()
        .filter(|key| !matches!(key.common.public_key_use, Some(PublicKeyUse::Encryption)))
        .filter(|key| {
            key.common.key_operations.as_ref().is_none_or(|ops| ops.iter().any(|op| matches!(op, KeyOperations::Verify)))
        })
        .collect();
    match kid {
        Some(kid) => signing.into_iter().find(|key| key.common.key_id.as_deref() == Some(kid)).cloned(),
        None if signing.len() == 1 => signing.first().map(|key| (*key).clone()),
        None => None,
    }
}

fn parse_gh_emails(value: &Value) -> Result<Vec<GhEmail>, ExchangeFail> {
    let Some(items) = value.as_array() else {
        return Err(ExchangeFail::Provider);
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(obj) = item.as_object() else {
            return Err(ExchangeFail::Provider);
        };
        out.push(GhEmail {
            email: obj.get("email").and_then(Value::as_str).unwrap_or("").to_string(),
            primary: obj.get("primary") == Some(&Value::Bool(true)),
            verified: obj.get("verified") == Some(&Value::Bool(true)),
        });
    }
    Ok(out)
}

fn pick_github_email(emails: &[GhEmail]) -> Option<(String, bool)> {
    if let Some(primary) = emails.iter().find(|item| item.primary) {
        let email = primary.email.trim();
        if email.is_empty() {
            return None;
        }
        return Some((primary.email.clone(), primary.verified));
    }
    emails.iter().find(|item| item.verified && !item.email.trim().is_empty()).map(|item| (item.email.clone(), true))
}

fn json_account_id(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Number(number) => number.as_u64().filter(|id| *id > 0).map(|id| id.to_string()),
        Value::String(text) if account_id_ok(text) && text.bytes().all(|byte| byte.is_ascii_digit()) => Some(text.clone()),
        _ => None,
    }
}

fn bearer_ok(token: &str) -> bool {
    (1..=4096).contains(&token.len()) && token.bytes().all(|byte| byte.is_ascii_graphic())
}

pub(crate) fn account_id_ok(value: &str) -> bool {
    (1..=256).contains(&value.len()) && !value.chars().any(|ch| ch.is_whitespace() || ch.is_control())
}

async fn consume_request(
    pool: &sqlx::PgPool,
    provider: Provider,
    state_hash: &str,
    verifier_hash: &str,
    nonce_hash: &str,
) -> Result<RequestFate, ()> {
    let mut tx = pool.begin().await.map_err(|_| ())?;
    let row: Option<RequestRow> = sqlx::query_as(
        "SELECT verifier_hash, nonce_hash, (expires_at <= now()) AS expired \
         FROM auth_oauth_requests WHERE state_hash = $1 AND provider = $2 FOR UPDATE",
    )
    .bind(state_hash)
    .bind(provider.as_str())
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| ())?;
    let Some(row) = row else {
        let _ = tx.rollback().await;
        return Ok(RequestFate::Missing);
    };
    if row.expired {
        delete_request(&mut tx, state_hash).await?;
        tx.commit().await.map_err(|_| ())?;
        return Ok(RequestFate::Expired);
    }
    if !ct_str(&row.verifier_hash, verifier_hash) {
        let _ = tx.rollback().await;
        return Ok(RequestFate::Pkce);
    }
    if !ct_str(&row.nonce_hash, nonce_hash) {
        let _ = tx.rollback().await;
        return Ok(RequestFate::Nonce);
    }
    delete_request(&mut tx, state_hash).await?;
    tx.commit().await.map_err(|_| ())?;
    Ok(RequestFate::Ready)
}

async fn delete_request(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, state_hash: &str) -> Result<(), ()> {
    let deleted = sqlx::query("DELETE FROM auth_oauth_requests WHERE state_hash = $1")
        .bind(state_hash)
        .execute(&mut **tx)
        .await
        .map_err(|_| ())?
        .rows_affected();
    if deleted == 1 { Ok(()) } else { Err(()) }
}

async fn insert_request(
    pool: &sqlx::PgPool,
    provider: Provider,
    state_hash: &str,
    verifier_hash: &str,
    nonce_hash: &str,
) -> Result<(), Box<Response>> {
    let inserted = sqlx::query(INSERT_REQUEST_SQL)
        .bind(state_hash)
        .bind(provider.as_str())
        .bind(verifier_hash)
        .bind(nonce_hash)
        .bind(REQUEST_TTL_MINUTES)
        .execute(pool)
        .await;
    match inserted {
        Ok(_) => Ok(()),
        Err(err) if unique_violation(&err) => Err(Box::new(error(StatusCode::CONFLICT, MSG_DUP_STATE))),
        Err(_) => Err(internal_response()),
    }
}

async fn find_account<'e, E>(executor: E, provider: Provider, account_id: &str) -> Result<Option<String>, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    sqlx::query_scalar("SELECT user_id FROM auth_accounts WHERE provider = $1 AND provider_account_id = $2")
        .bind(provider.as_str())
        .bind(account_id)
        .fetch_optional(executor)
        .await
}

async fn find_email<'e, E>(executor: E, email: &str) -> Result<Option<String>, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    sqlx::query_scalar("SELECT user_id FROM auth_verified_emails WHERE email = $1")
        .bind(email)
        .fetch_optional(executor)
        .await
}

async fn insert_email(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, email: &str, user_id: &str) -> Result<(), HookErr> {
    sqlx::query(INSERT_EMAIL_SQL)
        .bind(email)
        .bind(user_id)
        .execute(&mut **tx)
        .await
        .map_err(|err| map_insert(err, MSG_TAKEN))?;
    Ok(())
}

async fn insert_account(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    provider: Provider,
    account_id: &str,
    user_id: &str,
) -> Result<(), HookErr> {
    sqlx::query(INSERT_ACCOUNT_SQL)
        .bind(provider.as_str())
        .bind(account_id)
        .bind(user_id)
        .execute(&mut **tx)
        .await
        .map_err(|err| map_insert(err, MSG_LINKED))?;
    Ok(())
}

async fn lock_pair(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    provider: Provider,
    account_id: &str,
    email: Option<&str>,
) -> Result<(), sqlx::Error> {
    let mut keys = vec![account_lock_key(provider.as_str(), account_id)];
    keys.extend(email.map(email_lock_key));
    keys.sort();
    lock_keys(tx, &keys).await
}

/// Lock key for an account. User import uses the same derivation.
pub(crate) fn account_lock_key(provider: &str, account_id: &str) -> String {
    format!("account\n{provider}\n{account_id}")
}

/// Lock key for an email (its SHA-256, not the address).
pub(crate) fn email_lock_key(email: &str) -> String {
    format!("email\n{}", auth_session::token_hash(email))
}

/// Takes `7243008` on each key, in the given order. The caller sorts them.
pub(crate) async fn lock_keys(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    keys: &[String],
) -> Result<(), sqlx::Error> {
    for key in keys {
        sqlx::query("SELECT pg_advisory_xact_lock($1, $2)")
            .bind(OAUTH_LOCK_CLASS)
            .bind(crate::mutate::tenant_key(key))
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

fn authorization_url(cfg: &ProviderCfg, provider: Provider, state: &str, nonce: &str, verifier: &str) -> String {
    let challenge = code_challenge_s256(verifier);
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("response_type", "code")
        .append_pair("client_id", &cfg.client_id)
        .append_pair("redirect_uri", &cfg.redirect_uri)
        .append_pair("scope", provider.scope())
        .append_pair("state", state)
        .append_pair("nonce", nonce)
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256")
        .finish();
    let joiner = if cfg.authorize_url.contains('?') { '&' } else { '?' };
    format!("{}{joiner}{query}", cfg.authorize_url)
}

fn code_challenge_s256(verifier: &str) -> String {
    use sha2::{Digest, Sha256};
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn random_token() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn callback_fields(value: &Value) -> Option<CallbackIn> {
    let code = value.get("code")?.as_str()?;
    let state = value.get("state")?.as_str()?;
    let verifier = value.get("codeVerifier")?.as_str()?;
    let nonce = value.get("nonce")?.as_str()?;
    if !opaque_ok(code, 2048) || !opaque_ok(state, 256) || !opaque_ok(verifier, 256) || !opaque_ok(nonce, 256) {
        return None;
    }
    Some(CallbackIn {
        code: code.to_string(),
        state: state.to_string(),
        verifier: verifier.to_string(),
        nonce: nonce.to_string(),
        iss: value.get("iss").and_then(Value::as_str).map(str::to_string),
    })
}

fn opaque_ok(value: &str, max: usize) -> bool {
    (1..=max).contains(&value.len()) && !value.chars().any(|ch| ch.is_whitespace() || ch.is_control())
}

fn profile_name(raw: Option<String>) -> Option<String> {
    let name = raw?;
    if name.is_empty() || name.len() > 128 || name.chars().any(|ch| ch.is_control()) {
        None
    } else {
        Some(name)
    }
}

fn access_profile(email: Option<&str>, name: &Option<String>) -> Map<String, Value> {
    let mut profile = Map::new();
    if let Some(email) = email {
        profile.insert("email".into(), Value::String(email.to_string()));
    }
    if let Some(name) = name {
        profile.insert("name".into(), Value::String(name.clone()));
    }
    profile
}

/// Subject of the account limit: the user, or the hash of `fallback` when there is none.
fn account_subject(account_user: Option<&str>, email_user: Option<&str>, fallback: &str) -> String {
    if let Some(id) = account_user.filter(|id| subject_ok(id)) {
        return id.to_string();
    }
    if let Some(id) = email_user.filter(|id| subject_ok(id)) {
        return id.to_string();
    }
    auth_session::token_hash(fallback)
}

fn subject_ok(id: &str) -> bool {
    !id.is_empty() && id.len() <= 256 && !id.chars().any(|ch| ch.is_whitespace() || ch.is_control() || ch == '@')
}

fn require_open(engine: &Engine, provider: Provider) -> Result<ProviderCfg, Box<Response>> {
    if !engine.auth().native_active() {
        return Err(Box::new(error(StatusCode::BAD_REQUEST, "native auth is off")));
    }
    if !engine.auth().has_method(provider.as_str()) {
        return Err(Box::new(error(StatusCode::BAD_REQUEST, "method unavailable")));
    }
    match engine.oauth().ready(provider) {
        Some(cfg) => Ok(cfg.clone()),
        None => Err(Box::new(error(StatusCode::BAD_REQUEST, "oauth is not configured"))),
    }
}

fn require_create_user(engine: &Engine) -> Result<String, Box<Response>> {
    let Some(name) = engine.auth().create_user_callback() else {
        return Err(Box::new(error(StatusCode::BAD_REQUEST, "createUser is required")));
    };
    let func = engine.registered_func(name).map_err(|_| {
        eprintln!("vitral: oauth: registry lock poisoned");
        Box::new(error(StatusCode::INTERNAL_SERVER_ERROR, "internal error"))
    })?;
    let Some(func) = func else {
        return Err(Box::new(error(StatusCode::BAD_REQUEST, "createUser is required")));
    };
    if func.internal && func.kind == Kind::Mutation && !func.http {
        Ok(name.to_string())
    } else {
        Err(Box::new(error(StatusCode::BAD_REQUEST, "createUser must be an internalMutation")))
    }
}

async fn read_json(engine: &Engine, request: Request) -> Result<(Option<String>, HeaderMap, Value), Box<Response>> {
    let (parts, body) = request.into_parts();
    let origin = allowed_origin(engine, &parts.headers)?;
    let value = json_body(body).await.map_err(|response| Box::new(finish(origin.as_deref(), *response)))?;
    Ok((origin, parts.headers, value))
}

fn client_ip(engine: &Engine, peer: std::net::IpAddr, headers: &HeaderMap) -> String {
    auth_limits::client_ip_from_headers(peer, engine.auth_proxy(), headers).to_string()
}

async fn take_ip(engine: &Engine, scope: Scope, ip: &str) -> Result<(), Box<Response>> {
    match auth_limits::consume(engine.pool(), scope, SubjectKind::Ip, ip).await {
        Ok(Attempt::Allowed { .. }) => Ok(()),
        Ok(Attempt::Limited { retry_after_secs, .. }) => Err(Box::new(too_many(retry_after_secs))),
        Err(_) => Err(internal_response()),
    }
}

async fn take_account(engine: &Engine, account: &str) -> Result<(), Box<Response>> {
    match auth_limits::consume(engine.pool(), Scope::Oauth, SubjectKind::Account, account).await {
        Ok(Attempt::Allowed { .. }) => Ok(()),
        Ok(Attempt::Limited { retry_after_secs, .. }) => Err(Box::new(too_many(retry_after_secs))),
        Err(_) => Err(internal_response()),
    }
}

async fn refund_ip(engine: &Engine, ip: &str) {
    if auth_limits::refund(engine.pool(), Scope::Oauth, SubjectKind::Ip, ip).await.is_err() {
        eprintln!("vitral: oauth: could not refund the attempt");
    }
}

async fn refund_account(engine: &Engine, account: &str) {
    if auth_limits::refund(engine.pool(), Scope::Oauth, SubjectKind::Account, account).await.is_err() {
        eprintln!("vitral: oauth: could not refund the attempt");
    }
}

fn too_many(retry_after: i64) -> Response {
    let mut response = error(StatusCode::TOO_MANY_REQUESTS, "too many attempts");
    if let Ok(value) = header::HeaderValue::from_str(&retry_after.max(1).to_string()) {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
}

async fn audit<'e, E>(executor: E, event: Event, user_id: Option<&str>, session_id: Option<&str>) -> Result<(), auth_audit::AuditErr>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    auth_audit::append(executor, event, user_id, session_id, &json!({})).await
}

fn mutation_error(err: CallFail) -> Response {
    match err {
        CallFail::Limited(_) => too_many(1),
        CallFail::Internal(message) => {
            if message.contains('@') {
                eprintln!("vitral: oauth: internal error");
            } else {
                eprintln!("vitral: oauth: {}", crate::envvars::logged(&message));
            }
            error(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
        CallFail::Caller(message) | CallFail::NotRegistered(message) => {
            error(caller_status(&message), &message)
        }
        CallFail::NotLoggedIn => {
            error(caller_status(crate::isolate::NOT_LOGGED_IN), crate::isolate::NOT_LOGGED_IN)
        }
        other => {
            eprintln!("vitral: oauth: {}", other.message());
            error(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
}

fn caller_status(message: &str) -> StatusCode {
    match message {
        MSG_TAKEN | MSG_LINKED | MSG_BIND | "too many sessions" | "too many outstanding refresh tokens"
        | "duplicate session (23505)" | "duplicate refresh (23505)"
        | "duplicate challenge (23505)" => StatusCode::CONFLICT,
        "NOT_LOGGED_IN" => StatusCode::UNAUTHORIZED,
        _ => StatusCode::BAD_REQUEST,
    }
}

fn hook_response(err: HookErr) -> Box<Response> {
    match err {
        HookErr::Caller(message) | HookErr::Conflict(message) => Box::new(error(caller_status(&message), &message)),
        HookErr::Retry | HookErr::Internal(_) => internal_response(),
    }
}

fn gate_hook(err: crate::auth_totp::GateErr) -> HookErr {
    match err {
        crate::auth_totp::GateErr::Session(err) => session_hook(err),
        crate::auth_totp::GateErr::Duplicate => HookErr::Conflict("duplicate challenge (23505)".into()),
        crate::auth_totp::GateErr::Internal => db_internal(),
    }
}

fn session_hook(err: SessionErr) -> HookErr {
    match err {
        SessionErr::TooManySessions
        | SessionErr::TooManyRefresh
        | SessionErr::DuplicateSession
        | SessionErr::DuplicateRefresh => HookErr::Conflict(err.message().into()),
        SessionErr::BadInput => HookErr::Caller("createUser did not return an id".into()),
        _ => db_internal(),
    }
}

fn map_insert(err: sqlx::Error, statement: &'static str) -> HookErr {
    if let Some(message) = unique_message(&err, statement) {
        return HookErr::Conflict(message.to_string());
    }
    if retryable(&err) {
        return HookErr::Retry;
    }
    db_internal()
}

fn unique_message(err: &sqlx::Error, statement: &'static str) -> Option<&'static str> {
    let sqlx::Error::Database(db) = err else {
        return None;
    };
    if db.code().as_deref() != Some("23505") {
        return None;
    }
    Some(match db.constraint() {
        Some("auth_verified_emails_pkey") => MSG_TAKEN,
        Some("auth_accounts_pkey") => MSG_LINKED,
        _ => statement,
    })
}

fn unique_violation(err: &sqlx::Error) -> bool {
    matches!(err, sqlx::Error::Database(db) if db.code().as_deref() == Some("23505"))
}

fn retryable(err: &sqlx::Error) -> bool {
    matches!(err, sqlx::Error::Database(db) if matches!(db.code().as_deref(), Some("40001" | "40P01")))
}

fn db_hook(err: sqlx::Error) -> HookErr {
    if retryable(&err) { HookErr::Retry } else { db_internal() }
}

fn db_internal() -> HookErr {
    log_db();
    HookErr::Internal("auth: database error".into())
}

fn internal_response() -> Box<Response> {
    log_db();
    Box::new(error(StatusCode::INTERNAL_SERVER_ERROR, "internal error"))
}

fn log_db() {
    eprintln!("vitral: oauth: database error");
}

fn normalize_email(raw: &str) -> Result<String, ()> {
    let email = raw.trim().to_lowercase();
    if !(3..=254).contains(&email.len()) || email.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return Err(());
    }
    let Some((local, domain)) = email.split_once('@') else {
        return Err(());
    };
    if local.is_empty()
        || domain.is_empty()
        || email.matches('@').count() != 1
        || domain.starts_with('.')
        || domain.ends_with('.')
        || !domain.contains('.')
    {
        return Err(());
    }
    Ok(email)
}

fn valid_user_id(user: &str) -> bool {
    !user.is_empty() && user.len() <= 256 && !user.chars().any(|ch| ch.is_control() || ch.is_whitespace())
}

fn ct_str(left: &str, right: &str) -> bool {
    left.len() == right.len() && bool::from(left.as_bytes().ct_eq(right.as_bytes()))
}

/// Signs a test `id_token`. The JWKS does not include `d`.
#[doc(hidden)]
pub struct TestSigner {
    encoding: EncodingKey,
    jwks: String,
}

impl TestSigner {
    pub fn generate() -> Self {
        let signing = SigningKey::random(&mut rand::thread_rng());
        let pem = signing.to_pkcs8_pem(LineEnding::LF).expect("test key");
        let encoding = EncodingKey::from_ec_pem(pem.as_bytes()).expect("test key");
        let jwk = ec_public_jwk(&signing).expect("test key");
        assert!(jwk.get("d").is_none(), "the public jwk carries private material");
        let jwks = json!({ "keys": [jwk] }).to_string();
        Self { encoding, jwks }
    }

    pub fn jwks_json(&self) -> &str {
        &self.jwks
    }

    pub fn sign(&self, claims: &impl serde::Serialize) -> Result<String, ()> {
        let mut header = Header::new(Algorithm::ES256);
        header.kid = Some(TEST_KID.to_string());
        encode(&header, claims, &self.encoding).map_err(|_| ())
    }
}

fn ec_public_jwk(signing: &SigningKey) -> Result<Value, ()> {
    let point = signing.verifying_key().to_encoded_point(false);
    let x = point.x().ok_or(())?;
    let y = point.y().ok_or(())?;
    let b64 = |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let jwk = Jwk {
        common: CommonParameters {
            public_key_use: Some(PublicKeyUse::Signature),
            key_operations: None,
            key_algorithm: Some(KeyAlgorithm::ES256),
            key_id: Some(TEST_KID.to_string()),
            x509_url: None,
            x509_chain: None,
            x509_sha1_fingerprint: None,
            x509_sha256_fingerprint: None,
        },
        algorithm: AlgorithmParameters::EllipticCurve(EllipticCurveKeyParameters {
            key_type: EllipticCurveKeyType::EC,
            curve: EllipticCurve::P256,
            x: b64(x),
            y: b64(y),
        }),
    };
    serde_json::to_value(&jwk).map_err(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_cfg(secret: &str) -> ProviderCfg {
        ProviderCfg {
            client_id: "client-test".into(),
            client_secret: secret.into(),
            redirect_uri: "https://app.test/cb".into(),
            authorize_url: GOOGLE_AUTHORIZE.into(),
            token_url: GOOGLE_TOKEN.into(),
            jwks_url: GOOGLE_JWKS.into(),
            user_url: String::new(),
            emails_url: String::new(),
        }
    }

    #[test]
    fn s256_challenge_carries_neither_verifier_nor_secret() {
        let verifier = "test-verifier-43-chars-of-paddingless-okay";
        let challenge = code_challenge_s256(verifier);
        use sha2::Digest as _;
        let digest = sha2::Sha256::digest(verifier.as_bytes());
        let expect = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest);
        assert_eq!(challenge, expect);
        assert_ne!(challenge, verifier);
        let cfg = sample_cfg("SECRET");
        let url = authorization_url(&cfg, Provider::Google, "state-1", "nonce-1", verifier);
        assert!(!url.contains(verifier));
        assert!(!url.contains("SECRET"));
        assert!(!url.contains("code_verifier"));
        let query = url.split_once('?').unwrap().1;
        let pairs: Vec<(String, String)> = form_urlencoded::parse(query.as_bytes()).map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
        let get = |key: &str| pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
        assert_eq!(get("response_type"), Some("code"));
        assert_eq!(get("code_challenge_method"), Some("S256"));
        assert_eq!(get("code_challenge"), Some(challenge.as_str()));
        assert_eq!(get("state"), Some("state-1"));
        assert_eq!(get("nonce"), Some("nonce-1"));
        assert_eq!(get("scope"), Some("openid email profile"));
        assert!(get("code_verifier").is_none());
    }

    #[test]
    fn inserts_do_not_swallow_conflict() {
        for sql in [INSERT_REQUEST_SQL, INSERT_ACCOUNT_SQL, INSERT_EMAIL_SQL, SWEEP_SQL] {
            assert!(!sql.to_ascii_lowercase().contains("do nothing"), "{sql}");
        }
        assert!(INSERT_REQUEST_SQL.contains("interval '1 minute'"));
        assert!(SWEEP_SQL.contains("expires_at <= now()"));
        assert!(SWEEP_SQL.contains("LIMIT"));
        const { assert!(SWEEP_MAX_BATCHES > 1); }
        const { assert!(SWEEP_MAX_BATCHES * SWEEP_BATCH >= 36_000); }
    }

    #[test]
    fn github_email_follows_the_primary() {
        let primary = GhEmail { email: "a@x.test".into(), primary: true, verified: false };
        let other = GhEmail { email: "b@x.test".into(), primary: false, verified: true };
        assert_eq!(pick_github_email(&[primary.clone(), other.clone()]), Some(("a@x.test".into(), false)));
        let loose = GhEmail { email: "c@x.test".into(), primary: false, verified: true };
        assert_eq!(pick_github_email(&[loose]), Some(("c@x.test".into(), true)));
        assert_eq!(pick_github_email(&[]), None);
        let unverified = GhEmail { email: "d@x.test".into(), primary: false, verified: false };
        assert_eq!(pick_github_email(&[unverified]), None);
    }

    #[test]
    fn url_and_config_fail_closed() {
        assert!(oauth_url_ok("https://accounts.google.com/o/oauth2/v2/auth"));
        assert!(oauth_url_ok("http://127.0.0.1/cb"));
        assert!(oauth_url_ok("http://localhost:9/token"));
        assert!(oauth_url_ok("http://[::1]/cb"));
        assert!(!oauth_url_ok("http://evil.example/cb"));
        assert!(!oauth_url_ok("https://user:pass@accounts.google.com/cb"));
        assert!(!oauth_url_ok("https://accounts.google.com/cb#x"));
        assert!(!oauth_url_ok(""));
        assert!(!oauth_url_ok(" https://accounts.google.com"));
        assert!(!credential_ok(""));
        assert!(!credential_ok("with space"));
        let off = slot_from(None, None, None, &[(None, GOOGLE_AUTHORIZE)], Provider::Google);
        assert!(matches!(off, Slot::Off));
        let partial = slot_from(Some("id".into()), None, None, &[(None, GOOGLE_AUTHORIZE)], Provider::Google);
        assert!(matches!(partial, Slot::Closed));
        let bad = slot_from(
            Some("id".into()),
            Some("secret".into()),
            Some("http://evil.example/cb".into()),
            &[(None, GOOGLE_AUTHORIZE), (None, GOOGLE_TOKEN), (None, GOOGLE_JWKS)],
            Provider::Google,
        );
        assert!(matches!(bad, Slot::Closed));
        let ready = slot_from(
            Some("id".into()),
            Some("secret".into()),
            Some("http://127.0.0.1/cb".into()),
            &[(None, GOOGLE_AUTHORIZE), (None, GOOGLE_TOKEN), (None, GOOGLE_JWKS)],
            Provider::Google,
        );
        match ready {
            Slot::Ready(cfg) => {
                assert_eq!(cfg.authorize_url, GOOGLE_AUTHORIZE);
                assert_eq!(cfg.redirect_uri, "http://127.0.0.1/cb");
            }
            Slot::Off | Slot::Closed => panic!("should have been ready"),
        }
        let settings = Settings { google: Slot::Ready(sample_cfg("SECRET")), github: Slot::Off, claude: Slot::Ready(sample_cfg("SECRET")) };
        let text = format!("{settings:?}");
        assert!(!text.contains("SECRET"));
        assert!(text.contains("true"));
    }

    #[test]
    fn id_token_requires_nonce_and_boolean_email_verified() {
        let signer = TestSigner::generate();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let claims = json!({
            "iss": GOOGLE_ISS,
            "aud": "client-test",
            "sub": "sub-1",
            "exp": now + 600,
            "iat": now,
            "nonce": "nonce-1",
            "email": "ana@x.test",
            "email_verified": true,
            "name": "Ana",
        });
        let token = signer.sign(&claims).unwrap();
        let profile = verify_id_token(&token, signer.jwks_json().as_bytes(), "client-test", "nonce-1", &GOOGLE_RULES).unwrap();
        assert_eq!(profile.account_id, "sub-1");
        assert_eq!(profile.email.as_deref(), Some("ana@x.test"));
        assert!(profile.email_verified);
        let mut other = claims.clone();
        other["nonce"] = json!("other");
        let mismatched = signer.sign(&other).unwrap();
        assert!(matches!(
            verify_id_token(&mismatched, signer.jwks_json().as_bytes(), "client-test", "nonce-1", &GOOGLE_RULES),
            Err(ExchangeFail::Nonce)
        ));
        let mut textual = claims.clone();
        textual["email_verified"] = json!("true");
        let as_text = signer.sign(&textual).unwrap();
        let unverified = verify_id_token(&as_text, signer.jwks_json().as_bytes(), "client-test", "nonce-1", &GOOGLE_RULES).unwrap();
        assert!(!unverified.email_verified);
        let mut wrong_iss = claims.clone();
        wrong_iss["iss"] = json!("https://other.example");
        let bad = signer.sign(&wrong_iss).unwrap();
        assert!(matches!(
            verify_id_token(&bad, signer.jwks_json().as_bytes(), "client-test", "nonce-1", &GOOGLE_RULES),
            Err(ExchangeFail::Provider)
        ));
    }

    #[test]
    fn the_id_token_of_one_provider_is_not_good_for_another() {
        let signer = TestSigner::generate();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let token = |iss: &str| {
            let claims = json!({
                "iss": iss, "aud": "client-test", "sub": "Sub-1", "exp": now + 600, "nonce": "nonce-1", "email": "ana@x.test",
            });
            signer.sign(&claims).unwrap()
        };
        let verify = |token: &str, rules: &OidcRules| {
            verify_id_token(token, signer.jwks_json().as_bytes(), "client-test", "nonce-1", rules)
        };
        let profile = verify(&token(CLAUDE_ISS), &CLAUDE_RULES).unwrap();
        assert_eq!(profile.account_id, "Sub-1");
        assert!(!profile.email_verified, "an absent claim is unverified");
        assert!(verify(&token(GOOGLE_ISS), &GOOGLE_RULES).is_ok());
        assert!(matches!(verify(&token(GOOGLE_ISS), &CLAUDE_RULES), Err(ExchangeFail::Provider)));
        assert!(matches!(verify(&token(CLAUDE_ISS), &GOOGLE_RULES), Err(ExchangeFail::Provider)));
        // The same signed token, with rules that do not list its algorithm.
        let only_rsa = OidcRules { issuer: CLAUDE_ISS, algs: Some(&[Algorithm::RS256]) };
        assert!(matches!(verify(&token(CLAUDE_ISS), &only_rsa), Err(ExchangeFail::Provider)));
    }

    #[test]
    fn claude_defaults_to_the_documented_endpoints() {
        let slot = slot_from(
            Some("id".into()),
            Some("secret".into()),
            Some("https://app.test/cb".into()),
            &[(None, CLAUDE_AUTHORIZE), (None, CLAUDE_TOKEN), (Some("http://127.0.0.1:9/jwks".into()), CLAUDE_JWKS)],
            Provider::Claude,
        );
        let Slot::Ready(cfg) = slot else { panic!("should have been ready") };
        assert_eq!(cfg.authorize_url, "https://auth.claude.com/oauth/authorize");
        assert_eq!(cfg.token_url, "https://auth.claude.com/v1/oauth/token");
        assert_eq!(cfg.jwks_url, "http://127.0.0.1:9/jwks");
        assert_eq!(CLAUDE_JWKS, "https://identity.anthropic.com/users/jwks.json");
        let url = authorization_url(&cfg, Provider::Claude, "state-1", "nonce-1", "verifier-1");
        assert!(url.starts_with("https://auth.claude.com/oauth/authorize?response_type=code&client_id=id&"));
        assert!(url.contains("&scope=openid+email+profile&"));
    }

    #[test]
    fn callback_iss_is_optional_and_only_text() {
        let body = json!({"code": "c", "state": "s", "codeVerifier": "v", "nonce": "n"});
        assert_eq!(callback_fields(&body).unwrap().iss, None);
        for (value, expected) in [(json!(CLAUDE_ISS), Some(CLAUDE_ISS)), (json!(7), None), (json!(null), None)] {
            let mut body = body.clone();
            body["iss"] = value;
            assert_eq!(callback_fields(&body).unwrap().iss.as_deref(), expected);
        }
    }

    #[test]
    fn claude_emails_fold_only_ascii() {
        let kelvin = "\u{212A}im@x.test";
        assert_eq!(verified_email(Provider::Claude, " Ana@X.test ").as_deref(), Some("ana@x.test"));
        assert_eq!(verified_email(Provider::Claude, kelvin), None);
        assert_eq!(verified_email(Provider::Claude, "not-an-email"), None);
        // The rule of the other providers does not change.
        assert_eq!(verified_email(Provider::Google, kelvin).as_deref(), Some("kim@x.test"));
    }
}
