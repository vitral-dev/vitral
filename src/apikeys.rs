//! HTTP API keys. The key text is shown only once, in `create`.
//! The database keeps only the SHA-256. Neither `Debug` nor the errors include the key or the hash.

use chrono::{DateTime, Utc};
use rand::RngCore;
use rand::rngs::OsRng;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use subtle::ConstantTimeEq;

pub const KEY_PREFIX: &str = "vtk_";
const MARK: &str = KEY_PREFIX;

/// The text looks like a server key (`vtk_`), not a JWT or a `vak_`.
pub fn is_server_key(token: &str) -> bool {
    token.starts_with(KEY_PREFIX)
}
const KEY_BYTES: usize = 32;
const FINGERPRINT_HEX: usize = 8;
/// A longer header is not hashed in full: it is not a key and must not cost CPU.
const MAX_PRESENTED: usize = 256;

/// Freshly created key. `plaintext` is printed once and never shown again.
pub struct IssuedKey {
    pub id: String,
    pub project: String,
    pub name: String,
    pub prefix: String,
    pub plaintext: String,
}

impl std::fmt::Debug for IssuedKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IssuedKey")
            .field("id", &self.id)
            .field("project", &self.project)
            .field("name", &self.name)
            .field("prefix", &self.prefix)
            .field("plaintext", &"<redacted>")
            .finish()
    }
}

/// Visible row. It does not carry the hash.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct KeyInfo {
    pub id: String,
    pub project: String,
    pub name: String,
    pub prefix: String,
    pub tenant_id: Option<String>,
    pub created_at: DateTime<Utc>,
    pub revoked_at: Option<DateTime<Utc>>,
    pub last_used_at: Option<DateTime<Utc>>,
}

/// `NOTIFY` channel that tells processes a key was revoked.
pub const REVOKED_CHANNEL: &str = "keys_revoked";

/// Error texts from `create_scoped` and `revoke`. `/admin/keys` maps them to an HTTP status.
pub const ERR_INVALID_NAME: &str = "invalid name";
pub const ERR_INVALID_TENANT: &str = "invalid tenant";
pub const ERR_NAME_TAKEN: &str = "an active key with that name already exists";
pub const ERR_NOT_FOUND: &str = "does not exist";
pub const ERR_AMBIGUOUS: &str = "matches one key's id and another key's name";

#[derive(Debug)]
pub enum AuthError {
    Unauthorized,
    Unavailable,
}

#[derive(sqlx::FromRow)]
struct HashRow {
    id: String,
    key_hash: String,
    revoked: bool,
    tenant_id: Option<String>,
}

impl std::fmt::Debug for HashRow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HashRow")
            .field("id", &self.id)
            .field("key_hash", &"<redacted>")
            .field("revoked", &self.revoked)
            .finish()
    }
}

pub async fn create(pool: &PgPool, name: &str) -> Result<IssuedKey, String> {
    create_scoped(pool, name, None).await
}

/// Key limited to one tenant: `ctx.auth.requireMember` only lets it through in that tenant.
pub async fn create_scoped(
    pool: &PgPool,
    name: &str,
    tenant: Option<&str>,
) -> Result<IssuedKey, String> {
    if !valid_name(name) {
        return Err(ERR_INVALID_NAME.into());
    }
    if tenant.is_some_and(|t| !valid_name(t)) {
        return Err(ERR_INVALID_TENANT.into());
    }
    let (plaintext, prefix) = generate_plaintext();
    let id = ulid::Ulid::new().to_string();
    let hash = hex_encode(&sha256(plaintext.as_bytes()));
    let inserted = sqlx::query_as::<_, KeyInfo>(
        "INSERT INTO api_keys (id, project, name, prefix, key_hash, tenant_id) \
         VALUES ($1, current_database(), $2, $3, $4, $5) \
         RETURNING id, project, name, prefix, tenant_id, created_at, revoked_at, last_used_at",
    )
    .bind(&id)
    .bind(name)
    .bind(&prefix)
    .bind(&hash)
    .bind(tenant)
    .fetch_one(pool)
    .await;
    // `plaintext` and `hash` stay out of the message.
    let row = match inserted {
        Ok(row) => row,
        Err(err) if active_name_conflict(&err) => {
            return Err(ERR_NAME_TAKEN.into());
        }
        Err(_) => return Err("could not create the key".into()),
    };
    Ok(IssuedKey {
        id: row.id,
        project: row.project,
        name: row.name,
        prefix: row.prefix,
        plaintext,
    })
}

pub async fn list(pool: &PgPool) -> Result<Vec<KeyInfo>, String> {
    sqlx::query_as::<_, KeyInfo>(
        "SELECT id, project, name, prefix, tenant_id, created_at, revoked_at, last_used_at \
         FROM api_keys ORDER BY created_at ASC, id ASC",
    )
    .fetch_all(pool)
    .await
    .map_err(|_| "could not list the keys".into())
}

