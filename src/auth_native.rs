//! Native issuer and ES256 keys. The private key is encrypted with `VITRAL_MASTER_KEY` (AAD = `kid`)
//! and is never written to the log or the JWKS. Verifying a native token reads `auth_sessions[sid]`
//! and moves its `last_seen_at` when it is due (`auth_session::session_seen`).

use std::sync::Mutex;

use base64::Engine as _;
use jsonwebtoken::jwk::{
    AlgorithmParameters, CommonParameters, EllipticCurve, EllipticCurveKeyParameters,
    EllipticCurveKeyType, Jwk, JwkSet, KeyAlgorithm, PublicKeyUse,
};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode};
use p256::ecdsa::SigningKey;
use p256::pkcs8::{EncodePrivateKey, LineEnding};
use serde_json::{Map, Value};
use sqlx::PgPool;

use super::{AuthFail, Identity};
use crate::mutate::StepErr;

/// Transaction lock for the issuer and the keys.
/// 7243001 indexes, 7243002 crons, 7243003 SQL views.
const ADVISORY_LOCK: i64 = 7_243_004;

const PRIVATE_JWK_FIELDS: &[&str] = &["d", "k", "p", "q", "dp", "dq", "qi", "oth"];

type Tx<'a> = sqlx::Transaction<'a, sqlx::Postgres>;

struct IssuedKey {
    kid: String,
    public_jwk: Value,
    nonce: Vec<u8>,
    ciphertext: Vec<u8>,
    encoding: EncodingKey,
}

struct CurrentKey {
    kid: String,
    encoding: EncodingKey,
}

#[derive(sqlx::FromRow)]
struct StoredKey {
    kid: String,
    private_key_nonce: Vec<u8>,
    private_key_ciphertext: Vec<u8>,
}

#[derive(sqlx::FromRow)]
struct PublicRow {
    kid: String,
    public_jwk: sqlx::types::Json<Value>,
}

pub(super) struct NativeAuth {
    pool: PgPool,
    application_id: String,
    issuer: String,
    /// The master key this engine started with: rotating and reloading use it too.
    master: [u8; 32],
    current: Mutex<CurrentKey>,
}

pub(super) async fn ensure(
    pool: &PgPool,
    master: &[u8; 32],
    application_id: &str,
    provider_issuers: &[String],
) -> Result<NativeAuth, String> {
    let mut tx = lock_tx(pool).await?;
    let issuer = ensure_issuer(&mut tx, provider_issuers).await?;
    let current = ensure_current_key(&mut tx, master).await?;
    tx.commit().await.map_err(db_msg)?;
    Ok(NativeAuth {
        pool: pool.clone(),
        application_id: application_id.to_string(),
        issuer,
        master: *master,
        current: Mutex::new(current),
    })
}

/// Rotates in a transaction. It does not reload an `Engine`'s memory: `NativeAuth::rotate` does that.
/// There is no HTTP route. Rotating the key does not revoke sessions, and the previous key keeps
/// verifying during the overlap: for a compromised key use [`emergency_rotate_signing_key`].
/// The master key (`VITRAL_MASTER_KEY`, read here: the CLI has no engine) has to open the current
/// key; otherwise nothing is retired.
pub async fn rotate_signing_key(pool: &PgPool) -> Result<String, String> {
    rotate_signing_key_with(pool, &require_master()?).await
}

/// [`rotate_signing_key`] with the given master key.
pub async fn rotate_signing_key_with(pool: &PgPool, master: &[u8; 32]) -> Result<String, String> {
    let mut tx = lock_tx(pool).await?;
    let previous = checked_current_kid(&mut tx, master).await?;
    let issued = generate_key(master)?;
    sqlx::query("UPDATE auth_signing_keys SET retired_at = now() WHERE retired_at IS NULL")
        .execute(&mut *tx)
        .await
        .map_err(db_msg)?;
    insert_key(&mut tx, &issued).await?;
    let meta = serde_json::json!({ "kid": issued.kid, "previous_kid": previous });
    crate::auth_audit::append(
        &mut *tx,
        crate::auth_audit::Event::KeyRotation,
        None,
        None,
        &meta,
    )
    .await
    .map_err(|err| format!("native auth: {}", err.message()))?;
    tx.commit().await.map_err(db_msg)?;
    Ok(issued.kid)
}

