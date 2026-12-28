//! Sessions and refresh tokens. The plaintext token is not stored, is not written to the log,
//! and does not enter `auth_audit.meta`. The `auth_sessions` row is written on create and on revoke:
//! a refresh only touches `auth_refresh_tokens`, so a liveness read does not wake the session.
//!
//! The same successor during the grace window lives in this process's memory (one replica). If the
//! process restarts inside the window, another successor is not issued and the session is not revoked.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use chrono::{DateTime, Utc};
use rand::RngCore;
use rand::rngs::OsRng;
use serde_json::{Map, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;

use crate::anno::Change;
use crate::auth::AuthConfig;
use crate::mutate::StepErr;
use crate::sequence::Kick;

/// Session lifetime from creation. A refresh does not rewrite `expires_at`.
pub const SESSION_LIFETIME_SECS: i64 = 30 * 24 * 60 * 60;
/// Inactivity, measured from `auth_refresh_tokens.last_used` when the refresh is presented.
pub const INACTIVITY_SECS: i64 = 30 * 24 * 60 * 60;
/// Window in which an already redeemed refresh returns the same successor.
pub const GRACE_SECS: i64 = 5;
/// Active sessions (`revoked_at` null and `expires_at` in the future) per user.
/// The next one fails: the oldest is not evicted.
pub const MAX_SESSIONS_PER_USER: i64 = 100;
/// Refresh tokens in the `issued` state at the same time, per session.
pub const MAX_ISSUED_REFRESH: i64 = 3;

/// Per-session lock. 7243001 is indexes, 7243002 crons, 7243003 views, 7243004 keys.
const SESSION_LOCK_CLASS: i32 = 7_243_005;
/// Per-user lock, taken only on create (for the cap of 100).
const USER_LOCK_CLASS: i32 = 7_243_006;

const MAX_USER_LEN: usize = 256;
const MAX_SESSION_ID_LEN: usize = 128;
const MAX_REFRESH_LEN: usize = 512;

type Tx<'a> = sqlx::Transaction<'a, sqlx::Postgres>;

/// Session creation input. A `None` `refresh_token` generates an opaque one.
pub struct NewSession {
    pub user_id: String,
    pub session_id: Option<String>,
    pub refresh_token: Option<String>,
}

/// Newly created session. The plaintext refresh is exposed through the method, and `Debug` redacts it.
pub struct CreatedSession {
    pub session_id: String,
    pub user_id: String,
    refresh_token: String,
}

impl CreatedSession {
    pub fn refresh_token(&self) -> &str {
        &self.refresh_token
    }
}

impl std::fmt::Debug for CreatedSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CreatedSession")
            .field("session_id", &self.session_id)
            .field("user_id", &self.user_id)
            .field("refresh_token", &"<redacted>")
            .finish()
    }
}

/// Token pair from an accepted refresh. Both strings are kept out of `Debug`.
pub struct Refreshed {
    access_token: String,
    refresh_token: String,
}

impl Refreshed {
    pub fn access_token(&self) -> &str {
        &self.access_token
    }

    pub fn refresh_token(&self) -> &str {
        &self.refresh_token
    }
}

impl std::fmt::Debug for Refreshed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Refreshed")
            .field("access_token", &"<redacted>")
            .field("refresh_token", &"<redacted>")
            .finish()
    }
}

/// A session the caller can list. No token and no hash.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct SessionInfo {
    pub id: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Live {
    Open,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionErr {
    Invalid,
    Inactive,
    NotLoggedIn,
    TooManySessions,
    TooManyRefresh,
    DuplicateSession,
    DuplicateRefresh,
    NotFound,
    BadInput,
    Internal,
}

impl SessionErr {
    pub fn message(&self) -> &'static str {
        match self {
            Self::Invalid => "invalid refresh",
            Self::Inactive => "session inactive",
            Self::NotLoggedIn => "NOT_LOGGED_IN",
            Self::TooManySessions => "too many sessions",
            Self::TooManyRefresh => "too many outstanding refresh tokens",
            Self::DuplicateSession => "duplicate session (23505)",
            Self::DuplicateRefresh => "duplicate refresh (23505)",
            Self::NotFound => "session not found",
            Self::BadInput => "invalid data",
            Self::Internal => "internal error",
        }
    }
}

