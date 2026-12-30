//! TOTP and backup codes. The routes are POST. If `Origin` is present, it
//! must be in `allowedOrigins`. The secret is encrypted with `VITRAL_MASTER_KEY`
//! (AAD `totp:{user_id}`). Backup codes are stored only as SHA-256. Neither the secret,
//! nor the code, nor the challenge token goes to the log or to `auth_audit.meta`.
//!
//! A `pending` factor does not change the first factor. An `active` one does: the password,
//! the OAuth callback, and magic/otp do not open a session; they return a short challenge and
//! `POST /auth/totp/verify` opens it. Enabling, disabling, and regenerating backup codes
//! require `totp` in `methods`. Verify does not: if the factor is already active, it is required
//! even if `totp` has been removed from `methods`.
//!
//! Enroll and enroll complete also need a recent sign-in (`auth_http::require_recent`), or a
//! stolen access token could lock the owner out behind a factor they do not have. Removing and
//! regenerating do not: they already ask for a code of the active factor.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use base64::Engine as _;
use hmac::{Hmac, Mac};
use rand::RngCore;
use rand::rngs::OsRng;
use serde_json::{Map, Value, json};
use sha1::Sha1;
use subtle::ConstantTimeEq;

use crate::auth_audit::{self, Event};
use crate::auth_device::Device;
use crate::auth_http::{account_ok, allowed_origin, error, finish, json_body, json_ok, open_native, require_recent};
use crate::auth_limits::{self, Attempt, Scope, SubjectKind};
use crate::auth_notice::{self, Notice, Queued};
use crate::auth_session::{self, CreatedSession, SessionErr};
use crate::subscribe::Engine;

type HmacSha1 = Hmac<Sha1>;

pub(crate) const PERIOD: u64 = 30;
const SECRET_BYTES: usize = 20;
const BACKUP_CODES: usize = 10;
const BACKUP_LEN: usize = 10;
const ISSUER: &str = "Vitral";
const AMR_TOTP: &str = "totp";
const MSG_BAD_CODE: &str = "invalid code";
const MSG_ACTIVE: &str = "a factor is already active";
const MSG_DUP_FACTOR: &str = "duplicate factor (23505)";
const MSG_DUP_CHALLENGE: &str = "duplicate challenge (23505)";

const SWEEP_BATCH: i64 = 5000;
const SWEEP_MAX_BATCHES: i64 = 8;

const SWEEP_PENDING: &str = "\
DELETE FROM auth_totp WHERE user_id IN ( \
    SELECT user_id FROM auth_totp \
    WHERE status = 'pending' AND expires_at IS NOT NULL AND expires_at <= now() \
    ORDER BY expires_at \
    LIMIT $1)";

const SWEEP_MFA: &str = "\
DELETE FROM auth_mfa_challenges WHERE id IN ( \
    SELECT id FROM auth_mfa_challenges \
    WHERE consumed_at IS NULL AND expires_at <= now() \
    ORDER BY expires_at \
    LIMIT $1)";

const BACKUP_ALPHABET: &[u8; 32] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
const BASE32: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

const PROFILE_KEYS: &[&str] = &[
    "email",
    "name",
    "given_name",
    "family_name",
    "nickname",
    "picture",
    "preferred_username",
];

/// What the first factor can already return. The plaintext token is not logged.
pub(crate) enum SignInReady {
    Tokens { access_token: String, refresh_token: String, notice: Option<Queued> },
    Mfa { id: String, token: String },
}

pub(crate) enum GateErr {
    Session(SessionErr),
    Duplicate,
    Internal,
}

impl GateErr {
    pub fn http(&self) -> (StatusCode, &'static str) {
        match self {
            Self::Session(err) => (session_status(*err), err.message()),
            Self::Duplicate => (StatusCode::CONFLICT, MSG_DUP_CHALLENGE),
            Self::Internal => (StatusCode::INTERNAL_SERVER_ERROR, "internal error"),
        }
    }
}

