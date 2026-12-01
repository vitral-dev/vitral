//! `vak_` keys for the data browser. The plaintext is returned only once, in `create`.
//! The database stores the SHA-256. Neither `Debug` nor errors include the key or the hash.
//!
//! Table `admin_keys`, separate from `api_keys`: a `vak_` does not authenticate `POST /api/query` or
//! `POST /api/mutation`, and a `vtk_` does not come out of `authenticate`. There is no cache: revocation
//! is visible on the next request, without a restart.

use chrono::{DateTime, Utc};
use rand::RngCore;
use rand::rngs::OsRng;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use subtle::ConstantTimeEq;

pub const KEY_PREFIX: &str = "vak_";
const MARK: &str = KEY_PREFIX;
const KEY_BYTES: usize = 32;
const FINGERPRINT_HEX: usize = 8;
/// A longer header is not hashed in full: it is not a key and must not cost CPU.
const MAX_PRESENTED: usize = 256;

pub const SCOPE_READ: &str = "data:read";
pub const SCOPE_WRITE: &str = "data:write";
/// `/admin/auth/*` and the browser's redacted view (`_auth.users`, `_auth.sessions`).
/// It does not read documents and writes nothing to `documents`.
pub const SCOPE_AUTH_ADMIN: &str = "auth:admin";

/// Error texts from `create` and `revoke`. `/admin/admin-keys` maps them to an HTTP status.
pub const ERR_INVALID_NAME: &str = "invalid name";
pub const ERR_INVALID_SCOPE: &str = "invalid scope";
pub const ERR_NAME_TAKEN: &str = "an active key with that name already exists";
pub const ERR_NOT_FOUND: &str = "does not exist";
pub const ERR_AMBIGUOUS: &str = "matches one key's id and another key's name";

/// Scope of a `vak_`. `data:read` and `data:write` read documents under `/admin/data/*`;
/// `data:write` also writes when the switch is on. `auth:admin` opens `/admin/auth/*`
/// and the redacted view, nothing else. A key has exactly one. None of them opens the rest of `/admin`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    DataRead,
    DataWrite,
    AuthAdmin,
}

impl Scope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DataRead => SCOPE_READ,
            Self::DataWrite => SCOPE_WRITE,
            Self::AuthAdmin => SCOPE_AUTH_ADMIN,
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            SCOPE_READ => Some(Self::DataRead),
            SCOPE_WRITE => Some(Self::DataWrite),
            SCOPE_AUTH_ADMIN => Some(Self::AuthAdmin),
            _ => None,
        }
    }

    /// `data:read` and `data:write` read documents. `auth:admin` does not.
    pub fn allows_read(self) -> bool {
        matches!(self, Self::DataRead | Self::DataWrite)
    }

    /// Only `auth:admin`. A data scope does not manage users.
    pub fn allows_auth_admin(self) -> bool {
        matches!(self, Self::AuthAdmin)
    }
}

/// Freshly created key. `plaintext` is printed once and never shown again.
pub struct IssuedKey {
    pub id: String,
    pub name: String,
    pub prefix: String,
    pub scopes: Vec<String>,
    pub plaintext: String,
}

impl std::fmt::Debug for IssuedKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IssuedKey")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("prefix", &self.prefix)
            .field("scopes", &self.scopes)
            .field("plaintext", &"<redacted>")
            .finish()
    }
}

/// Visible row. It does not carry the hash.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct KeyInfo {
    pub id: String,
    pub name: String,
    pub prefix: String,
    pub scopes: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub revoked_at: Option<DateTime<Utc>>,
}

/// Active key. Used by the `/admin/data/*` extractor. No hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthenticatedKey {
    pub id: String,
    pub name: String,
    pub scopes: Vec<Scope>,
}

#[derive(Debug)]
pub enum AuthError {
    Unauthorized,
    Unavailable,
}

#[derive(sqlx::FromRow)]
struct HashRow {
    id: String,
    name: String,
    key_hash: String,
    scopes: Vec<String>,
    revoked: bool,
}

impl std::fmt::Debug for HashRow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HashRow")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("key_hash", &"<redacted>")
            .field("revoked", &self.revoked)
            .finish()
    }
}

