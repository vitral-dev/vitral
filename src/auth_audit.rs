//! `auth_audit` rows. Append-only by convention: there is no update or delete
//! except the retention sweep. `meta` does not carry secrets, emails, codes, or tokens.
//! Key rotation and session revocation write through here, inside their transaction.
//! Password sign-up uses the same helper. It does not open its own transaction.

use serde_json::Value;
use sqlx::PgPool;

/// How long rows are kept. Same idea as `admin_audit` (90 days). It is not an environment variable.
pub const RETENTION_DAYS: i64 = 90;

const SWEEP_BATCH: i64 = 5000;
const MAX_USER_LEN: usize = 256;
const MAX_SESSION_LEN: usize = 128;
const MAX_META_BYTES: usize = 512;
const MAX_DEPTH: u32 = 4;
const MAX_NODES: u32 = 32;
const MAX_KEYS: usize = 16;
const MAX_ARRAY: usize = 8;
const MAX_STRING: usize = 64;

/// Key segments (separated by `_`) that cannot appear in `meta`.
const SECRET_SEGMENTS: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "token",
    "code",
    "phc",
    "email",
    "otp",
    "totp",
    "authorization",
    "cookie",
    "refresh",
    "verifier",
    "nonce",
    "hash",
    "credential",
    "bearer",
];

/// Events accepted by `auth_audit_event_ok`. Do not add names without migrating the check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    SignInSuccess,
    SignInFailure,
    PasswordChange,
    FactorAdd,
    FactorRemove,
    Revocation,
    KeyRotation,
    AdminAction,
    Import,
}

impl Event {
    pub const ALL: [Event; 9] = [
        Event::SignInSuccess,
        Event::SignInFailure,
        Event::PasswordChange,
        Event::FactorAdd,
        Event::FactorRemove,
        Event::Revocation,
        Event::KeyRotation,
        Event::AdminAction,
        Event::Import,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SignInSuccess => "sign_in_success",
            Self::SignInFailure => "sign_in_failure",
            Self::PasswordChange => "password_change",
            Self::FactorAdd => "factor_add",
            Self::FactorRemove => "factor_remove",
            Self::Revocation => "revocation",
            Self::KeyRotation => "key_rotation",
            Self::AdminAction => "admin_action",
            Self::Import => "import",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditErr {
    InvalidMeta,
    InvalidRef,
    Internal,
}

impl AuditErr {
    pub const fn message(self) -> &'static str {
        match self {
            Self::InvalidMeta => "invalid meta",
            Self::InvalidRef => "invalid reference",
            Self::Internal => "internal error",
        }
    }
}

impl std::fmt::Display for AuditErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

/// Inserts a row. `user_id` and `session_id` are optional. `meta` must be an object
/// without secrets. It does not return the id: a `?` cannot slip through as a commit id.
/// The caller picks the executor (the rotation or revocation transaction, or the pool).
pub async fn append<'e, E>(
    executor: E,
    event: Event,
    user_id: Option<&str>,
    session_id: Option<&str>,
    meta: &Value,
) -> Result<(), AuditErr>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    if !meta_ok(meta) {
        eprintln!("vitral: auth audit: meta rejected");
        return Err(AuditErr::InvalidMeta);
    }
    if !ref_ok(user_id, MAX_USER_LEN, true) || !ref_ok(session_id, MAX_SESSION_LEN, false) {
        eprintln!("vitral: auth audit: invalid reference");
        return Err(AuditErr::InvalidRef);
    }
    if event == Event::SignInFailure {
        // Before the INSERT: the alert still counts it if the row cannot be written.
        crate::metrics::bump(crate::metrics::Counter::AuthSignInFailures, 1);
    }
    sqlx::query(
        "INSERT INTO auth_audit (event, user_id, session_id, meta) VALUES ($1, $2, $3, $4)",
    )
    .bind(event.as_str())
    .bind(user_id)
    .bind(session_id)
    .bind(sqlx::types::Json(meta))
    .execute(executor)
    .await
    .map_err(|_| {
        eprintln!("vitral: auth audit: database error");
        AuditErr::Internal
    })?;
    Ok(())
}

/// One `revocation` row per session, for a revocation that covers every user. Same table and same
/// rules as [`append`], in one statement. `users` and `sids` go in pairs.
pub(crate) async fn append_revocations(
    conn: &mut sqlx::PgConnection,
    users: &[String],
    sids: &[String],
    meta: &Value,
) -> Result<(), sqlx::Error> {
    debug_assert!(meta_ok(meta));
    sqlx::query(
        "INSERT INTO auth_audit (event, user_id, session_id, meta) \
         SELECT $1, pair.user_id, pair.sid, $4 FROM unnest($2::text[], $3::text[]) AS pair(user_id, sid)",
    )
    .bind(Event::Revocation.as_str())
    .bind(users)
    .bind(sids)
    .bind(sqlx::types::Json(meta))
    .execute(conn)
    .await?;
    Ok(())
}

/// Deletes a batch of rows older than [`RETENTION_DAYS`]. The next hour continues if any are left.
pub async fn sweep(pool: &PgPool) -> Result<u64, String> {
    let done = sqlx::query(
        "DELETE FROM auth_audit WHERE id IN ( \
            SELECT id FROM auth_audit \
            WHERE at < now() - make_interval(days => $1::int) \
            ORDER BY at \
            LIMIT $2)",
    )
    .bind(RETENTION_DAYS as i32)
    .bind(SWEEP_BATCH)
    .execute(pool)
    .await
    .map_err(|_| "database error".to_string())?
    .rows_affected();
    if done > 0 {
        eprintln!("auth audit sweep: {done} rows");
    }
    Ok(done)
}