impl std::fmt::Display for SessionErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

struct GraceEntry {
    successor: String,
    at: Instant,
}

#[derive(sqlx::FromRow)]
struct TokenRow {
    session_id: String,
    state: String,
    fresh: bool,
    in_grace: bool,
}

#[derive(sqlx::FromRow)]
struct SessionRow {
    user_id: String,
    open: bool,
    revoked: bool,
    disabled: bool,
}

/// Hex SHA-256 of the refresh text (the value stored in `token_hash`).
pub fn token_hash(token: &str) -> String {
    hex_encode(Sha256::digest(token.as_bytes()).as_slice())
}

pub async fn create_session(pool: &PgPool, user_id: &str) -> Result<CreatedSession, SessionErr> {
    create_session_with(
        pool,
        NewSession {
            user_id: user_id.to_string(),
            session_id: None,
            refresh_token: None,
        },
    )
    .await
}

pub async fn create_session_with(pool: &PgPool, new: NewSession) -> Result<CreatedSession, SessionErr> {
    let mut tx = pool.begin().await.map_err(map_db)?;
    let created = insert_new_session(&mut tx, new).await?;
    tx.commit().await.map_err(map_db)?;
    Ok(created)
}

/// Creates a session inside a transaction the caller commits. Used by sign-up verify,
/// which has to stay in the same transaction as `createUser`.
/// `create_session` still opens its own (sign-in and the session API).
pub(crate) async fn insert_new_session(tx: &mut Tx<'_>, new: NewSession) -> Result<CreatedSession, SessionErr> {
    if !valid_user(&new.user_id) {
        return Err(SessionErr::BadInput);
    }
    let session_id = match new.session_id {
        Some(sid) if valid_sid(&sid) => sid,
        Some(_) => return Err(SessionErr::BadInput),
        None => random_sid(),
    };
    let refresh_token = match new.refresh_token {
        Some(token) if acceptable_refresh(&token) => token,
        Some(_) => return Err(SessionErr::BadInput),
        None => random_refresh(),
    };
    // The session cap is per user; the refresh cap is per session. This order is never reversed.
    lock_class(tx, USER_LOCK_CLASS, &new.user_id).await?;
    // An admin disable takes this same lock (in `revoke_all_in`) after writing
    // `disabled_at`. Re-read here, under the lock: if the disable committed first, we see it and
    // create nothing; if it commits later, its session SELECT sees this one and revokes it. A plain
    // read, without `FOR SHARE`: the disable holds the `auth_users` row and waits for this lock.
    if user_disabled(&mut **tx, &new.user_id).await.map_err(map_db)? {
        return Err(SessionErr::NotLoggedIn);
    }
    let active: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM auth_sessions \
         WHERE user_id = $1 AND revoked_at IS NULL AND expires_at > now()",
    )
    .bind(&new.user_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(map_db)?;
    if active >= MAX_SESSIONS_PER_USER {
        return Err(SessionErr::TooManySessions);
    }
    sqlx::query(
        "INSERT INTO auth_sessions (id, user_id, expires_at) \
         VALUES ($1, $2, now() + ($3::bigint * interval '1 second'))",
    )
    .bind(&session_id)
    .bind(&new.user_id)
    .bind(SESSION_LIFETIME_SECS)
    .execute(&mut **tx)
    .await
    .map_err(|err| map_insert(err, SessionErr::DuplicateSession))?;
    lock_class(tx, SESSION_LOCK_CLASS, &session_id).await?;
    insert_issued(tx, &refresh_token, &session_id).await?;
    Ok(CreatedSession {
        session_id,
        user_id: new.user_id,
        refresh_token,
    })
}

/// Revokes every open session of the user, in id order, inside `tx`.
/// Each row that changes writes a commit. The caller commits and then sequences them.
pub(crate) async fn revoke_all_in(tx: &mut Tx<'_>, user_id: &str) -> Result<Vec<i64>, SessionErr> {
    revoke_except_in(tx, user_id, None).await
}

/// [`revoke_all_in`], except for the session `keep`, which stays open with its refresh tokens.
pub(crate) async fn revoke_others_in(tx: &mut Tx<'_>, user_id: &str, keep: &str) -> Result<Vec<i64>, SessionErr> {
    revoke_except_in(tx, user_id, Some(keep)).await
}