/// `scope` is exactly `data:read`, `data:write` or `auth:admin`. The name is 1–64 chars of `[A-Za-z0-9_.-]`.
pub async fn create(pool: &PgPool, name: &str, scope: &str) -> Result<IssuedKey, String> {
    if !valid_name(name) {
        return Err(ERR_INVALID_NAME.into());
    }
    let Some(parsed) = Scope::parse(scope) else {
        return Err(ERR_INVALID_SCOPE.into());
    };
    let scopes = vec![parsed.as_str().to_string()];
    let (plaintext, prefix) = generate_plaintext();
    let id = ulid::Ulid::new().to_string();
    let hash = hex_encode(&sha256(plaintext.as_bytes()));
    let inserted = sqlx::query_as::<_, KeyInfo>(
        "INSERT INTO admin_keys (id, name, scopes, prefix, key_hash) \
         VALUES ($1, $2, $3, $4, $5) \
         RETURNING id, name, prefix, scopes, created_at, revoked_at",
    )
    .bind(&id)
    .bind(name)
    .bind(&scopes)
    .bind(&prefix)
    .bind(&hash)
    .fetch_one(pool)
    .await;
    // `plaintext` and `hash` stay out of the message.
    let row = match inserted {
        Ok(row) => row,
        Err(err) if active_name_conflict(&err) => return Err(ERR_NAME_TAKEN.into()),
        Err(_) => return Err("could not create the key".into()),
    };
    Ok(IssuedKey {
        id: row.id,
        name: row.name,
        prefix: row.prefix,
        scopes: row.scopes,
        plaintext,
    })
}

pub async fn list(pool: &PgPool) -> Result<Vec<KeyInfo>, String> {
    sqlx::query_as::<_, KeyInfo>(
        "SELECT id, name, prefix, scopes, created_at, revoked_at \
         FROM admin_keys ORDER BY created_at ASC, id ASC",
    )
    .fetch_all(pool)
    .await
    .map_err(|_| "could not list the keys".into())
}

/// Revokes by id or by active name. If it was already revoked, the date does not change.
/// There is no `NOTIFY`: every `/admin/data/*` request reads `revoked_at`.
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
        "UPDATE admin_keys SET revoked_at = coalesce(revoked_at, now()) WHERE id = $1 \
         RETURNING id, name, prefix, scopes, created_at, revoked_at",
    )
    .bind(&target.id)
    .fetch_optional(pool)
    .await
    .map_err(|_| "could not revoke the key".to_string())?;
    updated.ok_or_else(|| ERR_NOT_FOUND.to_string())
}

/// Looks up by hash in `admin_keys` and compares the digest in constant time.
/// It does not distinguish a missing, bad or revoked key. A `vtk_` is not even looked up: the
/// `vak_` prefix is not the secret (it is the key family). The secret is the body, and
/// only its SHA-256 is compared.
pub async fn authenticate(pool: &PgPool, presented: &str) -> Result<AuthenticatedKey, AuthError> {
    let digest = if presented.len() > MAX_PRESENTED {
        [0u8; 32]
    } else {
        sha256(presented.as_bytes())
    };
    if presented.len() > MAX_PRESENTED || !has_prefix(presented) {
        return Err(AuthError::Unauthorized);
    }
    let hex = hex_encode(&digest);
    let row = sqlx::query_as::<_, HashRow>(
        "SELECT id, name, key_hash, scopes, (revoked_at IS NOT NULL) AS revoked \
         FROM admin_keys WHERE key_hash = $1",
    )
    .bind(&hex)
    .fetch_optional(pool)
    .await
    .map_err(|_| AuthError::Unavailable)?;
    let stored = row
        .as_ref()
        .and_then(|row| decode_hex_32(&row.key_hash))
        .unwrap_or_default();
    // `&` on bool does not short-circuit: timing does not reveal whether the row was missing, did not match, or was revoked.
    let equal = bool::from(digest.ct_eq(&stored));
    let present = row.is_some();
    let revoked = row.as_ref().is_some_and(|row| row.revoked);
    let ok = equal & present & !revoked;
    if !ok {
        return Err(AuthError::Unauthorized);
    }
    let row = row.ok_or(AuthError::Unauthorized)?;
    // Each route checks its own scope. Here we only require the row to carry known scopes.
    let scopes = match parse_scopes(&row.scopes) {
        Some(scopes) if !scopes.is_empty() => scopes,
        _ => return Err(AuthError::Unauthorized),
    };
    Ok(AuthenticatedKey {
        id: row.id,
        name: row.name,
        scopes,
    })
}