/// `user_id` accepts `@` (the same rule as a session). `session_id` is the `sid`:
/// ascii, hyphen or underscore, up to 128.
fn ref_ok(value: Option<&str>, max: usize, user: bool) -> bool {
    let Some(value) = value else {
        return true;
    };
    if value.is_empty() || value.len() > max {
        return false;
    }
    if user {
        !value.chars().any(|ch| ch.is_control() || ch.is_whitespace())
    } else {
        value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    }
}

fn meta_ok(meta: &Value) -> bool {
    if !meta.is_object() {
        return false;
    }
    let Ok(bytes) = serde_json::to_vec(meta) else {
        return false;
    };
    if bytes.len() > MAX_META_BYTES {
        return false;
    }
    let mut nodes = 0u32;
    walk(meta, 1, &mut nodes)
}

fn walk(value: &Value, depth: u32, nodes: &mut u32) -> bool {
    if depth > MAX_DEPTH || *nodes >= MAX_NODES {
        return false;
    }
    *nodes += 1;
    match value {
        Value::Object(map) => {
            if map.len() > MAX_KEYS {
                return false;
            }
            for (key, child) in map {
                if !key_ok(key) || !walk(child, depth + 1, nodes) {
                    return false;
                }
            }
            true
        }
        Value::Array(items) => {
            if items.len() > MAX_ARRAY {
                return false;
            }
            items.iter().all(|child| walk(child, depth + 1, nodes))
        }
        Value::String(text) => string_ok(text),
        Value::Number(_) | Value::Bool(_) | Value::Null => true,
    }
}

fn key_ok(key: &str) -> bool {
    if key.is_empty() || key.len() > MAX_STRING {
        return false;
    }
    let lower = key.to_ascii_lowercase();
    if secret_segment(&lower) {
        return false;
    }
    lower.split('_').all(|segment| !segment.is_empty() && !secret_segment(segment))
}

fn secret_segment(segment: &str) -> bool {
    SECRET_SEGMENTS.contains(&segment)
}

fn string_ok(value: &str) -> bool {
    if value.len() > MAX_STRING || value.chars().any(|ch| ch.is_control() || ch == '@') {
        return false;
    }
    // A short code (OTP) fits in a string of digits. A `kid` is not only digits.
    !(value.len() >= 4 && value.bytes().all(|byte| byte.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn events_match_the_check() {
        let names = [
            "sign_in_success",
            "sign_in_failure",
            "password_change",
            "factor_add",
            "factor_remove",
            "revocation",
            "key_rotation",
            "admin_action",
            "import",
        ];
        assert_eq!(Event::ALL.len(), names.len());
        for (event, name) in Event::ALL.iter().zip(names) {
            assert_eq!(event.as_str(), name);
        }
    }

    #[test]
    fn retention_is_ninety_days() {
        assert_eq!(RETENTION_DAYS, 90);
    }

    #[test]
    fn meta_accepts_kid_and_rejects_secrets() {
        assert!(meta_ok(&json!({})));
        assert!(meta_ok(&json!({
            "kid": "AbCdEf0123456789_-abcd",
            "previous_kid": "ZzYyXx0123456789_-wxyz"
        })));
        assert!(meta_ok(&json!({ "reason": "miss" })));
        assert!(!meta_ok(&json!("text")));
        assert!(!meta_ok(&json!({ "password": "x" })));
        assert!(!meta_ok(&json!({ "token": "x" })));
        assert!(!meta_ok(&json!({ "code": "x" })));
        assert!(!meta_ok(&json!({ "email": "x" })));
        assert!(!meta_ok(&json!({ "user_email": "x" })));
        assert!(!meta_ok(&json!({ "token_hash": "x" })));
        assert!(!meta_ok(&json!({ "nested": { "secret": "x" } })));
        assert!(!meta_ok(&json!({ "note": "a@b.c" })));
        assert!(!meta_ok(&json!({ "note": "1234" })));
        assert!(meta_ok(&json!({ "note": "123" })));
        assert!(!meta_ok(&json!({ "note": "a".repeat(65) })));
        assert!(!meta_ok(&json!({ "note": "line\n" })));
        assert!(meta_ok(&json!({ "encode": "abc" })));
        let wide: Vec<_> = (0..9).map(|n| json!(format!("v{n}"))).collect();
        assert!(!meta_ok(&json!({ "ids": wide })));
    }

    #[test]
    fn reference_follows_session_rule() {
        assert!(ref_ok(None, MAX_USER_LEN, true));
        assert!(ref_ok(Some("user_1"), MAX_USER_LEN, true));
        assert!(ref_ok(Some("user@example.com"), MAX_USER_LEN, true));
        assert!(!ref_ok(Some("with space"), MAX_USER_LEN, true));
        assert!(!ref_ok(Some(""), MAX_USER_LEN, true));
        assert!(ref_ok(Some(&"a".repeat(256)), MAX_USER_LEN, true));
        assert!(!ref_ok(Some(&"a".repeat(257)), MAX_USER_LEN, true));
        assert!(ref_ok(Some("ab12"), MAX_SESSION_LEN, false));
        assert!(!ref_ok(Some("sid with space"), MAX_SESSION_LEN, false));
        assert!(!ref_ok(Some(&"a".repeat(129)), MAX_SESSION_LEN, false));
    }
}