async fn revoke_except_in(tx: &mut Tx<'_>, user_id: &str, keep: Option<&str>) -> Result<Vec<i64>, SessionErr> {
    if !valid_user(user_id) {
        return Err(SessionErr::BadInput);
    }
    // The same lock as session creation, taken after the password UPDATE. Sign-in
    // takes the row (FOR SHARE) and then this lock, so waiting for it here cannot
    // deadlock, and the SELECT below sees the session that sign-in inserted.
    lock_class(tx, USER_LOCK_CLASS, user_id).await?;
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM auth_sessions \
         WHERE user_id = $1 AND revoked_at IS NULL AND ($2::text IS NULL OR id <> $2) ORDER BY id",
    )
    .bind(user_id)
    .bind(keep)
    .fetch_all(&mut **tx)
    .await
    .map_err(map_db)?;
    let mut commits = Vec::new();
    for sid in ids {
        lock_class(tx, SESSION_LOCK_CLASS, &sid).await?;
        if let Some(id) = revoke_open(tx, &sid, Some(user_id), None, false).await? {
            commits.push(id);
        }
    }
    Ok(commits)
}

/// Sessions per `commits` row when everyone is revoked at once.
const REVOKE_CHUNK: usize = 1000;

/// Revokes every open session of every user inside `tx`, for a compromised signing key. Returns how
/// many changed and the commits, which the caller numbers after committing.
///
/// The table lock waits for sign-ins that already inserted their session, so the UPDATE sees them,
/// and holds back the ones that have not: a session created after this commits is a new sign-in.
/// `Retry` is a deadlock (a refresh revoking a reused token locks in the other order) or in-flight
/// writes that did not finish within the lock timeout.
pub(crate) async fn revoke_everyone_in(tx: &mut Tx<'_>) -> Result<(usize, Vec<i64>), StepErr> {
    for sql in [
        "SET LOCAL lock_timeout = '5s'",
        "LOCK TABLE auth_sessions IN SHARE ROW EXCLUSIVE MODE",
    ] {
        sqlx::query(sql).execute(&mut **tx).await.map_err(step_err)?;
    }
    let rows: Vec<(String, String)> = sqlx::query_as(
        "UPDATE auth_sessions SET revoked_at = now() WHERE revoked_at IS NULL RETURNING id, user_id",
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(step_err)?;
    let meta = json!({ "reason": "emergency_rotation" });
    let mut commits = Vec::new();
    for chunk in rows.chunks(REVOKE_CHUNK) {
        let (sids, users): (Vec<String>, Vec<String>) = chunk.iter().cloned().unzip();
        sqlx::query("DELETE FROM auth_refresh_tokens WHERE session_id = ANY($1)")
            .bind(&sids)
            .execute(&mut **tx)
            .await
            .map_err(step_err)?;
        crate::auth_audit::append_revocations(tx, &users, &sids, &meta).await.map_err(step_err)?;
        let changes: Vec<Change> = sids.iter().map(|sid| revoked_change(sid)).collect();
        if let Some(id) = crate::mutate::write_commit(tx, &changes).await? {
            commits.push(id);
        }
    }
    Ok((rows.len(), commits))
}

fn step_err(err: sqlx::Error) -> StepErr {
    let code = err.as_database_error().and_then(|db| db.code());
    if matches!(code.as_deref(), Some("40001" | "40P01" | "55P03")) {
        StepErr::Retry
    } else {
        // Without the error: it may quote a value.
        StepErr::Internal("auth session: database error".into())
    }
}

/// The change that wakes the subscriptions of a revoked session.
fn revoked_change(sid: &str) -> Change {
    Change {
        table: "auth_sessions".into(),
        id: sid.to_string(),
        tenant_id: String::new(),
        before: Some(json!({"revokedAt": null})),
        after: Some(json!({"revokedAt": true})),
    }
}

/// Revokes a session from the admin API. Returns `false` if it was already revoked. With no row,
/// [`SessionErr::NotFound`]. The `admin_action` (`meta`, with the actor) goes in the same
/// transaction as the revocation, after the `revocation` event that [`revoke_open`] writes.
pub(crate) async fn revoke_by_admin(
    pool: &PgPool,
    kick: &Kick,
    sid: &str,
    meta: &serde_json::Value,
) -> Result<bool, SessionErr> {
    if !valid_sid(sid) {
        return Err(SessionErr::NotFound);
    }
    let mut tx = pool.begin().await.map_err(map_db)?;
    lock_class(&mut tx, SESSION_LOCK_CLASS, sid).await?;
    let row: Option<(String, bool)> = sqlx::query_as(
        "SELECT user_id, revoked_at IS NULL FROM auth_sessions WHERE id = $1",
    )
    .bind(sid)
    .fetch_optional(&mut *tx)
    .await
    .map_err(map_db)?;
    let Some((user_id, open)) = row else {
        return Err(SessionErr::NotFound);
    };
    let commit = if open {
        revoke_open(&mut tx, sid, Some(&user_id), None, false).await?
    } else {
        None
    };
    crate::auth_audit::append(
        &mut *tx,
        crate::auth_audit::Event::AdminAction,
        Some(user_id.as_str()),
        Some(sid),
        meta,
    )
    .await
    .map_err(|_| SessionErr::Internal)?;
    finish_revoke(pool, kick, tx, commit).await?;
    Ok(commit.is_some())
}

/// [`revoke_all_in`] for the admin API. The caller commits and sequences the commits.
pub(crate) async fn revoke_all_for_admin(tx: &mut Tx<'_>, user_id: &str) -> Result<Vec<i64>, SessionErr> {
    revoke_all_in(tx, user_id).await
}

/// The per-user creation lock (`7243006`). Import takes it after the email and
/// account lock (`7243008`), the same order as OAuth.
pub(crate) async fn lock_user(tx: &mut Tx<'_>, user_id: &str) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock($1, $2)")
        .bind(USER_LOCK_CLASS)
        .bind(crate::mutate::tenant_key(user_id))
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Another `issued` refresh for an existing session. Used by rotation and, in tests, to hit the cap.
pub async fn issue_refresh_token(pool: &PgPool, session_id: &str) -> Result<String, SessionErr> {
    if !valid_sid(session_id) {
        return Err(SessionErr::NotFound);
    }
    let mut tx = pool.begin().await.map_err(map_db)?;
    lock_class(&mut tx, SESSION_LOCK_CLASS, session_id).await?;
    let open = session_is_open(&mut tx, session_id).await?;
    if !open {
        return Err(SessionErr::NotLoggedIn);
    }
    let token = random_refresh();
    insert_issued(&mut tx, &token, session_id).await?;
    tx.commit().await.map_err(map_db)?;
    Ok(token)
}

pub async fn refresh(
    pool: &PgPool,
    auth: &AuthConfig,
    kick: &Kick,
    presented: &str,
) -> Result<Refreshed, SessionErr> {
    if !acceptable_refresh(presented) {
        return Err(SessionErr::Invalid);
    }
    let hash = token_hash(presented);
    let mut tx = pool.begin().await.map_err(map_db)?;
    let session_id: Option<String> = sqlx::query_scalar(
        "SELECT session_id FROM auth_refresh_tokens WHERE token_hash = $1",
    )
    .bind(&hash)
    .fetch_optional(&mut *tx)
    .await
    .map_err(map_db)?;
    let Some(session_id) = session_id else {
        return Err(SessionErr::Invalid);
    };
    // Session lock before the refresh row: revocation takes them in the same order.
    lock_class(&mut tx, SESSION_LOCK_CLASS, &session_id).await?;
    let row: Option<TokenRow> = sqlx::query_as(
        "SELECT session_id, state, \
            (last_used > now() - ($2::bigint * interval '1 second')) AS fresh, \
            (state = 'redeemed' AND redeemed_at IS NOT NULL \
                AND now() < redeemed_at + ($3::bigint * interval '1 second')) AS in_grace \
         FROM auth_refresh_tokens WHERE token_hash = $1 FOR UPDATE",
    )
    .bind(&hash)
    .bind(INACTIVITY_SECS)
    .bind(GRACE_SECS)
    .fetch_optional(&mut *tx)
    .await
    .map_err(map_db)?;
    let Some(row) = row else {
        return Err(SessionErr::Invalid);
    };
    let session = load_session(&mut tx, &row.session_id).await?;
    match row.state.as_str() {
        "spent" | "dropped" => {
            let commit = revoke_reuse(&mut tx, &row.session_id, &hash, false).await?;
            finish_revoke(pool, kick, tx, commit).await?;
            Err(SessionErr::NotLoggedIn)
        }
        "redeemed" if !row.in_grace => {
            let commit = revoke_reuse(&mut tx, &row.session_id, &hash, true).await?;
            finish_revoke(pool, kick, tx, commit).await?;
            Err(SessionErr::NotLoggedIn)
        }
        "redeemed" => grace_replay(auth, tx, &hash, &row.session_id, &session, row.fresh).await,
        "issued" => rotate_issued(auth, tx, &hash, &row.session_id, &session, row.fresh).await,
        _ => Err(SessionErr::Invalid),
    }
}

/// The row exists, is not revoked, `expires_at` is still in the future, and the user is not
/// disabled (`auth_users.disabled_at`). No extra leeway. With no `auth_users` row, the user
/// counts as enabled. The second column is the session's owner.
const SESSION_OPEN_SQL: &str = "\
SELECT (s.revoked_at IS NULL AND s.expires_at > now() AND NOT EXISTS ( \
    SELECT 1 FROM auth_users u WHERE u.user_id = s.user_id AND u.disabled_at IS NOT NULL \
)), s.user_id FROM auth_sessions s WHERE s.id = $1";

/// Whether `sid` is open and belongs to `user_id`, the token's subject. Another user's session
/// is `Closed`, the same as one that does not exist.
pub async fn session_live(pool: &PgPool, sid: &str, user_id: &str) -> Result<Live, sqlx::Error> {
    if !valid_sid(sid) {
        return Ok(Live::Closed);
    }
    let row: Option<(bool, String)> = sqlx::query_as(SESSION_OPEN_SQL).bind(sid).fetch_optional(pool).await?;
    Ok(match row {
        Some((true, owner)) if owner == user_id => Live::Open,
        _ => Live::Closed,
    })
}

/// `true` if there is an `auth_users` row with `disabled_at` set. No row means `false`.
pub async fn user_disabled<'e, E>(executor: E, user_id: &str) -> Result<bool, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let flag: Option<bool> = sqlx::query_scalar(
        "SELECT (disabled_at IS NOT NULL) FROM auth_users WHERE user_id = $1",
    )
    .bind(user_id)
    .fetch_optional(executor)
    .await?;
    Ok(flag == Some(true))
}

