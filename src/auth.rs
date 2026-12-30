//! End-user auth: a JWT from a provider (OIDC) or, if `native` is on, from the
//! deployment itself (ES256). Config lives in `auth.config.json` next to the scenes. Without that file
//! there is no user auth. The server key (`vtk_…`) stays in `apikeys.rs` and does not go through here.

#[path = "auth_native.rs"]
mod auth_native;
pub use auth_native::{
    EmergencyRotation, emergency_rotate_signing_key, emergency_rotate_signing_key_with,
    rotate_signing_key, rotate_signing_key_with,
};

use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use jsonwebtoken::jwk::{AlgorithmParameters, EllipticCurve, Jwk, JwkSet, KeyAlgorithm};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use serde::Deserialize;
use serde_json::{Map, Value};

pub const CONFIG_FILE: &str = "auth.config.json";
const LEEWAY_SECS: u64 = 60;
const REFETCH_EVERY: Duration = Duration::from_secs(30);
/// Lifetime of a native access token.
pub const ACCESS_TTL_SECS: u64 = 300;
/// Age at which a provider's JWKS is fetched again, even if every `kid` is known.
pub const JWKS_TTL_SECS: u64 = 15 * 60;
/// The previous key stays in the JWKS for: access lifetime + slack + JWKS age.
pub const ROTATION_OVERLAP_SECS: u64 = ACCESS_TTL_SECS + LEEWAY_SECS + JWKS_TTL_SECS;
const JWKS_TTL: Duration = Duration::from_secs(JWKS_TTL_SECS);
const MAX_TOKEN_BYTES: usize = 16 * 1024;

const IDENTITY_CLAIMS: &[(&str, &str)] = &[
    ("name", "name"),
    ("given_name", "givenName"),
    ("family_name", "familyName"),
    ("nickname", "nickname"),
    ("preferred_username", "preferredUsername"),
    ("profile_url", "profileUrl"),
    ("picture", "pictureUrl"),
    ("email", "email"),
    ("email_verified", "emailVerified"),
    ("gender", "gender"),
    ("birthday", "birthday"),
    ("timezone", "timezone"),
    ("language", "language"),
    ("phone_number", "phoneNumber"),
    ("phone_number_verified", "phoneNumberVerified"),
    ("address", "address"),
    ("updated_at", "updatedAt"),
];

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FileConfig {
    #[serde(default)]
    providers: Vec<ProviderConfig>,
    #[serde(default)]
    allowed_origins: Vec<String>,
    /// Present with a non-empty `applicationID`: native auth is requested. `methods` and the
    /// callbacks are stored anyway; without `applicationID` native auth does not turn on.
    #[serde(default)]
    native: Option<NativeFile>,
}

/// `methods`, `createUser` and `sendEmail` belong to native sign-in. The callbacks, if present,
/// are `module:function`. Missing ones do not block startup: the route that needs them fails.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NativeFile {
    #[serde(default, rename = "applicationID")]
    application_id: String,
    #[serde(default)]
    methods: Vec<String>,
    #[serde(default)]
    create_user: Option<String>,
    #[serde(default)]
    send_email: Option<String>,
    /// WebAuthn RP ID. A missing or invalid value does not block startup.
    #[serde(default, rename = "rpID")]
    rp_id: Option<String>,
    /// Name the user sees. If missing: `Vitral`.
    #[serde(default)]
    rp_name: Option<String>,
    /// Bot check on sign-up and recovery. Missing: off.
    #[serde(default)]
    bot_protection: Option<crate::auth_bot::BotFile>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProviderConfig {
    issuer: String,
    #[serde(rename = "applicationID")]
    application_id: String,
    #[serde(default)]
    jwks: Option<String>,
    #[serde(default)]
    jwks_json: Option<Value>,
}

struct Provider {
    issuer: String,
    application_id: String,
    jwks_url: Option<String>,
    keys: Mutex<KeyCache>,
}

struct KeyCache {
    set: JwkSet,
    /// Last fetch that was actually installed.
    fetched: Option<Instant>,
    /// Last attempt (good or bad), so the IdP is not hammered.
    attempted: Option<Instant>,
    /// Each fetch carries a number; it is only installed if it is still the newest.
    generation: u64,
}