fn parse_scopes(raw: &[String]) -> Option<Vec<Scope>> {
    let mut out = Vec::with_capacity(raw.len());
    for item in raw {
        out.push(Scope::parse(item)?);
    }
    Some(out)
}

fn valid_name(name: &str) -> bool {
    let len = name.chars().count();
    (1..=64).contains(&len)
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.')
}

/// Public `vak_` prefix. It does not compare the body.
fn has_prefix(presented: &str) -> bool {
    presented.starts_with(KEY_PREFIX) && presented.len() > KEY_PREFIX.len()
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
    db.constraint() == Some("admin_keys_active_name")
}

async fn fetch_by_id(pool: &PgPool, id: &str) -> Result<Option<KeyInfo>, String> {
    sqlx::query_as::<_, KeyInfo>(
        "SELECT id, name, prefix, scopes, created_at, revoked_at FROM admin_keys WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(|_| "could not revoke the key".to_string())
}

async fn fetch_active_by_name(pool: &PgPool, name: &str) -> Result<Option<KeyInfo>, String> {
    sqlx::query_as::<_, KeyInfo>(
        "SELECT id, name, prefix, scopes, created_at, revoked_at \
         FROM admin_keys WHERE name = $1 AND revoked_at IS NULL",
    )
    .bind(name)
    .fetch_optional(pool)
    .await
    .map_err(|_| "could not revoke the key".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_vak_and_32_bytes_in_hex() {
        let (plain, prefix) = generate_plaintext();
        assert!(plain.starts_with("vak_"));
        assert_eq!(plain.len(), 4 + 64);
        assert!(plain[4..].bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_eq!(prefix, plain[..12]);
        let (other, _) = generate_plaintext();
        assert_ne!(plain, other);
        let debug = format!(
            "{:?}",
            IssuedKey {
                id: "id".into(),
                name: "browser".into(),
                prefix: prefix.clone(),
                scopes: vec!["data:read".into()],
                plaintext: plain.clone(),
            }
        );
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains(&plain));
    }

    #[test]
    fn scope_is_data_read_data_write_or_auth_admin() {
        assert_eq!(Scope::parse("data:read"), Some(Scope::DataRead));
        assert_eq!(Scope::parse("data:write"), Some(Scope::DataWrite));
        assert_eq!(Scope::parse("auth:admin"), Some(Scope::AuthAdmin));
        assert_eq!(Scope::AuthAdmin.as_str(), "auth:admin");
        assert!(Scope::DataRead.allows_read());
        assert!(Scope::DataWrite.allows_read());
        assert!(!Scope::AuthAdmin.allows_read());
        assert!(Scope::AuthAdmin.allows_auth_admin());
        assert!(!Scope::DataRead.allows_auth_admin());
        assert!(!Scope::DataWrite.allows_auth_admin());
        for bad in [
            "AUTH:ADMIN",
            "auth:admin ",
            "auth",
            "auth:read",
            "read",
            "write",
            "data:admin",
            "DATA:READ",
            "data:read ",
            "",
            "vak_",
        ] {
            assert_eq!(Scope::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn name_follows_server_key_rules() {
        assert!(valid_name("browser-read"));
        assert!(valid_name("a"));
        assert!(valid_name(&"a".repeat(64)));
        assert!(valid_name("vak_"));
        assert!(!valid_name(""));
        assert!(!valid_name("with space"));
        assert!(!valid_name("café"));
        assert!(!valid_name(&"a".repeat(65)));
        assert!(!valid_name("a/b"));
    }

    #[test]
    fn vtk_does_not_have_vak_prefix() {
        assert!(!has_prefix("vtk_0123456789abcdef"));
        assert!(!has_prefix("vak_"));
        assert!(!has_prefix(""));
        assert!(has_prefix("vak_ab"));
    }
}