pub async fn list_user_sessions(pool: &PgPool, user_id: &str) -> Result<Vec<SessionInfo>, SessionErr> {
    if !valid_user(user_id) {
        return Ok(Vec::new());
    }
    let rows: Vec<SessionInfo> = sqlx::query_as(
        "SELECT id, created_at, expires_at FROM auth_sessions \
         WHERE user_id = $1 AND revoked_at IS NULL AND expires_at > now() \
         ORDER BY created_at, id",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
    .map_err(map_db)?;
    Ok(rows)
}

/// Revokes one of the user's sessions. If it is theirs and already revoked, no new commit is written.
pub async fn revoke_owned(
    pool: &PgPool,
    kick: &Kick,
    user_id: &str,
    sid: &str,
) -> Result<(), SessionErr> {
    if !valid_user(user_id) || !valid_sid(sid) {
        return Err(SessionErr::NotFound);
    }
    let mut tx = pool.begin().await.map_err(map_db)?;
    lock_class(&mut tx, SESSION_LOCK_CLASS, sid).await?;
    let open: Option<bool> = sqlx::query_scalar(
        "SELECT revoked_at IS NULL FROM auth_sessions WHERE id = $1 AND user_id = $2",
    )
    .bind(sid)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(map_db)?;
    let Some(open) = open else {
        return Err(SessionErr::NotFound);
    };
    if !open {
        tx.commit().await.map_err(map_db)?;
        return Ok(());
    }
    let commit = revoke_open(&mut tx, sid, Some(user_id), None, false).await?;
    finish_revoke(pool, kick, tx, commit).await
}

async fn rotate_issued(
    auth: &AuthConfig,
    mut tx: Tx<'_>,
    hash: &str,
    sid: &str,
    session: &Option<SessionRow>,
    fresh: bool,
) -> Result<Refreshed, SessionErr> {
    let user_id = require_usable(session, fresh)?.user_id.clone();
    let successor = random_refresh();
    let successor_hash = token_hash(&successor);
    let updated = sqlx::query(
        "UPDATE auth_refresh_tokens \
         SET state = 'redeemed', redeemed_at = now(), successor_hash = $2, last_used = now() \
         WHERE token_hash = $1 AND state = 'issued'",
    )
    .bind(hash)
    .bind(&successor_hash)
    .execute(&mut *tx)
    .await
    .map_err(map_db)?;
    if updated.rows_affected() != 1 {
        return Err(SessionErr::Invalid);
    }
    insert_issued(&mut tx, &successor, sid).await?;
    let profile = verified_profile(&mut tx, &user_id).await?;
    grace_put(hash, &successor);
    let access = match auth.issue_access_token(&user_id, sid, &profile).await {
        Ok(token) => token,
        Err(_) => {
            grace_forget(hash);
            eprintln!("vitral: auth session: could not sign the token");
            return Err(SessionErr::Internal);
        }
    };
    if tx.commit().await.is_err() {
        grace_forget(hash);
        return Err(internal_log());
    }
    Ok(Refreshed {
        access_token: access,
        refresh_token: successor,
    })
}

async fn grace_replay(
    auth: &AuthConfig,
    mut tx: Tx<'_>,
    hash: &str,
    sid: &str,
    session: &Option<SessionRow>,
    fresh: bool,
) -> Result<Refreshed, SessionErr> {
    let user_id = require_usable(session, fresh)?.user_id.clone();
    // Without the successor text (another process, or this one already dropped the grace entry), no new one is issued.
    let Some(successor) = grace_get(hash) else {
        return Err(SessionErr::Invalid);
    };
    sqlx::query("UPDATE auth_refresh_tokens SET last_used = now() WHERE token_hash = $1")
        .bind(hash)
        .execute(&mut *tx)
        .await
        .map_err(map_db)?;
    let profile = verified_profile(&mut tx, &user_id).await?;
    let access = match auth.issue_access_token(&user_id, sid, &profile).await {
        Ok(token) => token,
        Err(_) => {
            eprintln!("vitral: auth session: could not sign the token");
            return Err(SessionErr::Internal);
        }
    };
    tx.commit().await.map_err(map_db)?;
    Ok(Refreshed {
        access_token: access,
        refresh_token: successor,
    })
}

/// Profile for the access token issued by a refresh: the user's verified email (the same
/// read as `auth_passkey::profile_of`, via the `auth_verified_emails_user` index). The token
/// then carries `email` and `email_verified: true` (`auth_native::profile_claims`). `amr` and
/// `auth_time` are not copied. A value that is not usable as a claim is omitted.
async fn verified_profile(tx: &mut Tx<'_>, user_id: &str) -> Result<Map<String, serde_json::Value>, SessionErr> {
    let email: Option<String> = sqlx::query_scalar(
        "SELECT email FROM auth_verified_emails WHERE user_id = $1 ORDER BY email LIMIT 1",
    )
    .bind(user_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_db)?;
    let mut profile = Map::new();
    if let Some(email) =
        email.filter(|text| !text.is_empty() && text.len() <= 256 && !text.chars().any(char::is_control))
    {
        profile.insert("email".into(), serde_json::Value::String(email));
    }
    Ok(profile)
}

/// The session is open and the refresh has not expired from inactivity. Otherwise nothing is written.
fn require_usable(
    session: &Option<SessionRow>,
    fresh: bool,
) -> Result<&SessionRow, SessionErr> {
    let Some(session) = session else {
        return Err(SessionErr::Invalid);
    };
    if session.revoked || session.disabled {
        return Err(SessionErr::NotLoggedIn);
    }
    if !session.open || !fresh {
        return Err(SessionErr::Inactive);
    }
    Ok(session)
}

async fn load_session(tx: &mut Tx<'_>, sid: &str) -> Result<Option<SessionRow>, SessionErr> {
    let row: Option<SessionRow> = sqlx::query_as(
        "SELECT user_id, \
            (revoked_at IS NULL AND expires_at > now()) AS open, \
            (revoked_at IS NOT NULL) AS revoked, \
            EXISTS ( \
                SELECT 1 FROM auth_users u \
                WHERE u.user_id = auth_sessions.user_id AND u.disabled_at IS NOT NULL \
            ) AS disabled \
         FROM auth_sessions WHERE id = $1",
    )
    .bind(sid)
    .fetch_optional(&mut **tx)
    .await
    .map_err(map_db)?;
    Ok(row)
}

async fn session_is_open(tx: &mut Tx<'_>, sid: &str) -> Result<bool, SessionErr> {
    let row: Option<(bool, String)> = sqlx::query_as(SESSION_OPEN_SQL)
        .bind(sid)
        .fetch_optional(&mut **tx)
        .await
        .map_err(map_db)?;
    Ok(row.is_some_and(|(open, _)| open))
}

async fn insert_issued(tx: &mut Tx<'_>, token: &str, session_id: &str) -> Result<(), SessionErr> {
    let issued: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM auth_refresh_tokens \
         WHERE session_id = $1 AND state = 'issued'",
    )
    .bind(session_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(map_db)?;
    if issued >= MAX_ISSUED_REFRESH {
        return Err(SessionErr::TooManyRefresh);
    }
    sqlx::query(
        "INSERT INTO auth_refresh_tokens (token_hash, session_id, state) VALUES ($1, $2, 'issued')",
    )
    .bind(token_hash(token))
    .bind(session_id)
    .execute(&mut **tx)
    .await
    .map_err(|err| map_insert(err, SessionErr::DuplicateRefresh))?;
    Ok(())
}

async fn revoke_reuse(
    tx: &mut Tx<'_>,
    sid: &str,
    presented_hash: &str,
    mark_spent: bool,
) -> Result<Option<i64>, SessionErr> {
    revoke_open(tx, sid, None, Some(presented_hash), mark_spent).await
}

/// Sets `revoked_at` if it is still null, deletes the other refresh tokens and, if the row changed, writes a commit.
/// `keep_hash` is kept (and moves to `spent` if `mark_spent`). Without `keep_hash`, all of them are deleted.
async fn revoke_open(
    tx: &mut Tx<'_>,
    sid: &str,
    user_id: Option<&str>,
    keep_hash: Option<&str>,
    mark_spent: bool,
) -> Result<Option<i64>, SessionErr> {
    if mark_spent && let Some(hash) = keep_hash {
        sqlx::query(
            "UPDATE auth_refresh_tokens SET state = 'spent' \
             WHERE token_hash = $1 AND state <> 'spent' AND state <> 'dropped'",
        )
        .bind(hash)
        .execute(&mut **tx)
        .await
        .map_err(map_db)?;
    }
    let flipped: Option<String> = match user_id {
        Some(user_id) => {
            sqlx::query_scalar(
                "UPDATE auth_sessions SET revoked_at = now() \
                 WHERE id = $1 AND user_id = $2 AND revoked_at IS NULL RETURNING user_id",
            )
            .bind(sid)
            .bind(user_id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(map_db)?
        }
        None => {
            sqlx::query_scalar(
                "UPDATE auth_sessions SET revoked_at = now() \
                 WHERE id = $1 AND revoked_at IS NULL RETURNING user_id",
            )
            .bind(sid)
            .fetch_optional(&mut **tx)
            .await
            .map_err(map_db)?
        }
    };
    match keep_hash {
        Some(hash) => {
            sqlx::query(
                "DELETE FROM auth_refresh_tokens WHERE session_id = $1 AND token_hash <> $2",
            )
            .bind(sid)
            .bind(hash)
            .execute(&mut **tx)
            .await
            .map_err(map_db)?;
        }
        None => {
            sqlx::query("DELETE FROM auth_refresh_tokens WHERE session_id = $1")
                .bind(sid)
                .execute(&mut **tx)
                .await
                .map_err(map_db)?;
        }
    }
    let Some(user_id) = flipped else {
        return Ok(None);
    };
    crate::auth_audit::append(
        &mut **tx,
        crate::auth_audit::Event::Revocation,
        Some(user_id.as_str()),
        Some(sid),
        &json!({}),
    )
    .await
    .map_err(|_| SessionErr::Internal)?;
    match crate::mutate::write_commit(tx, &[revoked_change(sid)]).await {
        Ok(id) => Ok(id),
        Err(_) => Err(internal_log()),
    }
}

async fn finish_revoke(
    pool: &PgPool,
    kick: &Kick,
    tx: Tx<'_>,
    commit_id: Option<i64>,
) -> Result<(), SessionErr> {
    tx.commit().await.map_err(map_db)?;
    let Some(id) = commit_id else {
        return Ok(());
    };
    if kick.settle(pool, id).await.is_err() {
        kick.sequence_soon();
        return Err(internal_log());
    }
    kick.notify_one();
    Ok(())
}

async fn lock_class(tx: &mut Tx<'_>, class: i32, key: &str) -> Result<(), SessionErr> {
    sqlx::query("SELECT pg_advisory_xact_lock($1, $2)")
        .bind(class)
        .bind(crate::mutate::tenant_key(key))
        .execute(&mut **tx)
        .await
        .map_err(map_db)?;
    Ok(())
}

fn grace_cache() -> &'static Mutex<HashMap<String, GraceEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<String, GraceEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn grace_put(parent_hash: &str, successor: &str) {
    let mut map = grace_cache().lock().unwrap_or_else(|err| err.into_inner());
    prune_grace(&mut map);
    map.insert(
        parent_hash.to_string(),
        GraceEntry {
            successor: successor.to_string(),
            at: Instant::now(),
        },
    );
}

fn grace_get(parent_hash: &str) -> Option<String> {
    let mut map = grace_cache().lock().unwrap_or_else(|err| err.into_inner());
    prune_grace(&mut map);
    map.get(parent_hash).map(|entry| entry.successor.clone())
}

fn grace_forget(parent_hash: &str) {
    let mut map = grace_cache().lock().unwrap_or_else(|err| err.into_inner());
    map.remove(parent_hash);
}

fn prune_grace(map: &mut HashMap<String, GraceEntry>) {
    let now = Instant::now();
    let ttl = Duration::from_secs(GRACE_SECS as u64);
    map.retain(|_, entry| now.saturating_duration_since(entry.at) < ttl);
}

pub(crate) fn valid_user(user: &str) -> bool {
    !user.is_empty()
        && user.len() <= MAX_USER_LEN
        && !user.chars().any(|ch| ch.is_control() || ch.is_whitespace())
}

pub(crate) fn valid_sid(sid: &str) -> bool {
    (1..=MAX_SESSION_ID_LEN).contains(&sid.len())
        && sid
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
}

fn acceptable_refresh(token: &str) -> bool {
    (1..=MAX_REFRESH_LEN).contains(&token.len())
        && !token.chars().any(|ch| ch.is_control() || ch.is_whitespace())
}

fn random_sid() -> String {
    let mut bytes = [0u8; 16];
    OsRng.fill_bytes(&mut bytes);
    hex_encode(&bytes)
}

fn random_refresh() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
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

fn is_unique(err: &sqlx::Error) -> bool {
    let sqlx::Error::Database(db) = err else {
        return false;
    };
    db.code().as_deref() == Some("23505")
}

fn map_insert(err: sqlx::Error, duplicate: SessionErr) -> SessionErr {
    if is_unique(&err) {
        duplicate
    } else {
        internal_log()
    }
}

fn map_db(_: sqlx::Error) -> SessionErr {
    internal_log()
}

fn internal_log() -> SessionErr {
    eprintln!("vitral: auth session: database error");
    SessionErr::Internal
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_match_expected_values() {
        assert_eq!(SESSION_LIFETIME_SECS, 30 * 24 * 60 * 60);
        assert_eq!(INACTIVITY_SECS, 30 * 24 * 60 * 60);
        assert_eq!(GRACE_SECS, 5);
        assert_eq!(MAX_SESSIONS_PER_USER, 100);
        assert_eq!(MAX_ISSUED_REFRESH, 3);
    }

    #[test]
    fn debug_does_not_show_refresh() {
        let created = CreatedSession {
            session_id: "s".into(),
            user_id: "u".into(),
            refresh_token: "secret-refresh".into(),
        };
        let text = format!("{created:?}");
        assert!(!text.contains("secret-refresh"), "{text}");
        assert!(text.contains("<redacted>"));
        let refreshed = Refreshed {
            access_token: "secret-access".into(),
            refresh_token: "secret-refresh".into(),
        };
        let text = format!("{refreshed:?}");
        assert!(!text.contains("secret-refresh") && !text.contains("secret-access"), "{text}");
    }
}