fn session_status(err: SessionErr) -> StatusCode {
    match err {
        SessionErr::TooManySessions
        | SessionErr::TooManyRefresh
        | SessionErr::DuplicateSession
        | SessionErr::DuplicateRefresh => StatusCode::CONFLICT,
        SessionErr::BadInput => StatusCode::BAD_REQUEST,
        SessionErr::NotLoggedIn | SessionErr::Invalid | SessionErr::Inactive => StatusCode::UNAUTHORIZED,
        SessionErr::NotFound => StatusCode::NOT_FOUND,
        SessionErr::Internal => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// The body of the response. Call it once the transaction has committed: it also counts the job of
/// the `new_device` notice.
pub(crate) fn committed_body(ready: SignInReady) -> Value {
    match ready {
        SignInReady::Tokens { access_token, refresh_token, notice } => {
            if let Some(notice) = notice {
                notice.committed();
            }
            json!({ "accessToken": access_token, "refreshToken": refresh_token })
        }
        SignInReady::Mfa { id, token } => json!({ "mfaRequired": true, "id": id, "mfaToken": token }),
    }
}

/// A session, or an MFA challenge if the user already has an `active` TOTP. A `pending` one
/// does not count. First-factor success (the `sign_in_success` audit and the access token) only
/// happens on the session branch. The caller commits the transaction, then calls [`committed_body`].
pub(crate) async fn finish_sign_in(
    engine: &Engine,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user_id: &str,
    factor: &str,
    profile: &Map<String, Value>,
    device: Device,
) -> Result<SignInReady, GateErr> {
    if !first_factor_ok(factor) {
        eprintln!("vitral: auth totp: database error");
        return Err(GateErr::Internal);
    }
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM auth_totp WHERE user_id = $1 FOR SHARE")
        .bind(user_id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_gate)?;
    if status.as_deref() == Some("active") {
        let (id, token) = fresh_challenge();
        sqlx::query(
            "INSERT INTO auth_mfa_challenges \
                (id, user_id, token_hash, factor, profile, expires_at) \
             VALUES ($1, $2, $3, $4, $5, now() + interval '5 minutes')",
        )
        .bind(&id)
        .bind(user_id)
        .bind(auth_session::token_hash(&token))
        .bind(factor)
        .bind(sqlx::types::Json(store_profile(profile)))
        .execute(&mut **tx)
        .await
        .map_err(db_gate)?;
        return Ok(SignInReady::Mfa { id, token });
    }
    let (created, notice) = open_session(engine, tx, user_id, device).await.map_err(GateErr::Session)?;
    let access = engine.issue_access_token(user_id, &created.session_id, profile).await.map_err(|_| {
        eprintln!("vitral: auth totp: could not sign");
        GateErr::Internal
    })?;
    Ok(SignInReady::Tokens {
        access_token: access,
        refresh_token: created.refresh_token().to_string(),
        notice,
    })
}

/// The session of a completed sign-in, whatever its factors: the rows, the `sign_in_success` audit,
/// and the `new_device` notice when [`CreatedSession::new_device`] says so.
async fn open_session(
    engine: &Engine,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user_id: &str,
    device: Device,
) -> Result<(CreatedSession, Option<Queued>), SessionErr> {
    let created = auth_session::insert_new_session(
        tx,
        auth_session::NewSession {
            user_id: user_id.to_string(),
            session_id: None,
            refresh_token: None,
            device,
        },
    )
    .await?;
    auth_audit::append(&mut **tx, Event::SignInSuccess, Some(user_id), Some(&created.session_id), &json!({}))
        .await
        .map_err(|_| {
            eprintln!("vitral: auth totp: database error");
            SessionErr::Internal
        })?;
    let notice = if created.new_device {
        Some(auth_notice::queue(engine, tx, user_id, Notice::NewDevice(device)).await)
    } else {
        None
    };
    Ok((created, notice))
}

/// Deletes expired `pending` enrollments and expired, unconsumed MFA challenges. The active factor stays.
pub async fn sweep(pool: &sqlx::PgPool) -> Result<(), String> {
    let pending = sweep_one(pool, SWEEP_PENDING).await?;
    let challenges = sweep_one(pool, SWEEP_MFA).await?;
    let total = pending.0 + challenges.0;
    if pending.1 || challenges.1 {
        eprintln!("totp sweep: {total} rows (pass cap reached; the rest continues next pass)");
    } else if total > 0 {
        eprintln!("totp sweep: {total} rows");
    }
    Ok(())
}

async fn sweep_one(pool: &sqlx::PgPool, sql: &str) -> Result<(u64, bool), String> {
    let mut total = 0_u64;
    let mut full = 0_i64;
    for _ in 0..SWEEP_MAX_BATCHES {
        let done = sqlx::query(sql)
            .bind(SWEEP_BATCH)
            .execute(pool)
            .await
            .map_err(|_| "database error".to_string())?
            .rows_affected();
        total += done;
        if done < SWEEP_BATCH as u64 {
            return Ok((total, false));
        }
        full += 1;
    }
    Ok((total, full == SWEEP_MAX_BATCHES))
}

pub async fn enroll(State(engine): State<Arc<Engine>>, request: Request) -> Response {
    let (origin, headers, _) = match read_json(&engine, request).await {
        Ok(read) => read,
        Err(response) => return *response,
    };
    if let Err(response) = require_totp(&engine) {
        return finish(origin.as_deref(), *response);
    }
    let user = match recent_user(&engine, &headers).await {
        Ok(user) => user,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    match enroll_tx(&engine, &user).await {
        Ok(body) => finish(origin.as_deref(), json_ok(body)),
        Err(response) => finish(origin.as_deref(), *response),
    }
}

pub async fn enroll_complete(
    State(engine): State<Arc<Engine>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    let (origin, headers, value) = match read_json(&engine, request).await {
        Ok(read) => read,
        Err(response) => return *response,
    };
    let code = match totp_only(&value) {
        Ok(code) => code,
        Err(shape) => return finish(origin.as_deref(), shape_error(shape)),
    };
    if let Err(response) = require_totp(&engine) {
        return finish(origin.as_deref(), *response);
    }
    let user = match recent_user(&engine, &headers).await {
        Ok(user) => user,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    let ip = client_ip(&engine, peer.ip(), &headers);
    let spent = match take(&engine, &ip, &user).await {
        Ok(spent) => spent,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    match confirm_enroll(&engine, &user, &code).await {
        Ok(body) => {
            give_back(&engine, &spent).await;
            finish(origin.as_deref(), json_ok(body))
        }
        Err(response) => finish(origin.as_deref(), *response),
    }
}

pub async fn verify(
    State(engine): State<Arc<Engine>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    let (origin, headers, value) = match read_json(&engine, request).await {
        Ok(read) => read,
        Err(response) => return *response,
    };
    let mode = match verify_mode(&value) {
        Ok(mode) => mode,
        Err(shape) => return finish(origin.as_deref(), shape_error(shape)),
    };
    if let Err(response) = require_native(&engine) {
        return finish(origin.as_deref(), *response);
    }
    let ip = client_ip(&engine, peer.ip(), &headers);
    let outcome = match mode {
        VerifyMode::Login { id, token, proof } => {
            let account = match mfa_account(engine.pool(), &id).await {
                Ok(account) => account,
                Err(response) => return finish(origin.as_deref(), *response),
            };
            let spent = match take(&engine, &ip, &account).await {
                Ok(spent) => spent,
                Err(response) => return finish(origin.as_deref(), *response),
            };
            verify_login(&engine, &id, &token, &proof, Device::from_headers(&headers), spent).await
        }
        VerifyMode::StepUp { proof } => {
            let (user, sid) = match native_session(&engine, &headers).await {
                Ok(pair) => pair,
                Err(response) => return finish(origin.as_deref(), *response),
            };
            let spent = match take(&engine, &ip, &user).await {
                Ok(spent) => spent,
                Err(response) => return finish(origin.as_deref(), *response),
            };
            verify_step(&engine, &user, &sid, &proof, spent).await
        }
    };
    finish(origin.as_deref(), outcome)
}

pub async fn regenerate(
    State(engine): State<Arc<Engine>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    let (origin, headers, value) = match read_json(&engine, request).await {
        Ok(read) => read,
        Err(response) => return *response,
    };
    let code = match totp_only(&value) {
        Ok(code) => code,
        Err(shape) => return finish(origin.as_deref(), shape_error(shape)),
    };
    if let Err(response) = require_totp(&engine) {
        return finish(origin.as_deref(), *response);
    }
    let user = match native_user(&engine, &headers).await {
        Ok(user) => user,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    let ip = client_ip(&engine, peer.ip(), &headers);
    let spent = match take(&engine, &ip, &user).await {
        Ok(spent) => spent,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    match regenerate_tx(&engine, &user, &code).await {
        Ok(body) => {
            give_back(&engine, &spent).await;
            finish(origin.as_deref(), json_ok(body))
        }
        Err(response) => finish(origin.as_deref(), *response),
    }
}

pub async fn remove(
    State(engine): State<Arc<Engine>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    let (origin, headers, value) = match read_json(&engine, request).await {
        Ok(read) => read,
        Err(response) => return *response,
    };
    let proof = match proof_of(&value) {
        Ok(proof) => proof,
        Err(shape) => return finish(origin.as_deref(), shape_error(shape)),
    };
    if let Err(response) = require_totp(&engine) {
        return finish(origin.as_deref(), *response);
    }
    let user = match native_user(&engine, &headers).await {
        Ok(user) => user,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    let ip = client_ip(&engine, peer.ip(), &headers);
    let spent = match take(&engine, &ip, &user).await {
        Ok(spent) => spent,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    match remove_tx(&engine, &user, &proof).await {
        Ok(body) => {
            give_back(&engine, &spent).await;
            finish(origin.as_deref(), json_ok(body))
        }
        Err(response) => finish(origin.as_deref(), *response),
    }
}

async fn enroll_tx(engine: &Engine, user: &str) -> Result<Value, Box<Response>> {
    let secret = generate_secret();
    let (nonce, ct) = seal(engine, &secret, user)?;
    let mut tx = engine.pool().begin().await.map_err(db_response)?;
    if auth_session::user_disabled(&mut *tx, user).await.map_err(db_response)? {
        return Err(bad(StatusCode::UNAUTHORIZED, "NOT_LOGGED_IN"));
    }
    let label = label_for(&mut tx, user).await?;
    save_pending(&mut tx, user, &nonce, &ct).await?;
    tx.commit().await.map_err(db_response)?;
    Ok(json!({ "secret": secret, "otpauthUri": otpauth(&label, &secret) }))
}

async fn confirm_enroll(engine: &Engine, user: &str, code: &str) -> Result<Value, Box<Response>> {
    let mut tx = engine.pool().begin().await.map_err(db_response)?;
    if auth_session::user_disabled(&mut *tx, user).await.map_err(db_response)? {
        return Err(bad(StatusCode::UNAUTHORIZED, "NOT_LOGGED_IN"));
    }
    let Some(row) = lock_totp(&mut tx, user).await? else {
        return Err(bad(StatusCode::BAD_REQUEST, MSG_BAD_CODE));
    };
    if row.status != "pending" || row.past {
        return Err(bad(StatusCode::BAD_REQUEST, MSG_BAD_CODE));
    }
    let step = match totp_step(engine, &row, user, code) {
        Ok(step) => step,
        Err(ProofErr::Bad) => return Err(bad(StatusCode::BAD_REQUEST, MSG_BAD_CODE)),
        Err(ProofErr::Internal) => return Err(internal()),
    };
    if !activate(&mut tx, user, step).await? {
        return Err(bad(StatusCode::BAD_REQUEST, MSG_BAD_CODE));
    }
    let codes = write_backup_codes(&mut tx, user).await?;
    audit_factor(&mut tx, Event::FactorAdd, user, None).await?;
    let notice = auth_notice::queue(engine, &mut tx, user, Notice::TotpEnabled).await;
    tx.commit().await.map_err(db_response)?;
    notice.committed();
    Ok(json!({ "backupCodes": codes }))
}

async fn verify_login(
    engine: &Engine,
    id: &str,
    token: &str,
    proof: &Proof,
    device: Device,
    spent: Spent,
) -> Response {
    match verify_login_tx(engine, id, token, proof, device).await {
        Ok(body) => {
            give_back(engine, &spent).await;
            json_ok(body)
        }
        Err(response) => *response,
    }
}

async fn verify_login_tx(
    engine: &Engine,
    id: &str,
    token: &str,
    proof: &Proof,
    device: Device,
) -> Result<Value, Box<Response>> {
    let mut tx = engine.pool().begin().await.map_err(db_response)?;
    let Some(challenge) = lock_mfa(&mut tx, id).await? else {
        return Err(fail_login(engine, tx, None).await);
    };
    let user = challenge.user_id.clone();
    if challenge.consumed || challenge.past || !hash_eq(&challenge.token_hash, &auth_session::token_hash(token)) {
        return Err(fail_login(engine, tx, Some(&user)).await);
    }
    let Some(row) = lock_totp(&mut tx, &user).await? else {
        return Err(fail_login(engine, tx, Some(&user)).await);
    };
    if row.status != "active" {
        return Err(fail_login(engine, tx, Some(&user)).await);
    }
    let held = match hold_proof(engine, &mut tx, &row, &user, proof).await {
        Ok(held) => held,
        Err(ProofErr::Bad) => return Err(fail_login(engine, tx, Some(&user)).await),
        Err(ProofErr::Internal) => return Err(internal()),
    };
    if auth_session::user_disabled(&mut *tx, &user).await.map_err(db_response)? {
        if mark_mfa(&mut tx, id).await.map_err(db_response)? != 1 {
            return Err(bad(StatusCode::BAD_REQUEST, MSG_BAD_CODE));
        }
        auth_audit::append(&mut *tx, Event::SignInFailure, Some(&user), None, &json!({}))
            .await
            .map_err(|_| internal())?;
        tx.commit().await.map_err(db_response)?;
        return Err(bad(StatusCode::UNAUTHORIZED, "NOT_LOGGED_IN"));
    }
    if let Err(err) = apply_proof(&mut tx, &user, &held).await {
        return Err(match err {
            ProofErr::Bad => fail_login(engine, tx, Some(&user)).await,
            ProofErr::Internal => internal(),
        });
    }
    if mark_mfa(&mut tx, id).await.map_err(db_response)? != 1 {
        return Err(bad(StatusCode::BAD_REQUEST, MSG_BAD_CODE));
    }
    let (created, notice) = open_session(engine, &mut tx, &user, device).await.map_err(|err| {
        let (status, message) = GateErr::Session(err).http();
        bad(status, message)
    })?;
    let profile = profile_from(&challenge.profile.0);
    let factor = challenge.factor.as_str();
    let amr = [factor, AMR_TOTP];
    let access = engine
        .auth()
        .issue_access_token_amr(&user, &created.session_id, &profile, Some(&amr))
        .await
        .map_err(|_| {
            eprintln!("vitral: auth totp: could not sign");
            internal()
        })?;
    let ready = SignInReady::Tokens {
        access_token: access,
        refresh_token: created.refresh_token().to_string(),
        notice,
    };
    tx.commit().await.map_err(db_response)?;
    Ok(committed_body(ready))
}

async fn verify_step(engine: &Engine, user: &str, sid: &str, proof: &Proof, spent: Spent) -> Response {
    match verify_step_tx(engine, user, sid, proof).await {
        Ok(body) => {
            give_back(engine, &spent).await;
            json_ok(body)
        }
        Err(response) => *response,
    }
}

async fn verify_step_tx(engine: &Engine, user: &str, sid: &str, proof: &Proof) -> Result<Value, Box<Response>> {
    let mut tx = engine.pool().begin().await.map_err(db_response)?;
    if auth_session::user_disabled(&mut *tx, user).await.map_err(db_response)? {
        return Err(bad(StatusCode::UNAUTHORIZED, "NOT_LOGGED_IN"));
    }
    let Some(row) = lock_totp(&mut tx, user).await? else {
        return Err(bad(StatusCode::BAD_REQUEST, MSG_BAD_CODE));
    };
    if row.status != "active" {
        return Err(bad(StatusCode::BAD_REQUEST, MSG_BAD_CODE));
    }
    let held = match hold_proof(engine, &mut tx, &row, user, proof).await {
        Ok(held) => held,
        Err(ProofErr::Bad) => return Err(bad(StatusCode::BAD_REQUEST, MSG_BAD_CODE)),
        Err(ProofErr::Internal) => return Err(internal()),
    };
    if let Err(err) = apply_proof(&mut tx, user, &held).await {
        return Err(match err {
            ProofErr::Bad => bad(StatusCode::BAD_REQUEST, MSG_BAD_CODE),
            ProofErr::Internal => internal(),
        });
    }
    let email: Option<String> = sqlx::query_scalar(
        "SELECT email FROM auth_verified_emails WHERE user_id = $1 ORDER BY email LIMIT 1",
    )
    .bind(user)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db_response)?;
    let mut profile = Map::new();
    if let Some(email) = email.filter(|value| profile_text_ok(value)) {
        profile.insert("email".into(), Value::String(email));
    }
    let amr = [AMR_TOTP];
    let access = engine
        .auth()
        .issue_access_token_amr(user, sid, &profile, Some(&amr))
        .await
        .map_err(|_| {
            eprintln!("vitral: auth totp: could not sign");
            internal()
        })?;
    tx.commit().await.map_err(db_response)?;
    Ok(json!({ "accessToken": access }))
}

async fn regenerate_tx(engine: &Engine, user: &str, code: &str) -> Result<Value, Box<Response>> {
    let mut tx = engine.pool().begin().await.map_err(db_response)?;
    if auth_session::user_disabled(&mut *tx, user).await.map_err(db_response)? {
        return Err(bad(StatusCode::UNAUTHORIZED, "NOT_LOGGED_IN"));
    }
    let Some(row) = lock_totp(&mut tx, user).await? else {
        return Err(bad(StatusCode::BAD_REQUEST, MSG_BAD_CODE));
    };
    if row.status != "active" {
        return Err(bad(StatusCode::BAD_REQUEST, MSG_BAD_CODE));
    }
    let step = match totp_step(engine, &row, user, code) {
        Ok(step) => step,
        Err(ProofErr::Bad) => return Err(bad(StatusCode::BAD_REQUEST, MSG_BAD_CODE)),
        Err(ProofErr::Internal) => return Err(internal()),
    };
    if !advance_counter(&mut tx, user, step).await? {
        return Err(bad(StatusCode::BAD_REQUEST, MSG_BAD_CODE));
    }
    let codes = write_backup_codes(&mut tx, user).await?;
    tx.commit().await.map_err(db_response)?;
    Ok(json!({ "backupCodes": codes }))
}

async fn remove_tx(engine: &Engine, user: &str, proof: &Proof) -> Result<Value, Box<Response>> {
    let mut tx = engine.pool().begin().await.map_err(db_response)?;
    if auth_session::user_disabled(&mut *tx, user).await.map_err(db_response)? {
        return Err(bad(StatusCode::UNAUTHORIZED, "NOT_LOGGED_IN"));
    }
    let Some(row) = lock_totp(&mut tx, user).await? else {
        return Err(bad(StatusCode::BAD_REQUEST, MSG_BAD_CODE));
    };
    if row.status != "active" {
        return Err(bad(StatusCode::BAD_REQUEST, MSG_BAD_CODE));
    }
    let held = match hold_proof(engine, &mut tx, &row, user, proof).await {
        Ok(held) => held,
        Err(ProofErr::Bad) => return Err(bad(StatusCode::BAD_REQUEST, MSG_BAD_CODE)),
        Err(ProofErr::Internal) => return Err(internal()),
    };
    // The factor is deleted: the counter is not needed if the code was TOTP.
    // A backup code must exist and be unused before the set is deleted.
    if let Held::Backup(hash) = &held {
        let used = sqlx::query(
            "UPDATE auth_backup_codes SET used_at = now() \
             WHERE user_id = $1 AND code_hash = $2 AND used_at IS NULL",
        )
        .bind(user)
        .bind(hash)
        .execute(&mut *tx)
        .await
        .map_err(db_response)?
        .rows_affected();
        if used != 1 {
            return Err(bad(StatusCode::BAD_REQUEST, MSG_BAD_CODE));
        }
    } else if let Held::Totp(step) = held
        && !advance_counter(&mut tx, user, step).await?
    {
        return Err(bad(StatusCode::BAD_REQUEST, MSG_BAD_CODE));
    }
    sqlx::query("DELETE FROM auth_backup_codes WHERE user_id = $1")
        .bind(user)
        .execute(&mut *tx)
        .await
        .map_err(db_response)?;
    sqlx::query("DELETE FROM auth_totp WHERE user_id = $1 AND status = 'active'")
        .bind(user)
        .execute(&mut *tx)
        .await
        .map_err(db_response)?;
    audit_factor(&mut tx, Event::FactorRemove, user, None).await?;
    let notice = auth_notice::queue(engine, &mut tx, user, Notice::TotpDisabled).await;
    tx.commit().await.map_err(db_response)?;
    notice.committed();
    Ok(json!({ "ok": true }))
}

#[derive(sqlx::FromRow)]
struct TotpRow {
    status: String,
    secret_ciphertext: Vec<u8>,
    secret_nonce: Vec<u8>,
    last_used_counter: Option<i64>,
    past: bool,
}

#[derive(sqlx::FromRow)]
struct MfaRow {
    user_id: String,
    token_hash: String,
    factor: String,
    profile: sqlx::types::Json<Value>,
    past: bool,
    consumed: bool,
}

enum Proof {
    Totp(String),
    Backup(String),
}

enum Held {
    Totp(i64),
    Backup(String),
}

enum ProofErr {
    Bad,
    Internal,
}

enum ProofShape {
    Json,
    Code,
}

enum VerifyMode {
    Login { id: String, token: String, proof: Proof },
    StepUp { proof: Proof },
}

struct Spent {
    ip: String,
    account: String,
}

async fn lock_totp(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user: &str,
) -> Result<Option<TotpRow>, Box<Response>> {
    sqlx::query_as(
        "SELECT status, secret_ciphertext, secret_nonce, last_used_counter, \
            (expires_at IS NOT NULL AND expires_at <= now()) AS past \
         FROM auth_totp WHERE user_id = $1 FOR UPDATE",
    )
    .bind(user)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_response)
}

async fn lock_mfa(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: &str,
) -> Result<Option<MfaRow>, Box<Response>> {
    sqlx::query_as(
        "SELECT user_id, token_hash, factor, profile, \
            (expires_at <= now()) AS past, \
            (consumed_at IS NOT NULL) AS consumed \
         FROM auth_mfa_challenges WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_response)
}

fn totp_step(engine: &Engine, row: &TotpRow, user: &str, code: &str) -> Result<i64, ProofErr> {
    let raw = open_secret(engine, user, &row.secret_nonce, &row.secret_ciphertext)?;
    accept_code(&raw, code, row.last_used_counter, unix_now()).ok_or(ProofErr::Bad)
}

async fn hold_proof(
    engine: &Engine,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    row: &TotpRow,
    user: &str,
    proof: &Proof,
) -> Result<Held, ProofErr> {
    match proof {
        Proof::Totp(code) => Ok(Held::Totp(totp_step(engine, row, user, code)?)),
        Proof::Backup(code) => {
            let hash = auth_session::token_hash(code);
            let found: Option<i32> = sqlx::query_scalar(
                "SELECT 1 FROM auth_backup_codes \
                 WHERE user_id = $1 AND code_hash = $2 AND used_at IS NULL FOR UPDATE",
            )
            .bind(user)
            .bind(&hash)
            .fetch_optional(&mut **tx)
            .await
            .map_err(|_| {
                eprintln!("vitral: auth totp: database error");
                ProofErr::Internal
            })?;
            if found.is_some() {
                Ok(Held::Backup(hash))
            } else {
                Err(ProofErr::Bad)
            }
        }
    }
}

async fn apply_proof(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user: &str,
    held: &Held,
) -> Result<(), ProofErr> {
    match held {
        Held::Totp(step) => {
            if advance_counter(tx, user, *step).await.map_err(|_| ProofErr::Internal)? {
                Ok(())
            } else {
                Err(ProofErr::Bad)
            }
        }
        Held::Backup(hash) => {
            let used = sqlx::query(
                "UPDATE auth_backup_codes SET used_at = now() \
                 WHERE user_id = $1 AND code_hash = $2 AND used_at IS NULL",
            )
            .bind(user)
            .bind(hash)
            .execute(&mut **tx)
            .await
            .map_err(|_| {
                eprintln!("vitral: auth totp: database error");
                ProofErr::Internal
            })?
            .rows_affected();
            if used == 1 {
                Ok(())
            } else {
                Err(ProofErr::Bad)
            }
        }
    }
}

async fn activate(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user: &str,
    step: i64,
) -> Result<bool, Box<Response>> {
    let n = sqlx::query(
        "UPDATE auth_totp \
         SET status = 'active', last_used_counter = $2, confirmed_at = now(), expires_at = NULL \
         WHERE user_id = $1 AND status = 'pending' \
           AND (last_used_counter IS NULL OR last_used_counter < $2)",
    )
    .bind(user)
    .bind(step)
    .execute(&mut **tx)
    .await
    .map_err(db_response)?
    .rows_affected();
    Ok(n == 1)
}

async fn advance_counter(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user: &str,
    step: i64,
) -> Result<bool, Box<Response>> {
    let n = sqlx::query(
        "UPDATE auth_totp SET last_used_counter = $2 \
         WHERE user_id = $1 AND status = 'active' \
           AND (last_used_counter IS NULL OR last_used_counter < $2)",
    )
    .bind(user)
    .bind(step)
    .execute(&mut **tx)
    .await
    .map_err(db_response)?
    .rows_affected();
    Ok(n == 1)
}

async fn write_backup_codes(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user: &str,
) -> Result<Vec<String>, Box<Response>> {
    sqlx::query("DELETE FROM auth_backup_codes WHERE user_id = $1")
        .bind(user)
        .execute(&mut **tx)
        .await
        .map_err(db_response)?;
    let mut codes = Vec::with_capacity(BACKUP_CODES);
    for _ in 0..BACKUP_CODES {
        let code = one_backup();
        sqlx::query("INSERT INTO auth_backup_codes (user_id, code_hash) VALUES ($1, $2)")
            .bind(user)
            .bind(auth_session::token_hash(&code))
            .execute(&mut **tx)
            .await
            .map_err(db_response)?;
        codes.push(code);
    }
    Ok(codes)
}

async fn mark_mfa(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, id: &str) -> Result<u64, sqlx::Error> {
    let n = sqlx::query(
        "UPDATE auth_mfa_challenges SET consumed_at = now() WHERE id = $1 AND consumed_at IS NULL",
    )
    .bind(id)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    Ok(n)
}

async fn save_pending(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user: &str,
    nonce: &[u8],
    ct: &[u8],
) -> Result<(), Box<Response>> {
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM auth_totp WHERE user_id = $1 FOR UPDATE")
        .bind(user)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_response)?;
    match status.as_deref() {
        Some("active") => return Err(bad(StatusCode::CONFLICT, MSG_ACTIVE)),
        Some("pending") => {
            if replace_pending(tx, user, nonce, ct).await? == 1 {
                return Ok(());
            }
            return reread_pending(tx, user, nonce, ct).await;
        }
        Some(_) => return Err(internal()),
        None => {}
    }
    match sqlx::query(
        "INSERT INTO auth_totp (user_id, status, secret_ciphertext, secret_nonce, expires_at) \
         VALUES ($1, 'pending', $2, $3, now() + interval '10 minutes')",
    )
    .bind(user)
    .bind(ct)
    .bind(nonce)
    .execute(&mut **tx)
    .await
    {
        Ok(_) => Ok(()),
        Err(err) if unique_violation(&err) => reread_pending(tx, user, nonce, ct).await,
        Err(_) => {
            eprintln!("vitral: auth totp: database error");
            Err(internal())
        }
    }
}

async fn reread_pending(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user: &str,
    nonce: &[u8],
    ct: &[u8],
) -> Result<(), Box<Response>> {
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM auth_totp WHERE user_id = $1 FOR UPDATE")
        .bind(user)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_response)?;
    match status.as_deref() {
        Some("active") => Err(bad(StatusCode::CONFLICT, MSG_ACTIVE)),
        Some("pending") => {
            if replace_pending(tx, user, nonce, ct).await? == 1 {
                Ok(())
            } else {
                Err(bad(StatusCode::CONFLICT, MSG_DUP_FACTOR))
            }
        }
        _ => Err(bad(StatusCode::CONFLICT, MSG_DUP_FACTOR)),
    }
}

async fn replace_pending(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user: &str,
    nonce: &[u8],
    ct: &[u8],
) -> Result<u64, Box<Response>> {
    let n = sqlx::query(
        "UPDATE auth_totp \
         SET secret_ciphertext = $2, secret_nonce = $3, last_used_counter = NULL, \
             created_at = now(), confirmed_at = NULL, expires_at = now() + interval '10 minutes', \
             status = 'pending' \
         WHERE user_id = $1 AND status = 'pending'",
    )
    .bind(user)
    .bind(ct)
    .bind(nonce)
    .execute(&mut **tx)
    .await
    .map_err(db_response)?
    .rows_affected();
    Ok(n)
}

async fn label_for(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, user: &str) -> Result<String, Box<Response>> {
    let email: Option<String> = sqlx::query_scalar(
        "SELECT email FROM auth_verified_emails WHERE user_id = $1 ORDER BY email LIMIT 1",
    )
    .bind(user)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_response)?;
    Ok(email.filter(|value| profile_text_ok(value)).unwrap_or_else(|| user.to_string()))
}

async fn audit_factor(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    event: Event,
    user: &str,
    session: Option<&str>,
) -> Result<(), Box<Response>> {
    auth_audit::append(&mut **tx, event, Some(user), session, &json!({ "method": "totp" }))
        .await
        .map_err(|_| {
            eprintln!("vitral: auth totp: database error");
            internal()
        })
}

async fn fail_login(
    engine: &Engine,
    tx: sqlx::Transaction<'_, sqlx::Postgres>,
    user: Option<&str>,
) -> Box<Response> {
    let _ = tx.rollback().await;
    let _ = auth_audit::append(engine.pool(), Event::SignInFailure, user, None, &json!({})).await;
    bad(StatusCode::BAD_REQUEST, MSG_BAD_CODE)
}

async fn mfa_account(pool: &sqlx::PgPool, id: &str) -> Result<String, Box<Response>> {
    let user: Option<String> = sqlx::query_scalar("SELECT user_id FROM auth_mfa_challenges WHERE id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(db_response)?;
    Ok(match user {
        Some(user) if account_ok(&user) => user,
        _ => auth_session::token_hash(&format!("mfa:{id}")),
    })
}

fn first_factor_ok(factor: &str) -> bool {
    matches!(factor, "password" | "google" | "github" | "claude" | "magic" | "otp" | "passkey")
}

fn store_profile(profile: &Map<String, Value>) -> Value {
    let mut out = Map::new();
    for key in PROFILE_KEYS {
        let Some(Value::String(text)) = profile.get(*key) else {
            continue;
        };
        if profile_text_ok(text) {
            out.insert((*key).to_string(), Value::String(text.clone()));
        }
    }
    Value::Object(out)
}

fn profile_from(value: &Value) -> Map<String, Value> {
    match store_profile(value.as_object().unwrap_or(&Map::new())) {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

fn profile_text_ok(text: &str) -> bool {
    !text.is_empty() && text.len() <= 256 && !text.chars().any(|ch| ch.is_control())
}

fn require_native(engine: &Engine) -> Result<(), Box<Response>> {
    if engine.auth().native_active() {
        Ok(())
    } else {
        Err(bad(StatusCode::BAD_REQUEST, "native auth is off"))
    }
}

fn require_totp(engine: &Engine) -> Result<(), Box<Response>> {
    require_native(engine)?;
    if engine.auth().has_method("totp") {
        Ok(())
    } else {
        Err(bad(StatusCode::BAD_REQUEST, "method unavailable"))
    }
}

async fn native_user(engine: &Engine, headers: &HeaderMap) -> Result<String, Box<Response>> {
    let (user, _) = native_session(engine, headers).await?;
    Ok(user)
}

async fn native_session(engine: &Engine, headers: &HeaderMap) -> Result<(String, String), Box<Response>> {
    let opened = open_native(engine, headers).await?;
    Ok((opened.user, opened.sid))
}

/// The caller of enroll and enroll complete: a native session with a recent sign-in, the same
/// check that adding a passkey makes.
async fn recent_user(engine: &Engine, headers: &HeaderMap) -> Result<String, Box<Response>> {
    let opened = open_native(engine, headers).await?;
    require_recent(engine, &opened).await?;
    Ok(opened.user)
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

async fn take(engine: &Engine, ip: &str, account: &str) -> Result<Spent, Box<Response>> {
    match auth_limits::consume(engine.pool(), Scope::Totp, SubjectKind::Ip, ip).await {
        Ok(Attempt::Allowed { .. }) => {}
        Ok(Attempt::Limited { retry_after_secs, .. }) => return Err(Box::new(too_many(retry_after_secs))),
        Err(_) => {
            eprintln!("vitral: auth limit: database error");
            return Err(internal());
        }
    }
    match auth_limits::consume(engine.pool(), Scope::Totp, SubjectKind::Account, account).await {
        Ok(Attempt::Allowed { .. }) => {}
        Ok(Attempt::Limited { retry_after_secs, .. }) => return Err(Box::new(too_many(retry_after_secs))),
        Err(_) => {
            eprintln!("vitral: auth limit: database error");
            return Err(internal());
        }
    }
    Ok(Spent { ip: ip.to_string(), account: account.to_string() })
}

async fn give_back(engine: &Engine, spent: &Spent) {
    if auth_limits::refund(engine.pool(), Scope::Totp, SubjectKind::Ip, &spent.ip).await.is_err() {
        eprintln!("vitral: auth limit: could not refund the attempt");
    }
    if auth_limits::refund(engine.pool(), Scope::Totp, SubjectKind::Account, &spent.account).await.is_err() {
        eprintln!("vitral: auth limit: could not refund the attempt");
    }
}

fn too_many(retry_after: i64) -> Response {
    let mut response = error(StatusCode::TOO_MANY_REQUESTS, "too many attempts");
    if let Ok(value) = header::HeaderValue::from_str(&retry_after.max(1).to_string()) {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
}

fn shape_error(shape: ProofShape) -> Response {
    match shape {
        ProofShape::Json => error(StatusCode::BAD_REQUEST, "invalid json"),
        ProofShape::Code => error(StatusCode::BAD_REQUEST, MSG_BAD_CODE),
    }
}

fn totp_only(value: &Value) -> Result<String, ProofShape> {
    if value.get("backupCode").is_some() {
        return Err(ProofShape::Json);
    }
    match value.get("code") {
        Some(Value::String(code)) if totp_shape(code) => Ok(code.clone()),
        Some(Value::String(_)) => Err(ProofShape::Code),
        Some(_) | None => Err(ProofShape::Json),
    }
}

fn proof_of(value: &Value) -> Result<Proof, ProofShape> {
    match (value.get("code"), value.get("backupCode")) {
        (Some(_), Some(_)) | (None, None) => Err(ProofShape::Json),
        (Some(Value::String(code)), None) if totp_shape(code) => Ok(Proof::Totp(code.clone())),
        (Some(Value::String(_)), None) => Err(ProofShape::Code),
        (Some(_), None) => Err(ProofShape::Json),
        (None, Some(Value::String(code))) => {
            normalize_backup(code).map(Proof::Backup).ok_or(ProofShape::Code)
        }
        (None, Some(_)) => Err(ProofShape::Json),
    }
}

fn verify_mode(value: &Value) -> Result<VerifyMode, ProofShape> {
    let proof = proof_of(value)?;
    let loginish = value.get("id").is_some() || value.get("mfaToken").is_some();
    if !loginish {
        return Ok(VerifyMode::StepUp { proof });
    }
    let Some(id) = value.get("id").and_then(Value::as_str).filter(|id| id_shape(id)) else {
        return Err(ProofShape::Json);
    };
    let Some(token) = value.get("mfaToken").and_then(Value::as_str).filter(|token| token_shape(token)) else {
        return Err(ProofShape::Json);
    };
    Ok(VerifyMode::Login { id: id.to_string(), token: token.to_string(), proof })
}

fn id_shape(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn token_shape(token: &str) -> bool {
    token.len() == 43
        && token.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn totp_shape(code: &str) -> bool {
    code.len() == 6 && code.bytes().all(|byte| byte.is_ascii_digit())
}

fn db_gate(err: sqlx::Error) -> GateErr {
    if unique_violation(&err) {
        GateErr::Duplicate
    } else {
        eprintln!("vitral: auth totp: database error");
        GateErr::Internal
    }
}

fn db_response(err: sqlx::Error) -> Box<Response> {
    if unique_violation(&err) {
        bad(StatusCode::CONFLICT, MSG_DUP_FACTOR)
    } else {
        eprintln!("vitral: auth totp: database error");
        internal()
    }
}

fn unique_violation(err: &sqlx::Error) -> bool {
    matches!(err, sqlx::Error::Database(db) if db.code().as_deref() == Some("23505"))
}

fn bad(status: StatusCode, message: &'static str) -> Box<Response> {
    Box::new(error(status, message))
}

fn internal() -> Box<Response> {
    bad(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
}

fn seal(engine: &Engine, secret: &str, user: &str) -> Result<(Vec<u8>, Vec<u8>), Box<Response>> {
    let key = master_key(engine)?;
    let aad = format!("totp:{user}");
    crate::envvars::encrypt(&key, &aad, secret).map_err(|_| {
        eprintln!("vitral: auth totp: could not encrypt");
        internal()
    })
}

fn open_secret(engine: &Engine, user: &str, nonce: &[u8], ct: &[u8]) -> Result<Vec<u8>, ProofErr> {
    let key = master_key(engine).map_err(|_| ProofErr::Internal)?;
    let aad = format!("totp:{user}");
    let text = crate::envvars::decrypt(&key, &aad, nonce, ct).map_err(|_| {
        eprintln!("vitral: auth totp: could not decrypt");
        ProofErr::Internal
    })?;
    base32_decode(&text).ok_or_else(|| {
        eprintln!("vitral: auth totp: could not decrypt");
        ProofErr::Internal
    })
}

fn master_key(engine: &Engine) -> Result<[u8; 32], Box<Response>> {
    match engine.auth_admin_config().master_key {
        Ok(Some(key)) => Ok(key),
        Ok(None) | Err(_) => {
            eprintln!("vitral: auth totp: missing the master key");
            Err(internal())
        }
    }
}

pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn current_step() -> u64 {
    unix_now() / PERIOD
}

pub fn generate_secret() -> String {
    let mut raw = [0_u8; SECRET_BYTES];
    OsRng.fill_bytes(&mut raw);
    base32_encode(&raw)
}

pub fn code_for_step_b32(secret_b32: &str, step: u64) -> Option<String> {
    let raw = base32_decode(secret_b32)?;
    hotp(&raw, step).map(format_code)
}

fn accept_code(secret: &[u8], code: &str, last: Option<i64>, now: u64) -> Option<i64> {
    if !totp_shape(code) {
        return None;
    }
    let current = i64::try_from(now / PERIOD).ok()?;
    for delta in [0_i64, -1, 1] {
        let Some(step_i) = current.checked_add(delta) else {
            continue;
        };
        if step_i < 0 || last.is_some_and(|used| step_i <= used) {
            continue;
        }
        let Ok(step) = u64::try_from(step_i) else {
            continue;
        };
        let Some(got) = hotp(secret, step) else {
            continue;
        };
        if codes_eq(&format_code(got), code) {
            return Some(step_i);
        }
    }
    None
}

fn hotp(secret: &[u8], counter: u64) -> Option<u32> {
    let mut mac = HmacSha1::new_from_slice(secret).ok()?;
    mac.update(&counter.to_be_bytes());
    let hash = mac.finalize().into_bytes();
    let offset = usize::from(hash[hash.len() - 1] & 0x0f);
    if offset.saturating_add(3) >= hash.len() {
        return None;
    }
    let bin = u32::from_be_bytes([
        hash[offset] & 0x7f,
        hash[offset + 1],
        hash[offset + 2],
        hash[offset + 3],
    ]);
    Some(bin % 1_000_000)
}

fn format_code(n: u32) -> String {
    format!("{n:06}")
}

fn codes_eq(left: &str, right: &str) -> bool {
    left.len() == right.len() && bool::from(left.as_bytes().ct_eq(right.as_bytes()))
}

fn hash_eq(left: &str, right: &str) -> bool {
    codes_eq(left, right)
}

fn one_backup() -> String {
    let mut raw = [0_u8; BACKUP_LEN];
    OsRng.fill_bytes(&mut raw);
    let mut out = String::with_capacity(BACKUP_LEN);
    for byte in raw {
        out.push(BACKUP_ALPHABET[usize::from(byte % 32)] as char);
    }
    out
}

fn normalize_backup(raw: &str) -> Option<String> {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch == ' ' || ch == '-' {
            continue;
        }
        let up = ch.to_ascii_uppercase();
        if !up.is_ascii() || !BACKUP_ALPHABET.contains(&(up as u8)) {
            return None;
        }
        out.push(up);
    }
    (out.len() == BACKUP_LEN).then_some(out)
}

pub(crate) fn base32_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().saturating_mul(8).div_ceil(5));
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for byte in data {
        buf = (buf << 8) | u32::from(*byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            let idx = usize::try_from((buf >> bits) & 31).unwrap_or(0);
            out.push(BASE32[idx] as char);
        }
    }
    if bits > 0 {
        let idx = ((buf << (5 - bits)) & 31) as usize;
        out.push(BASE32[idx] as char);
    }
    out
}

pub(crate) fn base32_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len().saturating_mul(5) / 8);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for ch in text.chars() {
        if ch == '=' {
            return None;
        }
        let up = ch.to_ascii_uppercase();
        let idx = BASE32.iter().position(|item| *item == up as u8)?;
        buf = (buf << 5) | u32::try_from(idx).unwrap_or(0);
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push(u8::try_from((buf >> bits) & 0xff).unwrap_or(0));
            buf &= (1_u32 << bits) - 1;
        }
    }
    if bits > 0 && buf != 0 {
        return None;
    }
    Some(out)
}

fn pct(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn otpauth(label: &str, secret: &str) -> String {
    format!(
        "otpauth://totp/{}:{}?secret={}&issuer={}&algorithm=SHA1&digits=6&period=30",
        pct(ISSUER),
        pct(label),
        secret,
        pct(ISSUER)
    )
}

fn fresh_challenge() -> (String, String) {
    let mut id_bytes = [0_u8; 16];
    OsRng.fill_bytes(&mut id_bytes);
    let mut token_bytes = [0_u8; 32];
    OsRng.fill_bytes(&mut token_bytes);
    (
        hex_encode(&id_bytes),
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(token_bytes),
    )
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6238_sha1() {
        let secret = b"12345678901234567890";
        // 6 digits: the 8-digit TOTP from RFC 6238, modulo 10^6. 07081804 -> 081804.
        let cases = [
            (59_u64, "287082"),
            (1_111_111_109, "081804"),
            (1_111_111_111, "050471"),
            (1_234_567_890, "005924"),
            (2_000_000_000, "279037"),
            (20_000_000_000, "353130"),
        ];
        for (at, code) in cases {
            let step = at / PERIOD;
            assert_eq!(hotp(secret, step).map(format_code).as_deref(), Some(code), "{at}");
            assert_eq!(accept_code(secret, code, None, at), Some(i64::try_from(step).unwrap()));
        }
    }

    #[test]
    fn counter_rejects_same_step_and_accepts_next() {
        let secret = b"12345678901234567890";
        let now = 59_u64;
        let code = format_code(hotp(secret, 1).unwrap());
        assert_eq!(accept_code(secret, &code, None, now), Some(1));
        assert!(accept_code(secret, &code, Some(1), now).is_none());
        let next = format_code(hotp(secret, 2).unwrap());
        assert_eq!(accept_code(secret, &next, Some(1), now), Some(2));
        let outside = format_code(hotp(secret, 3).unwrap());
        assert!(accept_code(secret, &outside, None, now).is_none());
    }

    #[test]
    fn base32_of_20_bytes_round_trip() {
        let raw = b"12345678901234567890";
        let encoded = base32_encode(raw);
        assert_eq!(encoded.len(), 32);
        assert_eq!(base32_decode(&encoded).as_deref(), Some(raw.as_slice()));
        assert!(base32_decode(&format!("{encoded}=")).is_none());
    }

    #[test]
    fn another_users_aad_does_not_decrypt() {
        let key = [9_u8; 32];
        let (nonce, ct) = crate::envvars::encrypt(&key, "totp:user-a", "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ").unwrap();
        assert!(crate::envvars::decrypt(&key, "totp:user-b", &nonce, &ct).is_err());
        assert!(ct.windows(32).all(|window| window != b"GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ"));
        let plain = crate::envvars::decrypt(&key, "totp:user-a", &nonce, &ct).unwrap();
        assert!(bool::from(plain.as_bytes().ct_eq(b"GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ")));
    }

    #[test]
    fn backup_normalizes_and_sweep_does_not_use_do_nothing() {
        let code = one_backup();
        let shown = format!("{}-{}", &code[..5], &code[5..]);
        let normalized = normalize_backup(&shown.to_lowercase());
        assert!(normalized.as_deref() == Some(code.as_str()), "the backup code is not normalized");
        assert!(normalize_backup("0000000000").is_none());
        assert!(!SWEEP_PENDING.to_ascii_uppercase().contains("DO NOTHING"));
        assert!(!SWEEP_MFA.to_ascii_uppercase().contains("DO NOTHING"));
        assert!(SWEEP_PENDING.contains("status = 'pending'"));
        assert!(SWEEP_MFA.contains("consumed_at IS NULL"));
    }

    #[test]
    fn otpauth_carries_sha1_and_does_not_store_secret_in_another_field() {
        let uri = otpauth("ana@x.test", "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ");
        assert!(uri.starts_with("otpauth://totp/Vitral:ana%40x.test?secret="));
        assert!(uri.contains("algorithm=SHA1"));
        assert!(uri.contains("digits=6"));
        assert!(uri.contains("period=30"));
        assert!(!uri.contains("ana@x.test"));
    }
}