/// The `kid` of the current key, with its row locked. With a different master key, the new row could
/// not be read and the current one would already be gone, so the next startup would fail: before
/// writing, the master key has to open the current row.
async fn checked_current_kid(tx: &mut Tx<'_>, master: &[u8; 32]) -> Result<String, String> {
    let rows: Vec<StoredKey> = sqlx::query_as(
        "SELECT kid, private_key_nonce, private_key_ciphertext \
         FROM auth_signing_keys WHERE retired_at IS NULL \
         ORDER BY created_at DESC FOR UPDATE",
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(db_msg)?;
    let Some(current) = rows.into_iter().next() else {
        return Err("native auth: there is no current key".into());
    };
    encoding_from_stored(
        master,
        &current.kid,
        &current.private_key_nonce,
        &current.private_key_ciphertext,
    )?;
    Ok(current.kid)
}

/// Attempts of an emergency rotation that lost a deadlock or waited too long for in-flight
/// sign-ins. Each attempt is a whole transaction: a failed one changes nothing.
const EMERGENCY_ATTEMPTS: u32 = 5;

/// What an emergency rotation did. No key material.
#[derive(Debug, Clone)]
pub struct EmergencyRotation {
    pub kid: String,
    pub previous_kid: String,
    pub revoked_sessions: usize,
    /// Every revocation commit has its number, so running engines were told. When false, a running
    /// engine numbers them in its own background pass.
    pub announced: bool,
    commits: Vec<i64>,
}

/// For a compromised signing key, from the CLI. See [`emergency_rotate`]. It then numbers the
/// revocation commits itself, which notifies every running engine: they drop the live
/// subscriptions of the revoked sessions.
pub async fn emergency_rotate_signing_key(pool: &PgPool) -> Result<EmergencyRotation, String> {
    emergency_rotate_signing_key_with(pool, &require_master()?).await
}

/// [`emergency_rotate_signing_key`] with the given master key.
pub async fn emergency_rotate_signing_key_with(
    pool: &PgPool,
    master: &[u8; 32],
) -> Result<EmergencyRotation, String> {
    let mut actor = Map::new();
    actor.insert("actor".into(), Value::String("cli".into()));
    let mut done = emergency_rotate(pool, master, &actor, None).await?;
    let kick = crate::sequence::Kick::new();
    for id in &done.commits {
        if kick.settle(pool, *id).await.is_err() {
            return Ok(done);
        }
    }
    done.announced = true;
    Ok(done)
}

/// In one transaction: inserts a new current key, deletes every other key (the compromised one and
/// any still in its overlap) and revokes every open session of every user. There is no overlap:
/// the keys are read from the table on every verification, so from the commit on no process accepts
/// or publishes them. `actor` goes to the `key_rotation` audit row and, with `action`, to an
/// `admin_action` row. The caller numbers `commits`.
async fn emergency_rotate(
    pool: &PgPool,
    master: &[u8; 32],
    actor: &Map<String, Value>,
    action: Option<&str>,
) -> Result<EmergencyRotation, String> {
    for attempt in 1..=EMERGENCY_ATTEMPTS {
        match emergency_attempt(pool, master, actor, action).await {
            Ok(done) => return Ok(done),
            Err(StepErr::Internal(message)) => return Err(message),
            Err(StepErr::Retry | StepErr::Conflict) => {
                tokio::time::sleep(std::time::Duration::from_millis(100 * u64::from(attempt))).await;
            }
        }
    }
    Err("native auth: sign-ins in progress blocked the emergency rotation; nothing changed, run it again".into())
}

async fn emergency_attempt(
    pool: &PgPool,
    master: &[u8; 32],
    actor: &Map<String, Value>,
    action: Option<&str>,
) -> Result<EmergencyRotation, StepErr> {
    let mut tx = lock_tx(pool).await.map_err(StepErr::Internal)?;
    let previous = checked_current_kid(&mut tx, master).await.map_err(StepErr::Internal)?;
    let issued = generate_key(master).map_err(StepErr::Internal)?;
    // Deleted, not retired: a retired row would still be published during the overlap. The `kid`
    // of the compromised key stays in the audit row.
    sqlx::query("DELETE FROM auth_signing_keys")
        .execute(&mut *tx)
        .await
        .map_err(|err| StepErr::Internal(db_msg(err)))?;
    insert_key(&mut tx, &issued).await.map_err(StepErr::Internal)?;
    let (revoked, commits) = crate::auth_session::revoke_everyone_in(&mut tx).await?;
    let mut meta = actor.clone();
    meta.insert("count".into(), Value::from(revoked));
    if let Some(action) = action {
        let mut row = meta.clone();
        row.insert("action".into(), Value::String(action.to_string()));
        audit_in(&mut tx, crate::auth_audit::Event::AdminAction, row).await?;
    }
    meta.insert("kid".into(), Value::String(issued.kid.clone()));
    meta.insert("previous_kid".into(), Value::String(previous.clone()));
    meta.insert("mode".into(), Value::String("emergency".into()));
    audit_in(&mut tx, crate::auth_audit::Event::KeyRotation, meta).await?;
    tx.commit().await.map_err(|err| StepErr::Internal(db_msg(err)))?;
    Ok(EmergencyRotation {
        kid: issued.kid,
        previous_kid: previous,
        revoked_sessions: revoked,
        announced: false,
        commits,
    })
}

async fn audit_in(
    tx: &mut Tx<'_>,
    event: crate::auth_audit::Event,
    meta: Map<String, Value>,
) -> Result<(), StepErr> {
    crate::auth_audit::append(&mut **tx, event, None, None, &Value::Object(meta))
        .await
        .map_err(|err| StepErr::Internal(format!("native auth: {}", err.message())))
}

/// Copies the profile into the access token claims. Every `email` that gets here comes from
/// the user's `auth_verified_emails` (or was just verified in that same sign-up): that is why the
/// token also carries `email_verified: true`. Without `email` there is no `email_verified`, and an
/// `email_verified` coming from the profile is not copied.
fn profile_claims(claims: &mut Map<String, Value>, profile: &Map<String, Value>) {
    for (claim, _) in super::IDENTITY_CLAIMS {
        if *claim == "email_verified" {
            continue;
        }
        if let Some(value) = profile.get(*claim).filter(|value| !value.is_null()) {
            claims.insert((*claim).to_string(), value.clone());
        }
    }
    if claims.get("email").is_some_and(Value::is_string) {
        claims.insert("email_verified".into(), Value::Bool(true));
    }
}

fn amr_list_ok(amr: &[&str]) -> bool {
    !amr.is_empty() && amr.len() <= 4 && amr.iter().all(|item| super::amr_name_ok(item))
}

impl NativeAuth {
    pub(super) fn issuer(&self) -> &str {
        &self.issuer
    }

    pub(super) fn kid(&self) -> String {
        self.current.lock().unwrap_or_else(|err| err.into_inner()).kid.clone()
    }

    pub(super) fn handles(&self, issuer: &str) -> bool {
        self.issuer == issuer
    }

    pub(super) async fn issue(
        &self,
        sub: &str,
        sid: &str,
        profile: &Map<String, Value>,
        amr: Option<&[&str]>,
    ) -> Result<String, String> {
        if sub.is_empty() || sid.is_empty() {
            return Err("native auth: the token needs sub and sid".into());
        }
        if let Some(amr) = amr
            && !amr_list_ok(amr)
        {
            return Err("native auth: invalid amr".into());
        }
        let current = self.signer().await?;
        let now = super::now_secs();
        let mut claims = Map::new();
        claims.insert("iss".into(), Value::String(self.issuer.clone()));
        claims.insert("aud".into(), Value::String(self.application_id.clone()));
        claims.insert("sub".into(), Value::String(sub.to_string()));
        claims.insert("sid".into(), Value::String(sid.to_string()));
        claims.insert("iat".into(), Value::from(now));
        claims.insert("exp".into(), Value::from(now.saturating_add(super::ACCESS_TTL_SECS)));
        if let Some(amr) = amr {
            let list: Vec<Value> = amr.iter().map(|item| Value::String((*item).to_string())).collect();
            claims.insert("amr".into(), Value::Array(list));
            claims.insert("auth_time".into(), Value::from(now));
        }
        profile_claims(&mut claims, profile);
        let mut header = Header::new(Algorithm::ES256);
        header.kid = Some(current.kid);
        encode(&header, &claims, &current.encoding)
            .map_err(|_| "native auth: could not sign the token".to_string())
    }

    pub(super) async fn verify(
        &self,
        token: &str,
        kid: Option<&str>,
        header_alg: Algorithm,
    ) -> Result<Identity, AuthFail> {
        let Some(kid) = kid.filter(|kid| !kid.is_empty()) else {
            return Err(AuthFail::Invalid);
        };
        let jwk = match self.jwk_for_kid(kid).await {
            Ok(Some(jwk)) => jwk,
            Ok(None) => return Err(AuthFail::Invalid),
            Err(err) => {
                eprintln!("vitral: native auth: cannot read the public key: {err}");
                return Err(AuthFail::Invalid);
            }
        };
        let alg = super::algorithm_for(&jwk, header_alg).ok_or(AuthFail::Invalid)?;
        let key = DecodingKey::from_jwk(&jwk).map_err(|_| AuthFail::Invalid)?;
        let mut validation = Validation::new(alg);
        validation.leeway = super::LEEWAY_SECS;
        validation.validate_nbf = true;
        validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        validation.set_issuer(&[&self.issuer]);
        validation.set_audience(&[&self.application_id]);
        let data = decode::<Map<String, Value>>(token, &key, &validation).map_err(|_| AuthFail::Invalid)?;
        if !iat_present(&data.claims) {
            return Err(AuthFail::Invalid);
        }
        let identity = super::identity_from(&self.issuer, data.claims).ok_or(AuthFail::Invalid)?;
        // The sid is not part of identity.value. Without a live row that belongs to the subject, or
        // with the user disabled, the access token is useless even if `exp` has not passed.
        let Some(sid) = identity.sid.as_deref() else {
            return Err(AuthFail::NotLoggedIn);
        };
        let user = crate::auth_http::subject(&identity).unwrap_or("");
        match crate::auth_session::session_seen(&self.pool, sid, user).await {
            Ok(crate::auth_session::Live::Open) => Ok(identity),
            Ok(crate::auth_session::Live::Closed) => Err(AuthFail::NotLoggedIn),
            Err(_) => {
                eprintln!("vitral: auth session: database error");
                Err(AuthFail::Unavailable)
            }
        }
    }

    pub(super) async fn publishable(&self) -> Result<JwkSet, String> {
        let rows: Vec<PublicRow> = sqlx::query_as(
            "SELECT kid, public_jwk FROM auth_signing_keys \
             WHERE retired_at IS NULL \
                OR kid = ( \
                    SELECT kid FROM auth_signing_keys \
                    WHERE retired_at IS NOT NULL \
                      AND retired_at > now() - ($1::bigint * interval '1 second') \
                    ORDER BY retired_at DESC, created_at DESC \
                    LIMIT 1 \
                ) \
             ORDER BY (retired_at IS NULL) DESC, created_at DESC",
        )
        .bind(super::ROTATION_OVERLAP_SECS as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(db_msg)?;
        let mut keys = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for row in rows {
            if !seen.insert(row.kid.clone()) {
                continue;
            }
            keys.push(jwk_from_stored(&row.kid, row.public_jwk.0)?);
        }
        Ok(JwkSet { keys })
    }

    pub(super) async fn rotate(&self) -> Result<String, String> {
        let kid = rotate_signing_key_with(&self.pool, &self.master).await?;
        if let Err(err) = self.reload_current().await {
            eprintln!(
                "vitral: native auth: the rotation was saved (kid {kid}); this process did not reload the key ({err})"
            );
        }
        Ok(kid)
    }

    /// [`emergency_rotate`] and then reloads this process's key. Returns the commits to number too.
    pub(super) async fn emergency_rotate(
        &self,
        actor: &Map<String, Value>,
        action: &str,
    ) -> Result<(EmergencyRotation, Vec<i64>), String> {
        let mut done = emergency_rotate(&self.pool, &self.master, actor, Some(action)).await?;
        if let Err(err) = self.reload_current().await {
            // Not fatal: `signer` compares the `kid` with the table before every signature.
            eprintln!(
                "vitral: native auth: the emergency rotation was saved (kid {}); this process did not reload the key ({err})",
                done.kid
            );
        }
        let commits = std::mem::take(&mut done.commits);
        Ok((done, commits))
    }

    async fn signer(&self) -> Result<CurrentKey, String> {
        let db_kid = self.db_current_kid().await?;
        if self.kid() != db_kid {
            self.reload(&db_kid).await?;
        }
        let guard = self.current.lock().unwrap_or_else(|err| err.into_inner());
        Ok(CurrentKey { kid: guard.kid.clone(), encoding: guard.encoding.clone() })
    }

    async fn reload_current(&self) -> Result<(), String> {
        let kid = self.db_current_kid().await?;
        self.reload(&kid).await
    }

    async fn db_current_kid(&self) -> Result<String, String> {
        let kid: Option<String> = sqlx::query_scalar(
            "SELECT kid FROM auth_signing_keys WHERE retired_at IS NULL \
             ORDER BY created_at DESC LIMIT 1",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(db_msg)?;
        kid.ok_or_else(|| "native auth: there is no current key".to_string())
    }

    async fn reload(&self, kid: &str) -> Result<(), String> {
        let row: Option<(Vec<u8>, Vec<u8>)> = sqlx::query_as(
            "SELECT private_key_nonce, private_key_ciphertext \
             FROM auth_signing_keys WHERE kid = $1 AND retired_at IS NULL",
        )
        .bind(kid)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_msg)?;
        let Some((nonce, ct)) = row else {
            return Err("native auth: the current key changed".into());
        };
        let encoding = encoding_from_stored(&self.master, kid, &nonce, &ct)?;
        let mut guard = self.current.lock().unwrap_or_else(|err| err.into_inner());
        *guard = CurrentKey { kid: kid.to_string(), encoding };
        Ok(())
    }

    async fn jwk_for_kid(&self, kid: &str) -> Result<Option<Jwk>, String> {
        let set = self.publishable().await?;
        Ok(set.find(kid).cloned())
    }
}

async fn lock_tx(pool: &PgPool) -> Result<Tx<'_>, String> {
    let mut tx = pool.begin().await.map_err(db_msg)?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(ADVISORY_LOCK)
        .execute(&mut *tx)
        .await
        .map_err(db_msg)?;
    Ok(tx)
}

async fn ensure_issuer(tx: &mut Tx<'_>, providers: &[String]) -> Result<String, String> {
    let fresh = uuid::Uuid::new_v4().to_string();
    check_issuer(&fresh, providers)?;
    sqlx::query("INSERT INTO auth_issuer (issuer) VALUES ($1) ON CONFLICT DO NOTHING")
        .bind(&fresh)
        .execute(&mut **tx)
        .await
        .map_err(db_msg)?;
    let stored: String = sqlx::query_scalar("SELECT issuer FROM auth_issuer WHERE id")
        .fetch_one(&mut **tx)
        .await
        .map_err(db_msg)?;
    check_issuer(&stored, providers)?;
    Ok(stored)
}

async fn ensure_current_key(tx: &mut Tx<'_>, master: &[u8; 32]) -> Result<CurrentKey, String> {
    let rows: Vec<StoredKey> = sqlx::query_as(
        "SELECT kid, private_key_nonce, private_key_ciphertext \
         FROM auth_signing_keys WHERE retired_at IS NULL \
         ORDER BY created_at DESC FOR UPDATE",
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(db_msg)?;
    if let Some(row) = rows.first() {
        if rows.len() > 1 {
            eprintln!(
                "vitral: native auth: there are {} current keys; using the newest ({}) and not creating another",
                rows.len(),
                row.kid
            );
        }
        let encoding = encoding_from_stored(
            master,
            &row.kid,
            &row.private_key_nonce,
            &row.private_key_ciphertext,
        )?;
        return Ok(CurrentKey { kid: row.kid.clone(), encoding });
    }
    let issued = generate_key(master)?;
    insert_key(tx, &issued).await?;
    Ok(CurrentKey { kid: issued.kid, encoding: issued.encoding })
}

async fn insert_key(tx: &mut Tx<'_>, key: &IssuedKey) -> Result<(), String> {
    sqlx::query(
        "INSERT INTO auth_signing_keys \
         (kid, public_jwk, private_key_ciphertext, private_key_nonce) \
         VALUES ($1, $2, $3, $4)",
    )
    .bind(&key.kid)
    .bind(sqlx::types::Json(&key.public_jwk))
    .bind(&key.ciphertext)
    .bind(&key.nonce)
    .execute(&mut **tx)
    .await
    .map_err(db_msg)?;
    Ok(())
}

fn generate_key(master: &[u8; 32]) -> Result<IssuedKey, String> {
    let signing = SigningKey::random(&mut rand::thread_rng());
    let pem = signing
        .to_pkcs8_pem(LineEnding::LF)
        .map_err(|_| "native auth: could not serialize the ES256 key".to_string())?;
    let encoding = EncodingKey::from_ec_pem(pem.as_bytes())
        .map_err(|_| "native auth: the generated PEM does not sign ES256".to_string())?;
    let kid = new_kid();
    let public_jwk = ec_public_jwk(&signing, &kid)?;
    let (nonce, ciphertext) = crate::envvars::encrypt(master, &kid, pem.as_str())?;
    if ciphertext.windows(5).any(|window| window == b"BEGIN") {
        return Err("native auth: encryption left the key in the clear".into());
    }
    Ok(IssuedKey { kid, public_jwk, nonce, ciphertext, encoding })
}

fn new_kid() -> String {
    let bytes: [u8; 16] = rand::random();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn ec_public_jwk(signing: &SigningKey, kid: &str) -> Result<Value, String> {
    let point = signing.verifying_key().to_encoded_point(false);
    let x = point.x().ok_or("native auth: the public key has no x coordinate")?;
    let y = point.y().ok_or("native auth: the public key has no y coordinate")?;
    let b64 = |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let jwk = Jwk {
        common: CommonParameters {
            public_key_use: Some(PublicKeyUse::Signature),
            key_operations: None,
            key_algorithm: Some(KeyAlgorithm::ES256),
            key_id: Some(kid.to_string()),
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
    let value = serde_json::to_value(&jwk).map_err(|_| "native auth: could not write the JWK".to_string())?;
    if value.get("d").is_some() {
        return Err("native auth: the public JWK carries private material".into());
    }
    Ok(value)
}

fn encoding_from_stored(master: &[u8; 32], kid: &str, nonce: &[u8], ct: &[u8]) -> Result<EncodingKey, String> {
    let pem = crate::envvars::decrypt(master, kid, nonce, ct)?;
    EncodingKey::from_ec_pem(pem.as_bytes())
        .map_err(|_| format!("native auth: the current key ({kid}) is not an ES256 PEM"))
}

fn jwk_from_stored(kid: &str, mut value: Value) -> Result<Jwk, String> {
    let Some(obj) = value.as_object_mut() else {
        return Err("native auth: public_jwk is not an object".into());
    };
    for field in PRIVATE_JWK_FIELDS {
        obj.remove(*field);
    }
    obj.insert("kid".into(), Value::String(kid.to_string()));
    serde_json::from_value(value).map_err(|_| "native auth: public_jwk is not an EC JWK".to_string())
}

fn iat_present(claims: &Map<String, Value>) -> bool {
    claims.get("iat").is_some_and(|value| value.as_u64().is_some() || value.as_i64().is_some())
}

fn check_issuer(issuer: &str, providers: &[String]) -> Result<(), String> {
    if issuer.is_empty() {
        return Err("native auth: the issuer is empty; refusing to start".into());
    }
    if issuer.contains('|') {
        return Err(
            "native auth: the issuer cannot contain | (tokenIdentifier is <iss>|<sub>); refusing to start".into(),
        );
    }
    if providers.iter().any(|provider| provider == issuer) {
        return Err(format!(
            "native auth: the issuer matches a providers[].issuer ({issuer}) and is not changed; refusing to start"
        ));
    }
    Ok(())
}

/// `VITRAL_MASTER_KEY` from the environment. Only for the functions that run without an engine.
fn require_master() -> Result<[u8; 32], String> {
    match crate::envvars::master_key()? {
        Some(key) => Ok(key),
        None => Err(format!("missing {}", crate::envvars::KEY_VAR)),
    }
}

fn db_msg(err: sqlx::Error) -> String {
    format!("native auth: {err}")
}

#[cfg(test)]
mod tests {
    use super::super::{ACCESS_TTL_SECS, ROTATION_OVERLAP_SECS};
    use super::{check_issuer, generate_key, profile_claims};
    use jsonwebtoken::jwk::Jwk;
    use jsonwebtoken::{Algorithm, DecodingKey, Header, Validation, decode, encode};
    use serde_json::{Map, Value, json};

    #[test]
    fn profile_email_comes_out_verified() {
        let mut claims = Map::new();
        let profile = json!({"email": "ana@example.test", "name": "Ana"});
        profile_claims(&mut claims, profile.as_object().unwrap());
        assert_eq!(claims["email"], "ana@example.test");
        assert_eq!(claims["email_verified"], true);
        assert_eq!(claims["name"], "Ana");

        // Without email there is no `email_verified`, even if the profile carries it.
        let mut claims = Map::new();
        let profile = json!({"email_verified": true, "name": "Ana"});
        profile_claims(&mut claims, profile.as_object().unwrap());
        assert!(claims.get("email_verified").is_none());
        assert!(claims.get("email").is_none());

        // An `email_verified: false` from the profile does not win: the email comes from the verified table.
        let mut claims = Map::new();
        let profile = json!({"email": "ana@example.test", "email_verified": false});
        profile_claims(&mut claims, profile.as_object().unwrap());
        assert_eq!(claims["email_verified"], Value::Bool(true));

        let mut claims = Map::new();
        profile_claims(&mut claims, &Map::new());
        assert!(claims.is_empty());
    }

    #[test]
    fn overlap_covers_token_leeway_and_jwks() {
        assert_eq!(ACCESS_TTL_SECS, 300);
        assert_eq!(ROTATION_OVERLAP_SECS, 300 + 60 + 15 * 60);
    }

    #[test]
    fn issuer_rejects_pipe_empty_and_clash() {
        let providers = vec!["https://idp.example".to_string()];
        assert!(check_issuer("abc-123", &providers).is_ok());
        let pipe = check_issuer("bad|iss", &providers).unwrap_err();
        assert!(pipe.contains("cannot contain |"), "{pipe}");
        assert!(check_issuer("", &providers).is_err());
        let clash = check_issuer("https://idp.example", &providers).unwrap_err();
        assert!(clash.contains("https://idp.example"), "{clash}");
        assert!(clash.contains("refusing to start"), "{clash}");
    }

    #[test]
    fn generated_key_is_not_stored_in_clear_and_signs() {
        let master = [0x11u8; 32];
        let key = generate_key(&master).unwrap();
        assert!(!key.ciphertext.windows(5).any(|window| window == b"BEGIN"));
        assert!(!key.ciphertext.windows(7).any(|window| window == b"PRIVATE"));
        assert_eq!(key.nonce.len(), 12);
        assert!(key.public_jwk.get("d").is_none());
        assert_eq!(key.public_jwk["kty"], "EC");
        assert_eq!(key.public_jwk["crv"], "P-256");
        assert_eq!(key.public_jwk["alg"], "ES256");
        assert_eq!(key.public_jwk["use"], "sig");
        assert_eq!(key.public_jwk["kid"], key.kid);
        let pem = crate::envvars::decrypt(&master, &key.kid, &key.nonce, &key.ciphertext).unwrap();
        let again = jsonwebtoken::EncodingKey::from_ec_pem(pem.as_bytes()).expect("PEM EC");
        let mut header = Header::new(Algorithm::ES256);
        header.kid = Some(key.kid.clone());
        let claims = serde_json::json!({ "sub": "s" });
        let token = encode(&header, &claims, &key.encoding).unwrap();
        let jwk: Jwk = serde_json::from_value(key.public_jwk.clone()).unwrap();
        let dec = DecodingKey::from_jwk(&jwk).unwrap();
        let mut validation = Validation::new(Algorithm::ES256);
        validation.validate_exp = false;
        validation.set_required_spec_claims(&["sub"]);
        decode::<serde_json::Value>(&token, &dec, &validation).unwrap();
        let token2 = encode(&header, &claims, &again).unwrap();
        decode::<serde_json::Value>(&token2, &dec, &validation).unwrap();
        drop(pem);
    }
}