/// Verified user. `exp` in Unix seconds.
///
/// `sid` is the Vitral Auth session, if the JWT carries one. It does not go into `value`: that is
/// what the scene (`getUserIdentity`), the WebSocket (`authenticated`) and HTTP see.
#[derive(Clone, Debug, PartialEq)]
pub struct Identity {
    pub value: Value,
    pub exp: u64,
    pub sid: Option<String>,
}

impl Identity {
    pub fn expired(&self) -> bool {
        now_secs() >= self.exp.saturating_add(LEEWAY_SECS)
    }
}

#[derive(Debug, PartialEq)]
pub enum AuthFail {
    Invalid,
    Disabled,
    /// The signature is valid and the access token has not expired, but `auth_sessions[sid]` is not alive.
    NotLoggedIn,
    /// The database did not answer the liveness read. It is not a bad token.
    Unavailable,
}

#[derive(Default)]
pub struct AuthConfig {
    providers: Vec<Provider>,
    allowed_origins: Vec<String>,
    /// Non-empty `applicationID`. It does not yet mean native auth is on.
    native_application_id: Option<String>,
    /// There was a `native` object but no `applicationID`: a warning is logged at startup and it stays off.
    native_without_id: bool,
    native_methods: Vec<String>,
    create_user: Option<String>,
    send_email: Option<String>,
    rp_id: Option<String>,
    rp_name: Option<String>,
    bot_protection: Option<crate::auth_bot::BotProtection>,
    native: Option<auth_native::NativeAuth>,
}