/// Revokes by id or by active name. If it was already revoked, the date does not change.
pub async fn revoke(pool: &PgPool, name_or_id: &str) -> Result<KeyInfo, String> {
    if name_or_id.is_empty() {
        return Err(ERR_NOT_FOUND.into());
    }
    let by_id = fetch_by_id(pool, name_or_id).await?;
    let by_name = fetch_active_by_name(pool, name_or_id).await?;
    let target = match (by_id, by_name) {
        (Some(id_row), Some(name_row)) if id_row.id != name_row.id => {
            return Err(ERR_AMBIGUOUS.into());
        }
        (Some(row), _) => row,
        (None, Some(row)) => row,
        (None, None) => return Err(ERR_NOT_FOUND.into()),
    };
    let updated = sqlx::query_as::<_, KeyInfo>(
        "UPDATE api_keys SET revoked_at = coalesce(revoked_at, now()) WHERE id = $1 \
         RETURNING id, project, name, prefix, tenant_id, created_at, revoked_at, last_used_at",
    )
    .bind(&target.id)
    .fetch_optional(pool)
    .await
    .map_err(|_| "could not revoke the key".to_string())?;
    // Open sockets cache the validation; this notice makes them check again right away.
    // If it fails, they check again anyway when WS_KEY_RECHECK_SECS expires.
    let _ = sqlx::query("SELECT pg_notify($1, '')").bind(REVOKED_CHANNEL).execute(pool).await;
    updated.ok_or_else(|| ERR_NOT_FOUND.to_string())
}

/// Looks up by hash and compares in constant time. It does not distinguish a missing, bad or revoked key.
/// `Ok(Some(tenant))` for a scoped key; `Ok(None)` for a project-wide one.
pub async fn authenticate(pool: &PgPool, presented: &str) -> Result<Option<String>, AuthError> {
    let digest = if presented.len() > MAX_PRESENTED {
        [0u8; 32]
    } else {
        sha256(presented.as_bytes())
    };
    let hex = hex_encode(&digest);
    let row = sqlx::query_as::<_, HashRow>(
        "SELECT id, key_hash, (revoked_at IS NOT NULL) AS revoked, tenant_id \
         FROM api_keys WHERE key_hash = $1",
    )
    .bind(&hex)
    .fetch_optional(pool)
    .await
    .map_err(|_| AuthError::Unavailable)?;
    let stored = row
        .as_ref()
        .and_then(|row| decode_hex_32(&row.key_hash))
        .unwrap_or_default();
    let equal = bool::from(digest.ct_eq(&stored));
    let Some(row) = row else {
        return Err(AuthError::Unauthorized);
    };
    if !equal || row.revoked {
        return Err(AuthError::Unauthorized);
    }
    // One write per key and window, not per request. Revocation was already checked above.
    sqlx::query(
        "UPDATE api_keys SET last_used_at = now() WHERE id = $1 AND revoked_at IS NULL \
         AND (last_used_at IS NULL OR last_used_at < now() - make_interval(secs => $2))",
    )
    .bind(&row.id)
    .bind(crate::limits::KEY_TOUCH_SECS as f64)
    .execute(pool)
    .await
    .map_err(|_| AuthError::Unavailable)?;
    Ok(row.tenant_id)
}

fn valid_name(name: &str) -> bool {
    let len = name.chars().count();
    (1..=64).contains(&len)
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.')
}

fn generate_plaintext() -> (String, String) {
    let mut bytes = [0u8; KEY_BYTES];
    let mut rng = OsRng;
    rng.fill_bytes(&mut bytes);
    let body = hex_encode(&bytes);
    let prefix = format!("{MARK}{}", &body[..FINGERPRINT_HEX]);
    let plaintext = format!("{MARK}{body}");
    (plaintext, prefix)
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(bytes);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0xf) as usize] as char);
    }
    out
}

fn decode_hex_32(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn active_name_conflict(err: &sqlx::Error) -> bool {
    let sqlx::Error::Database(db) = err else {
        return false;
    };
    db.constraint() == Some("api_keys_active_name")
}

async fn fetch_by_id(pool: &PgPool, id: &str) -> Result<Option<KeyInfo>, String> {
    sqlx::query_as::<_, KeyInfo>(
        "SELECT id, project, name, prefix, tenant_id, created_at, revoked_at, last_used_at \
         FROM api_keys WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(|_| "could not revoke the key".to_string())
}

async fn fetch_active_by_name(pool: &PgPool, name: &str) -> Result<Option<KeyInfo>, String> {
    sqlx::query_as::<_, KeyInfo>(
        "SELECT id, project, name, prefix, tenant_id, created_at, revoked_at, last_used_at \
         FROM api_keys WHERE name = $1 AND revoked_at IS NULL",
    )
    .bind(name)
    .fetch_optional(pool)
    .await
    .map_err(|_| "could not revoke the key".to_string())
}

#[cfg(test)]
mod prefix_tests {
    use super::*;

    #[test]
    fn server_key_is_recognized_by_its_prefix() {
        assert!(is_server_key("vtk_0123"));
        assert!(!is_server_key("vak_0123"));
        assert!(!is_server_key("other_0123"));
        assert!(!is_server_key("eyJhbGciOiJSUzI1NiJ9.x.y"));
        assert!(!is_server_key("vtk"));
    }
}