impl AuthConfig {
    pub fn load(scenes_dir: &Path) -> Result<Self, String> {
        let path = scenes_dir.join(CONFIG_FILE);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(format!("cannot read {}: {err}", path.display())),
        };
        Self::parse(&text).map_err(|err| format!("{}: {err}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let file: FileConfig = serde_json::from_str(text).map_err(|err| err.to_string())?;
        let mut providers = Vec::new();
        for p in file.providers {
            if p.issuer.is_empty() || p.application_id.is_empty() {
                return Err("each provider needs issuer and applicationID".into());
            }
            if p.issuer.contains('|') {
                return Err("issuer cannot contain |".into());
            }
            let set = match (&p.jwks, &p.jwks_json) {
                (_, Some(json)) => serde_json::from_value::<JwkSet>(json.clone())
                    .map_err(|err| format!("jwksJson invalid: {err}"))?,
                (Some(url), None) if jwks_url_ok(url) => JwkSet { keys: Vec::new() },
                (Some(_), None) => {
                    return Err("jwks must be https:// (http:// only for localhost)".into());
                }
                _ => return Err("each provider needs jwks (URL) or jwksJson".into()),
            };
            providers.push(Provider {
                issuer: p.issuer,
                application_id: p.application_id,
                jwks_url: if p.jwks_json.is_some() { None } else { p.jwks },
                keys: Mutex::new(KeyCache {
                    set,
                    fetched: None,
                    attempted: None,
                    generation: 0,
                }),
            });
        }
        for origin in &file.allowed_origins {
            if origin == "*" || origin.ends_with('/') || !origin.contains("://") {
                return Err(format!("origin not allowed in allowedOrigins: {origin}"));
            }
        }
        let mut bot_protection = None;
        let (native_application_id, native_without_id, native_methods, create_user, send_email, rp_id, rp_name) =
            match file.native {
                Some(native) => {
                    if let Some(bot) = native.bot_protection {
                        bot_protection = Some(crate::auth_bot::BotProtection::from_file(bot, jwks_url_ok)?);
                    }
                    if let Some(callback) = &native.create_user {
                        callback_ref(callback)?;
                    }
                    if let Some(callback) = &native.send_email {
                        callback_ref(callback)?;
                    }
                    let requested = !native.application_id.is_empty();
                    (
                        if requested { Some(native.application_id) } else { None },
                        !requested,
                        native.methods,
                        native.create_user,
                        native.send_email,
                        native.rp_id,
                        native.rp_name,
                    )
                }
                None => (None, false, Vec::new(), None, None, None, None),
            };
        Ok(Self {
            providers,
            allowed_origins: file.allowed_origins,
            native_application_id,
            native_without_id,
            native_methods,
            create_user,
            send_email,
            rp_id,
            rp_name,
            bot_protection,
            native: None,
        })
    }

    /// Non-empty `native.applicationID`. Native auth can still be off if the master key is missing.
    pub fn native_requested(&self) -> bool {
        self.native_application_id.is_some()
    }

    /// The master key was present and the issuer is active. Without this nothing is signed.
    pub fn native_active(&self) -> bool {
        self.native.is_some()
    }

    /// `password` is in `native.methods`. It does not check whether native auth actually turned on.
    pub fn password_method(&self) -> bool {
        self.has_method("password")
    }

    /// `method` is in `native.methods`. `google`, `github`, `claude`, `magic`, `otp`, `totp` and
    /// `passkey` are accepted just like `password`: the name is stored and each route requires its own.
    pub fn has_method(&self, method: &str) -> bool {
        self.native_methods.iter().any(|item| item == method)
    }

    /// `native.rpID` as given. Empty means missing. It does not validate the hostname.
    pub fn passkey_rp_id(&self) -> Option<&str> {
        self.rp_id.as_deref().filter(|id| !id.is_empty())
    }

    /// `native.rpName`, or `Vitral` if there is no usable name.
    pub fn passkey_rp_name(&self) -> &str {
        match self.rp_name.as_deref() {
            Some(name) if rp_name_ok(name) => name,
            _ => "Vitral",
        }
    }

    pub fn allowed_origin_list(&self) -> &[String] {
        &self.allowed_origins
    }

    /// Registered name of `createUser` (`module:function`), if the config has one.
    pub fn create_user_callback(&self) -> Option<&str> {
        self.create_user.as_deref()
    }

    /// Registered name of `sendEmail` (`module:function`), if the config has one.
    pub fn send_email_callback(&self) -> Option<&str> {
        self.send_email.as_deref()
    }

    /// `native.botProtection`. `None`: off, sign-up and recovery ask for no token.
    pub fn bot_protection(&self) -> Option<&crate::auth_bot::BotProtection> {
        self.bot_protection.as_ref()
    }

    /// Creates the issuer and the key the first time. Without `VITRAL_MASTER_KEY` native auth stays off
    /// and the process keeps going. A malformed master key has already failed in `envvars::load_as`.
    pub async fn activate_native(
        &mut self,
        pool: &sqlx::PgPool,
        config: &crate::auth_config::AuthAdminConfig,
    ) -> Result<(), String> {
        let Some(app) = self.native_application_id.clone() else {
            if self.native_without_id {
                eprintln!(
                    "vitral: auth.config.json has native without applicationID: native auth stays off"
                );
            }
            return Ok(());
        };
        let master = match config.master_key.clone()? {
            Some(key) => key,
            None => {
                eprintln!(
                    "vitral: native auth is requested in auth.config.json but VITRAL_MASTER_KEY is missing: left off (no keys are generated)"
                );
                return Ok(());
            }
        };
        let issuers: Vec<String> = self.providers.iter().map(|p| p.issuer.clone()).collect();
        let native = auth_native::ensure(pool, &master, &app, &issuers).await?;
        eprintln!("vitral: native auth active (iss {}, kid {})", native.issuer(), native.kid());
        self.native = Some(native);
        if let Some(bot) = &self.bot_protection {
            bot.warn_if_unusable(config.bot_secret.as_deref());
        }
        Ok(())
    }

    /// Identity issued by this deployment (it has `sid` and the native `iss`). A provider's does not.
    pub fn is_native_user(&self, identity: &Identity) -> bool {
        let Some(native) = &self.native else {
            return false;
        };
        identity.value.get("issuer").and_then(Value::as_str) == Some(native.issuer())
            && identity.sid.as_ref().is_some_and(|sid| !sid.is_empty())
    }

    pub fn enabled(&self) -> bool {
        self.native.is_some() || !self.providers.is_empty()
    }

    /// Native access token (`iss`, `aud`, `sub`, `sid`, `exp`, `iat` and profile claims).
    /// Issued by refresh and by the first factor. No `amr` or `auth_time`.
    pub async fn issue_access_token(
        &self,
        sub: &str,
        sid: &str,
        profile: &Map<String, Value>,
    ) -> Result<String, String> {
        self.issue_access_token_amr(sub, sid, profile, None).await
    }

    /// Same as [`issue_access_token`]. With `amr` it adds that array and `auth_time`
    /// (the same instant as `iat`). Refresh does not call this variant.
    pub async fn issue_access_token_amr(
        &self,
        sub: &str,
        sid: &str,
        profile: &Map<String, Value>,
        amr: Option<&[&str]>,
    ) -> Result<String, String> {
        let Some(native) = &self.native else {
            return Err("native auth is off".into());
        };
        native.issue(sub, sid, profile, amr).await
    }

    /// Rotates in the database and reloads this process's key. The CLI calls `rotate_signing_key`.
    pub async fn rotate_signing_key(&self) -> Result<String, String> {
        let Some(native) = &self.native else {
            return Err("native auth is off".into());
        };
        native.rotate().await
    }

    /// For a compromised key: a new key with no overlap for the old ones, and every session revoked,
    /// in one transaction. Reloads this process's key. The second value is the commits to number.
    pub(crate) async fn emergency_rotate(
        &self,
        actor: &Map<String, Value>,
        action: &str,
    ) -> Result<(EmergencyRotation, Vec<i64>), String> {
        let Some(native) = &self.native else {
            return Err("native auth is off".into());
        };
        native.emergency_rotate(actor, action).await
    }

    /// `None`: native auth is off or there is no publishable key. It never includes private material.
    pub async fn jwks(&self) -> Result<Option<JwkSet>, String> {
        let Some(native) = &self.native else {
            return Ok(None);
        };
        let set = native.publishable().await?;
        if set.keys.is_empty() {
            return Ok(None);
        }
        Ok(Some(set))
    }

    pub fn origin_allowed(&self, origin: &str) -> bool {
        self.enabled() && self.allowed_origins.iter().any(|item| item == origin)
    }

    /// Fetches the URL-based JWKS at startup. A failure does not abort startup.
    pub async fn refresh_all(&self) {
        for provider in &self.providers {
            let _ = provider.refetch(true).await;
        }
    }

    pub async fn verify(&self, token: &str) -> Result<Identity, AuthFail> {
        if !self.enabled() {
            return Err(AuthFail::Disabled);
        }
        if token.len() > MAX_TOKEN_BYTES {
            return Err(AuthFail::Invalid);
        }
        if has_crit(token) {
            // No critical extension (RFC 7515 §4.1.11) is implemented: reject.
            return Err(AuthFail::Invalid);
        }
        let header = decode_header(token).map_err(|_| AuthFail::Invalid)?;
        let issuer = unverified_issuer(token).ok_or(AuthFail::Invalid)?;
        if let Some(native) = &self.native
            && native.handles(&issuer)
        {
            return native.verify(token, header.kid.as_deref(), header.alg).await;
        }
        let provider = self
            .providers
            .iter()
            .find(|p| p.issuer == issuer)
            .ok_or(AuthFail::Invalid)?;
        if provider.stale() {
            provider.refetch(false).await;
        }
        let mut jwk = provider.find_key(header.kid.as_deref());
        if jwk.is_none() && provider.refetch(false).await {
            jwk = provider.find_key(header.kid.as_deref());
        }
        let jwk = jwk.ok_or(AuthFail::Invalid)?;
        let alg = algorithm_for(&jwk, header.alg).ok_or(AuthFail::Invalid)?;
        let key = DecodingKey::from_jwk(&jwk).map_err(|_| AuthFail::Invalid)?;
        let mut validation = Validation::new(alg);
        validation.leeway = LEEWAY_SECS;
        validation.validate_nbf = true;
        validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        validation.set_issuer(&[provider.issuer.as_str()]);
        validation.set_audience(&[provider.application_id.as_str()]);
        let data = decode::<Map<String, Value>>(token, &key, &validation)
            .map_err(|_| AuthFail::Invalid)?;
        identity_from(&provider.issuer, data.claims).ok_or(AuthFail::Invalid)
    }
}

impl Provider {
    fn stale(&self) -> bool {
        if self.jwks_url.is_none() {
            return false;
        }
        let cache = self.keys.lock().unwrap_or_else(|err| err.into_inner());
        cache.fetched.is_none_or(|at| at.elapsed() >= JWKS_TTL)
    }

    /// Signing keys only: `use` other than `enc` and, if `key_ops` is present, it must include `verify`.
    fn find_key(&self, kid: Option<&str>) -> Option<Jwk> {
        use jsonwebtoken::jwk::{KeyOperations, PublicKeyUse};
        let cache = self.keys.lock().unwrap_or_else(|err| err.into_inner());
        let signing: Vec<&Jwk> = cache
            .set
            .keys
            .iter()
            .filter(|k| !matches!(k.common.public_key_use, Some(PublicKeyUse::Encryption)))
            .filter(|k| {
                k.common
                    .key_operations
                    .as_ref()
                    .is_none_or(|ops| ops.iter().any(|op| matches!(op, KeyOperations::Verify)))
            })
            .collect();
        match kid {
            Some(kid) => signing
                .into_iter()
                .find(|k| k.common.key_id.as_deref() == Some(kid))
                .cloned(),
            None if signing.len() == 1 => signing.first().map(|k| (*k).clone()),
            None => None,
        }
    }

    /// Without `force`, at most one fetch every `REFETCH_EVERY` (an unknown kid does not hammer the IdP).
    async fn refetch(&self, force: bool) -> bool {
        let Some(url) = self.jwks_url.clone() else {
            return false;
        };
        let generation = {
            let mut cache = self.keys.lock().unwrap_or_else(|err| err.into_inner());
            if !force
                && let Some(at) = cache.attempted
                && at.elapsed() < REFETCH_EVERY
            {
                return false;
            }
            cache.attempted = Some(Instant::now());
            cache.generation += 1;
            cache.generation
        };
        let Ok(set) = fetch_jwks(&url).await else {
            return false;
        };
        let mut cache = self.keys.lock().unwrap_or_else(|err| err.into_inner());
        if cache.generation != generation {
            // A newer fetch started after this one: this one does not overwrite it.
            return false;
        }
        cache.set = set;
        cache.fetched = Some(Instant::now());
        true
    }
}

async fn fetch_jwks(url: &str) -> Result<JwkSet, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|err| err.to_string())?;
    let res = client.get(url).send().await.map_err(|err| err.to_string())?;
    if !res.status().is_success() {
        return Err(format!("jwks {}", res.status()));
    }
    let bytes = res.bytes().await.map_err(|err| err.to_string())?;
    if bytes.len() > 512 * 1024 {
        return Err("jwks too large".into());
    }
    serde_json::from_slice(&bytes).map_err(|err| err.to_string())
}

fn jwks_url_ok(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    match parsed.scheme() {
        "https" => parsed.host_str().is_some(),
        "http" => matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")),
        _ => false,
    }
}

pub(crate) fn has_crit(token: &str) -> bool {
    use base64::Engine as _;
    let Some(header) = token.split('.').next() else {
        return true;
    };
    let Ok(bytes) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(header.trim_end_matches('='))
    else {
        return true;
    };
    match serde_json::from_slice::<Map<String, Value>>(&bytes) {
        Ok(map) => map.contains_key("crit"),
        Err(_) => true,
    }
}

/// The algorithm comes from the key, not only from the token. HS* and `none` never pass.
pub(crate) fn algorithm_for(jwk: &Jwk, header_alg: Algorithm) -> Option<Algorithm> {
    if let Some(declared) = jwk.common.key_algorithm {
        let alg = match declared {
            KeyAlgorithm::RS256 => Algorithm::RS256,
            KeyAlgorithm::RS384 => Algorithm::RS384,
            KeyAlgorithm::RS512 => Algorithm::RS512,
            KeyAlgorithm::PS256 => Algorithm::PS256,
            KeyAlgorithm::PS384 => Algorithm::PS384,
            KeyAlgorithm::PS512 => Algorithm::PS512,
            KeyAlgorithm::ES256 => Algorithm::ES256,
            KeyAlgorithm::ES384 => Algorithm::ES384,
            KeyAlgorithm::EdDSA => Algorithm::EdDSA,
            _ => return None,
        };
        return (alg == header_alg).then_some(alg);
    }
    let allowed: &[Algorithm] = match &jwk.algorithm {
        AlgorithmParameters::RSA(_) => &[
            Algorithm::RS256,
            Algorithm::RS384,
            Algorithm::RS512,
            Algorithm::PS256,
            Algorithm::PS384,
            Algorithm::PS512,
        ],
        AlgorithmParameters::EllipticCurve(ec) => match ec.curve {
            EllipticCurve::P256 => &[Algorithm::ES256],
            EllipticCurve::P384 => &[Algorithm::ES384],
            _ => &[],
        },
        AlgorithmParameters::OctetKeyPair(_) => &[Algorithm::EdDSA],
        AlgorithmParameters::OctetKey(_) => &[],
    };
    allowed.contains(&header_alg).then_some(header_alg)
}

/// Reads `iss` without verifying, only to pick a provider. Verification comes after.
fn unverified_issuer(token: &str) -> Option<String> {
    use base64::Engine as _;
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    let claims: Map<String, Value> = serde_json::from_slice(&bytes).ok()?;
    claims.get("iss")?.as_str().map(str::to_string)
}

fn identity_from(issuer: &str, claims: Map<String, Value>) -> Option<Identity> {
    let subject = claims.get("sub")?.as_str()?.to_string();
    if subject.is_empty() {
        return None;
    }
    let exp = claims.get("exp")?.as_u64()?;
    let mut out = Map::new();
    out.insert("tokenIdentifier".into(), Value::String(format!("{issuer}|{subject}")));
    out.insert("subject".into(), Value::String(subject));
    out.insert("issuer".into(), Value::String(issuer.to_string()));
    for (claim, key) in IDENTITY_CLAIMS {
        if let Some(value) = claims.get(*claim) {
            out.insert((*key).into(), value.clone());
        }
    }
    // `amr` and `auth_time` are the second factor (v1.1). The rest of the extra
    // claims (`role`, …) are not copied. `sid` stays out of `value`.
    if let Some(amr) = amr_claim(claims.get("amr")) {
        out.insert("amr".into(), amr);
    }
    if let Some(stamp) = claims.get("auth_time").and_then(Value::as_u64) {
        out.insert("auth_time".into(), Value::from(stamp));
    }
    let sid = claims
        .get("sid")
        .and_then(Value::as_str)
        .filter(|sid| !sid.is_empty())
        .map(str::to_string);
    Some(Identity {
        value: Value::Object(out),
        exp,
        sid,
    })
}

fn amr_name_ok(text: &str) -> bool {
    matches!(text, "password" | "google" | "github" | "claude" | "magic" | "otp" | "totp" | "passkey")
}

/// At most four known methods. An unexpected value does not go into `identity.value`.
fn amr_claim(value: Option<&Value>) -> Option<Value> {
    let items = value?.as_array()?;
    let mut clean = Vec::new();
    for item in items {
        if clean.len() == 4 {
            break;
        }
        let Some(text) = item.as_str() else {
            continue;
        };
        if amr_name_ok(text) {
            clean.push(Value::String(text.to_string()));
        }
    }
    if clean.is_empty() {
        None
    } else {
        Some(Value::Array(clean))
    }
}

pub(crate) fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn rp_name_ok(name: &str) -> bool {
    let len = name.chars().count();
    (1..=64).contains(&len) && !name.chars().any(|ch| ch.is_control())
}

/// `module:function`. A single `:`. Module and function are non-empty, ascii, `_` or `-`.
fn callback_ref(value: &str) -> Result<(), String> {
    let Some((module, func)) = value.split_once(':') else {
        return Err("native callback: expected module:function".into());
    };
    if value.matches(':').count() != 1 {
        return Err("native callback: expected module:function".into());
    }
    let ok = |part: &str| {
        !part.is_empty()
            && part.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    };
    if ok(module) && ok(func) {
        Ok(())
    } else {
        Err("native callback: expected module:function".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callback_is_module_function() {
        assert!(callback_ref("users:createFromAuth").is_ok());
        assert!(callback_ref("email:sendAuthEmail").is_ok());
        assert!(callback_ref("no-colon").is_err());
        assert!(callback_ref("a:b:c").is_err());
        assert!(callback_ref(":create").is_err());
        assert!(callback_ref("users:").is_err());
        let cfg = AuthConfig::parse(
            r#"{"native":{"applicationID":"app","methods":["password"],"createUser":"users:createFromAuth","sendEmail":"email:sendAuthEmail"},"providers":[]}"#,
        )
        .unwrap();
        assert!(cfg.native_requested());
        assert!(cfg.password_method());
        assert_eq!(cfg.create_user_callback(), Some("users:createFromAuth"));
        assert_eq!(cfg.send_email_callback(), Some("email:sendAuthEmail"));
        assert!(!cfg.native_active());
        let both = AuthConfig::parse(
            r#"{"native":{"applicationID":"app","methods":["password","google","github","claude","magic","otp"]},"providers":[]}"#,
        )
        .unwrap();
        assert!(both.password_method());
        assert!(both.has_method("google"));
        assert!(both.has_method("github"));
        assert!(both.has_method("claude"));
        assert!(both.has_method("magic"));
        assert!(both.has_method("otp"));
        assert!(!both.has_method("totp"));
        let with_totp = AuthConfig::parse(
            r#"{"native":{"applicationID":"app","methods":["password","totp"]},"providers":[]}"#,
        )
        .unwrap();
        assert!(with_totp.has_method("totp"));
        assert!(with_totp.has_method("password"));
        let passkey = AuthConfig::parse(
            r#"{"native":{"applicationID":"app","methods":["passkey"],"rpID":"app.test","rpName":"Portal"},"providers":[]}"#,
        )
        .unwrap();
        assert!(passkey.has_method("passkey"));
        assert_eq!(passkey.passkey_rp_id(), Some("app.test"));
        assert_eq!(passkey.passkey_rp_name(), "Portal");
        let bad_rp = AuthConfig::parse(
            r#"{"native":{"applicationID":"app","methods":["passkey"],"rpID":"https://app.test"},"providers":[]}"#,
        )
        .unwrap();
        assert!(bad_rp.native_requested());
        assert_eq!(bad_rp.passkey_rp_id(), Some("https://app.test"));
        assert_eq!(bad_rp.passkey_rp_name(), "Vitral");
        assert!(AuthConfig::parse(r#"{"native":{"applicationID":"app","rpId":"app.test"},"providers":[]}"#).is_err());
        let mut claims = Map::new();
        claims.insert("sub".into(), Value::String("user".into()));
        claims.insert("exp".into(), Value::from(10_u64));
        claims.insert("sid".into(), Value::String("session".into()));
        claims.insert("role".into(), Value::String("admin".into()));
        claims.insert(
            "amr".into(),
            Value::Array(vec![
                Value::String("password".into()),
                Value::String("totp".into()),
                Value::String("no".into()),
            ]),
        );
        claims.insert("auth_time".into(), Value::from(9_u64));
        let identity = identity_from("iss", claims).unwrap();
        assert!(identity.value.get("sid").is_none());
        assert!(identity.value.get("role").is_none());
        assert_eq!(identity.sid.as_deref(), Some("session"));
        assert_eq!(
            identity.value.get("amr"),
            Some(&Value::Array(vec![
                Value::String("password".into()),
                Value::String("totp".into()),
            ]))
        );
        assert_eq!(identity.value.get("auth_time").and_then(Value::as_u64), Some(9));
        assert_eq!(
            identity.value.get("tokenIdentifier").and_then(Value::as_str),
            Some("iss|user")
        );
        assert!(AuthConfig::parse(r#"{"native":{"applicationID":"app","createUser":"no"},"providers":[]}"#).is_err());
        assert!(AuthConfig::parse(r#"{"native":{"applicationID":"app","createUser":{"fn":"x"}},"providers":[]}"#).is_err());
    }
}
