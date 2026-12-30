//! Email and password. The routes are POST. If `Origin` is present, it must be
//! in `allowedOrigins`. The code and the browser secret are stored only as hashes.
//! They are not written to the log or to `auth_audit.meta`.
//!
//! `createUser` runs as an `internalMutation` with a null identity, in the same transaction
//! as consuming the challenge, the password, the verified email, and the session. If it throws or
//! a unique write fails, none of that is left behind. `sendEmail` is an `internalAction`:
//! the `jobs` row is entered in the challenge-creation transaction and the worker picks it up after
//! the commit. The engine does not talk to Resend.

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use base64::Engine as _;
use rand::RngCore;
use rand::rngs::OsRng;
use serde_json::{Map, Value, json};
use subtle::ConstantTimeEq;

use crate::auth_audit::{self, Event};
use crate::auth_device::Device;
use crate::auth_http::{allowed_origin, error, finish, json_body, json_ok, subject, user_identity};
use crate::auth_limits::{self, Attempt, Scope, SubjectKind};
use crate::auth_notice::{self, Notice};
use crate::auth_password::{self, PasswordErr};
use crate::auth_session::{self, SessionErr};
use crate::isolate::CallFail;
use crate::mutate::{AttemptHook, HookErr};
use crate::registry::{self, Func, Kind};
use crate::subscribe::Engine;

const MSG_CHECK_MAIL: &str = "check your email";
const MSG_BAD_LOGIN: &str = "incorrect email or password";
const MSG_BAD_CODE: &str = "invalid code";
const MSG_BAD_PASSWORD: &str = "incorrect password";
const MSG_TAKEN: &str = "this email is already registered";
const MSG_SAVE: &str = "could not store the password";

enum Callback {
    CreateUser,
    SendEmail,
}

struct Spent {
    scope: Scope,
    ip: String,
    account: Option<String>,
}

#[derive(sqlx::FromRow)]
struct ChallengeRow {
    kind: String,
    email: String,
    user_id: Option<String>,
    email_code_hash: String,
    phc: Option<String>,
    consumed: bool,
    expired: bool,
}

#[derive(sqlx::FromRow)]
struct Cred {
    user_id: String,
    phc: String,
}

#[derive(Clone)]
struct VerifyState {
    email: String,
    phc: String,
}



struct VerifyHook {
    engine: Arc<Engine>,
    id: String,
    secret_hash: String,
    code_hash: String,
    device: Device,
    state: Mutex<Option<VerifyState>>,
    issued: Mutex<Option<crate::auth_totp::SignInReady>>,
}

pub async fn sign_up(
    State(engine): State<Arc<Engine>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    let (origin, headers, value) = match read_json(&engine, request).await {
        Ok(read) => read,
        Err(response) => return *response,
    };
    let ready = match require_password(&engine) {
        Ok(()) => match require_callback(&engine, Callback::SendEmail) {
            Ok(callback) => callback,
            Err(response) => return finish(origin.as_deref(), *response),
        },
        Err(response) => return finish(origin.as_deref(), *response),
    };
    let Some(email) = value.get("email").and_then(Value::as_str).and_then(|raw| normalize_email(raw).ok()) else {
        return finish(origin.as_deref(), error(StatusCode::BAD_REQUEST, "invalid email"));
    };
    let Some(password) = value.get("password").and_then(Value::as_str) else {
        return finish(origin.as_deref(), error(StatusCode::BAD_REQUEST, "invalid json"));
    };
    if let Err(err) = auth_password::validate_new_password(password) {
        return finish(origin.as_deref(), password_error(err));
    }
    if let Err(response) = take_checked(&engine, Scope::SignUp, peer.ip(), &headers, &email, &value).await {
        return finish(origin.as_deref(), *response);
    }
    let phc = match auth_password::hash_password(password).await {
        Ok(phc) => phc,
        Err(err) => return finish(origin.as_deref(), password_error(err)),
    };
    match sign_up_tx(&engine, &ready, &email, &phc).await {
        Ok(body) => finish(origin.as_deref(), json_ok(body)),
        Err(response) => finish(origin.as_deref(), *response),
    }
}

pub async fn verify_email(
    State(engine): State<Arc<Engine>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    let (origin, headers, value) = match read_json(&engine, request).await {
        Ok(read) => read,
        Err(response) => return *response,
    };
    let create_user = match require_password(&engine) {
        Ok(()) => match require_callback(&engine, Callback::CreateUser) {
            Ok(callback) => callback,
            Err(response) => return finish(origin.as_deref(), *response),
        },
        Err(response) => return finish(origin.as_deref(), *response),
    };
    if let Err(response) = require_callback(&engine, Callback::SendEmail) {
        return finish(origin.as_deref(), *response);
    }
    let Some((id, secret, code)) = challenge_fields(&value) else {
        return finish(origin.as_deref(), error(StatusCode::BAD_REQUEST, "invalid json"));
    };
    if !code_shape(&code) {
        return finish(origin.as_deref(), error(StatusCode::BAD_REQUEST, MSG_BAD_CODE));
    }
    let secret_hash = auth_session::token_hash(&secret);
    let code_hash = auth_session::token_hash(&code);
    let email_for_args = match lookup_email(engine.pool(), &id, &secret_hash).await {
        Ok(Some(email)) => email,
        Ok(None) => String::new(),
        Err(response) => return finish(origin.as_deref(), *response),
    };
    // Without a row the account subject does not exist: only the IP counts. The email is read again
    // under the lock; if there was no row, prepare fails before createUser.
    let account = if email_for_args.is_empty() {
        None
    } else {
        Some(email_subject(&email_for_args))
    };
    let ip = client_ip(&engine, peer.ip(), &headers);
    let spent = match take(&engine, Scope::Verification, &ip, account.as_deref()).await {
        Ok(spent) => spent,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    let hook = VerifyHook {
        engine: Arc::clone(&engine),
        id,
        secret_hash,
        code_hash,
        device: Device::from_headers(&headers),
        state: Mutex::new(None),
        issued: Mutex::new(None),
    };
    let args = json!({ "email": email_for_args });
    let name = create_user.0;
    let ran = engine.commit_auth_mutation(&name, &args, &hook).await;
    match ran {
        Ok(_) => {
            let issued = hook.issued.lock().unwrap_or_else(|err| err.into_inner()).take();
            let Some(issued) = issued else {
                eprintln!("vitral: auth password: verify did not return a token");
                return finish(origin.as_deref(), error(StatusCode::INTERNAL_SERVER_ERROR, "internal error"));
            };
            give_back(&engine, &spent).await;
            finish(origin.as_deref(), json_ok(crate::auth_totp::committed_body(issued)))
        }
        Err(err) => finish(origin.as_deref(), mutation_error(err)),
    }
}

pub async fn sign_in(
    State(engine): State<Arc<Engine>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    let (origin, headers, value) = match read_json(&engine, request).await {
        Ok(read) => read,
        Err(response) => return *response,
    };
    if let Err(response) = require_password(&engine) {
        return finish(origin.as_deref(), *response);
    }
    let Some(email) = value.get("email").and_then(Value::as_str).and_then(|raw| normalize_email(raw).ok()) else {
        return finish(origin.as_deref(), error(StatusCode::BAD_REQUEST, "invalid email"));
    };
    let Some(password) = value.get("password").and_then(Value::as_str) else {
        return finish(origin.as_deref(), error(StatusCode::BAD_REQUEST, "invalid json"));
    };
    if password.is_empty() {
        return finish(origin.as_deref(), error(StatusCode::BAD_REQUEST, "invalid json"));
    }
    if password.len() > auth_password::MAX_PASSWORD_BYTES {
        return finish(origin.as_deref(), error(StatusCode::BAD_REQUEST, PasswordErr::TooLong.message()));
    }
    let cred = match load_cred(engine.pool(), &email).await {
        Ok(cred) => cred,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    let ip = client_ip(&engine, peer.ip(), &headers);
    // Without a row, the subject is the hash of the email. If only the IP were charged, the account
    // cap (10) would reveal whether the email exists: the 11th failure for a real one would be a 429
    // and for an unknown one it would stay at 401.
    let account = match cred.as_ref() {
        Some(cred) => cred.user_id.clone(),
        None => email_subject(&email),
    };
    let spent = match take(&engine, Scope::SignIn, &ip, Some(&account)).await {
        Ok(spent) => spent,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    let Some(cred) = cred else {
        if let Err(err) = auth_password::verify_dummy().await {
            return finish(origin.as_deref(), password_error(err));
        }
        let _ = audit(engine.pool(), Event::SignInFailure, None, None).await;
        return finish(origin.as_deref(), error(StatusCode::UNAUTHORIZED, MSG_BAD_LOGIN));
    };
    match auth_password::verify_password(password, &cred.phc).await {
        Ok(()) => {}
        Err(PasswordErr::Mismatch | PasswordErr::NotArgon2id | PasswordErr::InvalidHash | PasswordErr::Unsupported) => {
            let _ = audit(engine.pool(), Event::SignInFailure, Some(&cred.user_id), None).await;
            return finish(origin.as_deref(), error(StatusCode::UNAUTHORIZED, MSG_BAD_LOGIN));
        }
        Err(err) => return finish(origin.as_deref(), password_error(err)),
    }
    match auth_session::user_disabled(engine.pool(), &cred.user_id).await {
        Ok(true) => {
            let _ = audit(engine.pool(), Event::SignInFailure, Some(&cred.user_id), None).await;
            return finish(origin.as_deref(), error(StatusCode::UNAUTHORIZED, MSG_BAD_LOGIN));
        }
        Ok(false) => {}
        Err(_) => {
            eprintln!("vitral: auth password: database error");
            return finish(origin.as_deref(), error(StatusCode::INTERNAL_SERVER_ERROR, "internal error"));
        }
    }
    // A short or long import still gets in: the PHC is not rewritten. Any other hash
    // failure opens no session and does not refund the attempt.
    let replacement = if auth_password::needs_rehash(&cred.phc) {
        match auth_password::hash_password(password).await {
            Ok(phc) => Some(phc),
            Err(PasswordErr::TooShort | PasswordErr::TooLong) => None,
            Err(err) => return finish(origin.as_deref(), password_error(err)),
        }
    } else {
        None
    };
    match sign_in_tx(&engine, &cred, replacement.as_deref(), Device::from_headers(&headers)).await {
        Ok(body) => {
            give_back(&engine, &spent).await;
            finish(origin.as_deref(), json_ok(body))
        }
        Err(response) => finish(origin.as_deref(), *response),
    }
}

pub async fn recovery_start(
    State(engine): State<Arc<Engine>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    let (origin, headers, value) = match read_json(&engine, request).await {
        Ok(read) => read,
        Err(response) => return *response,
    };
    let ready = match require_password(&engine) {
        Ok(()) => match require_callback(&engine, Callback::SendEmail) {
            Ok(callback) => callback,
            Err(response) => return finish(origin.as_deref(), *response),
        },
        Err(response) => return finish(origin.as_deref(), *response),
    };
    let Some(email) = value.get("email").and_then(Value::as_str).and_then(|raw| normalize_email(raw).ok()) else {
        return finish(origin.as_deref(), error(StatusCode::BAD_REQUEST, "invalid email"));
    };
    if let Err(response) = take_checked(&engine, Scope::Recovery, peer.ip(), &headers, &email, &value).await {
        return finish(origin.as_deref(), *response);
    }
    match recovery_tx(&engine, &ready, &email).await {
        Ok(body) => finish(origin.as_deref(), json_ok(body)),
        Err(response) => finish(origin.as_deref(), *response),
    }
}

pub async fn recovery_complete(
    State(engine): State<Arc<Engine>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    let (origin, headers, value) = match read_json(&engine, request).await {
        Ok(read) => read,
        Err(response) => return *response,
    };
    if let Err(response) = require_password(&engine) {
        return finish(origin.as_deref(), *response);
    }
    let Some((id, secret, code)) = challenge_fields(&value) else {
        return finish(origin.as_deref(), error(StatusCode::BAD_REQUEST, "invalid json"));
    };
    let Some(new_password) = value.get("newPassword").and_then(Value::as_str) else {
        return finish(origin.as_deref(), error(StatusCode::BAD_REQUEST, "invalid json"));
    };
    if let Err(err) = auth_password::validate_new_password(new_password) {
        return finish(origin.as_deref(), password_error(err));
    }
    if !code_shape(&code) {
        return finish(origin.as_deref(), error(StatusCode::BAD_REQUEST, MSG_BAD_CODE));
    }
    let secret_hash = auth_session::token_hash(&secret);
    let code_hash = auth_session::token_hash(&code);
    let account = match lookup_user(engine.pool(), &id, &secret_hash).await {
        Ok(user) => user,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    let ip = client_ip(&engine, peer.ip(), &headers);
    let spent = match take(&engine, Scope::Recovery, &ip, account.as_deref()).await {
        Ok(spent) => spent,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    let phc = match auth_password::hash_password(new_password).await {
        Ok(phc) => phc,
        Err(err) => return finish(origin.as_deref(), password_error(err)),
    };
    match recovery_finish(&engine, &id, &secret_hash, &code_hash, &phc).await {
        Ok(()) => {
            give_back(&engine, &spent).await;
            finish(origin.as_deref(), json_ok(json!({"ok": true})))
        }
        Err(response) => finish(origin.as_deref(), *response),
    }
}

pub async fn change_password(
    State(engine): State<Arc<Engine>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    let (parts, body) = request.into_parts();
    let origin = match allowed_origin(&engine, &parts.headers) {
        Ok(origin) => origin,
        Err(response) => return *response,
    };
    if let Err(response) = require_password(&engine) {
        return finish(origin.as_deref(), *response);
    }
    let identity = match user_identity(&engine, &parts.headers).await {
        Ok(identity) => identity,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    let (Some(user_id), Some(sid)) = (subject(&identity).map(str::to_string), identity.sid.clone()) else {
        return finish(origin.as_deref(), error(StatusCode::UNAUTHORIZED, "invalid token"));
    };
    let value = match json_body(body).await {
        Ok(value) => value,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    let Some(current) = value.get("currentPassword").and_then(Value::as_str) else {
        return finish(origin.as_deref(), error(StatusCode::BAD_REQUEST, "invalid json"));
    };
    let Some(new_password) = value.get("newPassword").and_then(Value::as_str) else {
        return finish(origin.as_deref(), error(StatusCode::BAD_REQUEST, "invalid json"));
    };
    if current.is_empty() {
        return finish(origin.as_deref(), error(StatusCode::BAD_REQUEST, "invalid json"));
    }
    if let Err(err) = auth_password::validate_new_password(new_password) {
        return finish(origin.as_deref(), password_error(err));
    }
    let ip = client_ip(&engine, peer.ip(), &parts.headers);
    let spent = match take(&engine, Scope::SignIn, &ip, Some(&user_id)).await {
        Ok(spent) => spent,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    let stored = match load_phc(engine.pool(), &user_id).await {
        Ok(stored) => stored,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    let Some(stored) = stored else {
        if let Err(err) = auth_password::verify_dummy().await {
            return finish(origin.as_deref(), password_error(err));
        }
        return finish(origin.as_deref(), error(StatusCode::UNAUTHORIZED, MSG_BAD_PASSWORD));
    };
    match auth_password::verify_password(current, &stored).await {
        Ok(()) => {}
        Err(PasswordErr::Mismatch | PasswordErr::NotArgon2id | PasswordErr::InvalidHash | PasswordErr::Unsupported) => {
            return finish(origin.as_deref(), error(StatusCode::UNAUTHORIZED, MSG_BAD_PASSWORD));
        }
        Err(err) => return finish(origin.as_deref(), password_error(err)),
    }
    let phc = match auth_password::hash_password(new_password).await {
        Ok(phc) => phc,
        Err(err) => return finish(origin.as_deref(), password_error(err)),
    };
    match change_tx(&engine, &user_id, &sid, &stored, &phc).await {
        Ok(()) => {
            give_back(&engine, &spent).await;
            finish(origin.as_deref(), json_ok(json!({"ok": true})))
        }
        Err(response) => finish(origin.as_deref(), *response),
    }
}

impl AttemptHook for VerifyHook {
    fn prepare<'a>(
        &'a self,
        tx: &'a mut sqlx::Transaction<'static, sqlx::Postgres>,
        _session: &'a mut crate::db::Session,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<(), HookErr>> + Send + 'a>> {
        Box::pin(async move {
            let row = match lock_challenge(tx, &self.id, &self.secret_hash).await {
                Ok(Some(row)) => row,
                Ok(None) => return Err(HookErr::Caller(MSG_BAD_CODE.into())),
                Err(err) => return Err(err),
            };
            if !challenge_matches(&row, "verify_email", &self.code_hash) {
                return Err(HookErr::Caller(MSG_BAD_CODE.into()));
            }
            let Some(phc) = row.phc.filter(|phc| !phc.is_empty()) else {
                return Err(HookErr::Caller(MSG_BAD_CODE.into()));
            };
            mark_consumed(tx, &self.id).await?;
            *self.state.lock().unwrap_or_else(|err| err.into_inner()) = Some(VerifyState { email: row.email, phc });
            Ok(())
        })
    }

    fn finish<'a>(
        &'a self,
        tx: &'a mut sqlx::Transaction<'static, sqlx::Postgres>,
        _session: &'a mut crate::db::Session,
        result: &'a Value,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<(), HookErr>> + Send + 'a>> {
        Box::pin(async move {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .clone();
            let Some(state) = state else {
                return Err(HookErr::Internal("auth: verify without a challenge".into()));
            };
            let Some(user_id) = result.as_str().filter(|id| valid_user_id(id)) else {
                return Err(HookErr::Caller("createUser did not return an id".into()));
            };
            insert_password(tx, user_id, &state.phc).await?;
            insert_email(tx, &state.email, user_id).await?;
            let mut profile = Map::new();
            profile.insert("email".into(), Value::String(state.email));
            let ready = crate::auth_totp::finish_sign_in(&self.engine, tx, user_id, "password", &profile, self.device)
                .await
                .map_err(gate_hook)?;
            *self.issued.lock().unwrap_or_else(|err| err.into_inner()) = Some(ready);
            Ok(())
        })
    }
}

async fn sign_up_tx(engine: &Engine, send_email: &(String, Func), email: &str, phc: &str) -> Result<Value, Box<Response>> {
    let mut tx = engine.pool().begin().await.map_err(db_response)?;
    let known: Option<String> = sqlx::query_scalar("SELECT user_id FROM auth_verified_emails WHERE email = $1")
        .bind(email)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_response)?;
    let (id, secret, tenant) = if known.is_some() {
        let (id, secret) = fresh_challenge();
        let tenant = enqueue_email(&mut tx, send_email, email, "sign_up_notice", None).await?;
        (id, secret, tenant)
    } else {
        let (id, secret) = fresh_challenge();
        let code = email_code();
        sqlx::query(
            "INSERT INTO auth_challenges \
                (id, kind, email, email_code_hash, browser_secret_hash, expires_at, phc) \
             VALUES ($1, 'verify_email', $2, $3, $4, now() + interval '1 hour', $5)",
        )
        .bind(&id)
        .bind(email)
        .bind(auth_session::token_hash(&code))
        .bind(auth_session::token_hash(&secret))
        .bind(phc)
        .execute(&mut *tx)
        .await
        .map_err(db_response)?;
        let tenant = enqueue_email(&mut tx, send_email, email, "verify_email", Some(&code)).await?;
        (id, secret, tenant)
    };
    tx.commit().await.map_err(db_response)?;
    crate::quota::jobs_committed(std::slice::from_ref(&tenant));
    Ok(check_mail(&id, &secret))
}

async fn recovery_tx(engine: &Engine, send_email: &(String, Func), email: &str) -> Result<Value, Box<Response>> {
    let mut tx = engine.pool().begin().await.map_err(db_response)?;
    let user_id: Option<String> = sqlx::query_scalar("SELECT user_id FROM auth_verified_emails WHERE email = $1")
        .bind(email)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_response)?;
    let (id, secret) = fresh_challenge();
    if let Some(user_id) = user_id {
        let code = email_code();
        sqlx::query(
            "INSERT INTO auth_challenges \
                (id, kind, email, user_id, email_code_hash, browser_secret_hash, expires_at) \
             VALUES ($1, 'recovery', $2, $3, $4, $5, now() + interval '1 hour')",
        )
        .bind(&id)
        .bind(email)
        .bind(user_id)
        .bind(auth_session::token_hash(&code))
        .bind(auth_session::token_hash(&secret))
        .execute(&mut *tx)
        .await
        .map_err(db_response)?;
        let tenant = enqueue_email(&mut tx, send_email, email, "recovery", Some(&code)).await?;
        tx.commit().await.map_err(db_response)?;
        crate::quota::jobs_committed(std::slice::from_ref(&tenant));
    } else {
        tx.commit().await.map_err(db_response)?;
    }
    Ok(check_mail(&id, &secret))
}

async fn recovery_finish(
    engine: &Engine,
    id: &str,
    secret_hash: &str,
    code_hash: &str,
    phc: &str,
) -> Result<(), Box<Response>> {
    let mut tx = engine.pool().begin().await.map_err(db_response)?;
    let row = match lock_challenge(&mut tx, id, secret_hash).await {
        Ok(Some(row)) => row,
        Ok(None) => return Err(Box::new(error(StatusCode::BAD_REQUEST, MSG_BAD_CODE))),
        Err(_) => return Err(Box::new(error(StatusCode::INTERNAL_SERVER_ERROR, "internal error"))),
    };
    if !challenge_matches(&row, "recovery", code_hash) {
        return Err(Box::new(error(StatusCode::BAD_REQUEST, MSG_BAD_CODE)));
    }
    let Some(user_id) = row.user_id.filter(|user| valid_user_id(user)) else {
        return Err(Box::new(error(StatusCode::BAD_REQUEST, MSG_BAD_CODE)));
    };
    mark_consumed(&mut tx, id).await.map_err(|_| Box::new(error(StatusCode::INTERNAL_SERVER_ERROR, "internal error")))?;
    store_password(&mut tx, &user_id, phc).await?;
    let commits = auth_session::revoke_all_in(&mut tx, &user_id).await.map_err(session_response)?;
    finish_password_change(engine, tx, &user_id, &commits).await
}

/// The end of recovery and of a password change: the audit row and the notice, the commit, and
/// then the fan-out of the revocations, which drops the live subscriptions of those sessions.
async fn finish_password_change(
    engine: &Engine,
    mut tx: sqlx::Transaction<'_, sqlx::Postgres>,
    user_id: &str,
    commits: &[i64],
) -> Result<(), Box<Response>> {
    audit(&mut *tx, Event::PasswordChange, Some(user_id), None)
        .await
        .map_err(|_| Box::new(error(StatusCode::INTERNAL_SERVER_ERROR, "internal error")))?;
    let notice = auth_notice::queue(engine, &mut tx, user_id, Notice::PasswordChanged).await;
    tx.commit().await.map_err(db_response)?;
    notice.committed();
    if engine.settle_commits(commits).await.is_err() {
        eprintln!("vitral: auth password: the revocation was committed and the fan-out will catch up");
    }
    Ok(())
}

async fn sign_in_tx(
    engine: &Engine,
    cred: &Cred,
    replacement: Option<&str>,
    device: Device,
) -> Result<Value, Box<Response>> {
    let mut tx = engine.pool().begin().await.map_err(db_response)?;
    // Recovery may commit a different password while the outside PHC is being
    // verified. FOR SHARE makes it wait on its UPDATE: the revoke runs afterwards,
    // in another statement, and under READ COMMITTED it sees this transaction's session.
    // If the PHC is no longer the one verified, there is no session and nothing is rewritten.
    let current: Option<String> = sqlx::query_scalar("SELECT phc FROM auth_passwords WHERE user_id = $1 FOR SHARE")
        .bind(&cred.user_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_response)?;
    if current.as_deref() != Some(cred.phc.as_str()) {
        let _ = tx.rollback().await;
        let _ = audit(engine.pool(), Event::SignInFailure, Some(&cred.user_id), None).await;
        return Err(Box::new(error(StatusCode::UNAUTHORIZED, MSG_BAD_LOGIN)));
    }
    if auth_session::user_disabled(&mut *tx, &cred.user_id).await.map_err(db_response)? {
        let _ = tx.rollback().await;
        let _ = audit(engine.pool(), Event::SignInFailure, Some(&cred.user_id), None).await;
        return Err(Box::new(error(StatusCode::UNAUTHORIZED, MSG_BAD_LOGIN)));
    }
    let email: Option<String> = sqlx::query_scalar("SELECT email FROM auth_verified_emails WHERE user_id = $1")
        .bind(&cred.user_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_response)?;
    let mut profile = Map::new();
    if let Some(email) = email {
        profile.insert("email".into(), Value::String(email));
    }
    // The rehash happens before the session or the challenge: if that write fails, the PHC
    // is rolled back too. An active TOTP does not open a session at this step.
    if let Some(phc) = replacement {
        let updated = sqlx::query(
            "UPDATE auth_passwords SET phc = $2, updated_at = now() WHERE user_id = $1 AND phc = $3",
        )
        .bind(&cred.user_id)
        .bind(phc)
        .bind(&cred.phc)
        .execute(&mut *tx)
        .await
        .map_err(db_response)?
        .rows_affected();
        if updated != 1 {
            eprintln!("vitral: auth password: the rehash was not saved");
            return Err(Box::new(error(StatusCode::INTERNAL_SERVER_ERROR, "internal error")));
        }
    }
    let signed = crate::auth_totp::finish_sign_in(engine, &mut tx, &cred.user_id, "password", &profile, device).await;
    let ready = match signed {
        Ok(ready) => ready,
        // A disable that committed after the check above: enrollment sees it under the per-user
        // lock. Same message as a wrong password, like the check above.
        Err(crate::auth_totp::GateErr::Session(SessionErr::NotLoggedIn)) => {
            let _ = tx.rollback().await;
            let _ = audit(engine.pool(), Event::SignInFailure, Some(&cred.user_id), None).await;
            return Err(Box::new(error(StatusCode::UNAUTHORIZED, MSG_BAD_LOGIN)));
        }
        Err(err) => return Err(gate_response(err)),
    };
    tx.commit().await.map_err(db_response)?;
    Ok(crate::auth_totp::committed_body(ready))
}

/// Stores the new password and closes the user's other sessions. `sid`, the session that asked,
/// stays open with its refresh tokens.
async fn change_tx(engine: &Engine, user_id: &str, sid: &str, stored: &str, phc: &str) -> Result<(), Box<Response>> {
    let mut tx = engine.pool().begin().await.map_err(db_response)?;
    // Compare-and-swap: a recovery that committed a different PHC is not overwritten.
    // Zero rows is the same 401 as a current password that does not match.
    let updated = sqlx::query(
        "UPDATE auth_passwords SET phc = $2, updated_at = now() WHERE user_id = $1 AND phc = $3",
    )
    .bind(user_id)
    .bind(phc)
    .bind(stored)
    .execute(&mut *tx)
    .await
    .map_err(db_response)?
    .rows_affected();
    if updated != 1 {
        return Err(Box::new(error(StatusCode::UNAUTHORIZED, MSG_BAD_PASSWORD)));
    }
    let commits = auth_session::revoke_others_in(&mut tx, user_id, sid).await.map_err(session_response)?;
    finish_password_change(engine, tx, user_id, &commits).await
}

async fn enqueue_email(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    send_email: &(String, Func),
    email: &str,
    template: &str,
    code: Option<&str>,
) -> Result<String, Box<Response>> {
    let mut args = Map::new();
    args.insert("email".into(), Value::String(email.to_string()));
    args.insert("template".into(), Value::String(template.to_string()));
    if let Some(code) = code {
        args.insert("code".into(), Value::String(code.to_string()));
    }
    let args = Value::Object(args);
    if registry::validate_args(&send_email.1.args, &args).is_err() {
        return Err(Box::new(error(StatusCode::BAD_REQUEST, "sendEmail does not accept the arguments")));
    }
    let tenant = crate::tenants::tenant_of(&args, None).to_string();
    let usage = crate::tenants::usage(&tenant);
    if crate::quota::job_check(&usage, &tenant, 0).is_err() {
        return Err(Box::new(too_many(1)));
    }
    crate::auth_email::insert_email_job(tx, &send_email.0, &args).await.map_err(db_response)?;
    Ok(tenant)
}

async fn lock_challenge(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: &str,
    secret_hash: &str,
) -> Result<Option<ChallengeRow>, HookErr> {
    sqlx::query_as(
        "SELECT kind, email, user_id, email_code_hash, phc, \
            (consumed_at IS NOT NULL) AS consumed, \
            (expires_at <= now()) AS expired \
         FROM auth_challenges \
         WHERE id = $1 AND browser_secret_hash = $2 \
         FOR UPDATE",
    )
    .bind(id)
    .bind(secret_hash)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_hook)
}

async fn mark_consumed(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, id: &str) -> Result<(), HookErr> {
    let updated = sqlx::query(
        "UPDATE auth_challenges SET consumed_at = now() WHERE id = $1 AND consumed_at IS NULL",
    )
    .bind(id)
    .execute(&mut **tx)
    .await
    .map_err(db_hook)?
    .rows_affected();
    if updated == 1 {
        Ok(())
    } else {
        Err(HookErr::Caller(MSG_BAD_CODE.into()))
    }
}

fn challenge_matches(row: &ChallengeRow, kind: &str, code_hash: &str) -> bool {
    let code_ok = hash_eq(&row.email_code_hash, code_hash);
    row.kind == kind && !row.consumed && !row.expired && code_ok
}

async fn insert_password(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user_id: &str,
    phc: &str,
) -> Result<(), HookErr> {
    sqlx::query("INSERT INTO auth_passwords (user_id, phc) VALUES ($1, $2)")
        .bind(user_id)
        .bind(phc)
        .execute(&mut **tx)
        .await
        .map_err(db_hook)?;
    Ok(())
}

async fn insert_email(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    email: &str,
    user_id: &str,
) -> Result<(), HookErr> {
    sqlx::query("INSERT INTO auth_verified_emails (email, user_id) VALUES ($1, $2)")
        .bind(email)
        .bind(user_id)
        .execute(&mut **tx)
        .await
        .map_err(db_hook)?;
    Ok(())
}

async fn store_password(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user_id: &str,
    phc: &str,
) -> Result<(), Box<Response>> {
    let updated = sqlx::query("UPDATE auth_passwords SET phc = $2, updated_at = now() WHERE user_id = $1")
        .bind(user_id)
        .bind(phc)
        .execute(&mut **tx)
        .await
        .map_err(db_response)?
        .rows_affected();
    if updated == 1 {
        return Ok(());
    }
    sqlx::query("INSERT INTO auth_passwords (user_id, phc) VALUES ($1, $2)")
        .bind(user_id)
        .bind(phc)
        .execute(&mut **tx)
        .await
        .map_err(|err| {
            if unique_violation(&err) {
                Box::new(error(StatusCode::CONFLICT, MSG_SAVE))
            } else {
                eprintln!("vitral: auth password: database error");
                Box::new(error(StatusCode::INTERNAL_SERVER_ERROR, "internal error"))
            }
        })?;
    Ok(())
}

async fn lookup_email(pool: &sqlx::PgPool, id: &str, secret_hash: &str) -> Result<Option<String>, Box<Response>> {
    sqlx::query_scalar(
        "SELECT email FROM auth_challenges WHERE id = $1 AND browser_secret_hash = $2",
    )
    .bind(id)
    .bind(secret_hash)
    .fetch_optional(pool)
    .await
    .map_err(db_response)
}

async fn lookup_user(pool: &sqlx::PgPool, id: &str, secret_hash: &str) -> Result<Option<String>, Box<Response>> {
    sqlx::query_scalar(
        "SELECT user_id FROM auth_challenges WHERE id = $1 AND browser_secret_hash = $2",
    )
    .bind(id)
    .bind(secret_hash)
    .fetch_optional(pool)
    .await
    .map_err(db_response)
}

async fn load_cred(pool: &sqlx::PgPool, email: &str) -> Result<Option<Cred>, Box<Response>> {
    sqlx::query_as(
        "SELECT p.user_id, p.phc FROM auth_verified_emails e \
         JOIN auth_passwords p ON p.user_id = e.user_id WHERE e.email = $1",
    )
    .bind(email)
    .fetch_optional(pool)
    .await
    .map_err(db_response)
}

async fn load_phc(pool: &sqlx::PgPool, user_id: &str) -> Result<Option<String>, Box<Response>> {
    sqlx::query_scalar("SELECT phc FROM auth_passwords WHERE user_id = $1")
        .bind(user_id)
        .fetch_optional(pool)
        .await
        .map_err(db_response)
}

async fn audit<'e, E>(executor: E, event: Event, user_id: Option<&str>, session_id: Option<&str>) -> Result<(), auth_audit::AuditErr>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    auth_audit::append(executor, event, user_id, session_id, &json!({})).await
}

fn require_password(engine: &Engine) -> Result<(), Box<Response>> {
    if !engine.auth().native_active() {
        return Err(Box::new(error(StatusCode::BAD_REQUEST, "native auth is off")));
    }
    if !engine.auth().password_method() {
        return Err(Box::new(error(StatusCode::BAD_REQUEST, "method unavailable")));
    }
    Ok(())
}

fn require_callback(engine: &Engine, kind: Callback) -> Result<(String, Func), Box<Response>> {
    let (configured, missing, wrong, want_mutation) = match kind {
        Callback::CreateUser => (
            engine.auth().create_user_callback(),
            "createUser is required",
            "createUser must be an internalMutation",
            true,
        ),
        Callback::SendEmail => (
            engine.auth().send_email_callback(),
            "sendEmail is required",
            "sendEmail must be an internalAction",
            false,
        ),
    };
    let Some(name) = configured else {
        return Err(Box::new(error(StatusCode::BAD_REQUEST, missing)));
    };
    let func = engine.registered_func(name).map_err(|_| {
        eprintln!("vitral: auth password: registry lock poisoned");
        Box::new(error(StatusCode::INTERNAL_SERVER_ERROR, "internal error"))
    })?;
    let Some(func) = func else {
        return Err(Box::new(error(StatusCode::BAD_REQUEST, missing)));
    };
    let kind_ok = if want_mutation {
        func.kind == Kind::Mutation
    } else {
        func.kind == Kind::Action
    };
    if func.internal && kind_ok && !func.http {
        Ok((name.to_string(), func))
    } else {
        Err(Box::new(error(StatusCode::BAD_REQUEST, wrong)))
    }
}

async fn read_json(engine: &Engine, request: Request) -> Result<(Option<String>, HeaderMap, Value), Box<Response>> {
    let (parts, body) = request.into_parts();
    let origin = match allowed_origin(engine, &parts.headers) {
        Ok(origin) => origin,
        Err(response) => return Err(response),
    };
    let value = match json_body(body).await {
        Ok(value) => value,
        Err(response) => return Err(Box::new(finish(origin.as_deref(), *response))),
    };
    Ok((origin, parts.headers, value))
}

fn client_ip(engine: &Engine, peer: std::net::IpAddr, headers: &HeaderMap) -> String {
    auth_limits::client_ip_from_headers(peer, engine.auth_proxy(), headers).to_string()
}

/// The attempt of a route that sends an email to an address nobody has proven yet, plus the bot
/// check when it is on. The check sits between the two buckets: an address that hammers it is cut
/// off by its IP bucket, and a request that fails it does not spend the budget of someone else's
/// email. It runs before anything looks the email up, so the answer never depends on whether the
/// account exists. The attempt is not refunded.
async fn take_checked(
    engine: &Engine,
    scope: Scope,
    peer: std::net::IpAddr,
    headers: &HeaderMap,
    email: &str,
    value: &Value,
) -> Result<(), Box<Response>> {
    take_one(engine, scope, SubjectKind::Ip, &client_ip(engine, peer, headers)).await?;
    if let Some(bot) = engine.auth().bot_protection() {
        let remote = auth_limits::forwarded_ip_from_headers(peer, engine.auth_proxy(), headers);
        bot.check(engine.auth_admin_config().bot_secret.as_deref(), value.get("botToken"), remote)
            .await
            .map_err(|fail| Box::new(error(fail.status(), fail.message())))?;
    }
    take_one(engine, scope, SubjectKind::Account, &email_subject(email)).await
}

async fn take_one(engine: &Engine, scope: Scope, kind: SubjectKind, subject: &str) -> Result<(), Box<Response>> {
    match auth_limits::consume(engine.pool(), scope, kind, subject).await {
        Ok(Attempt::Allowed { .. }) => Ok(()),
        Ok(Attempt::Limited { retry_after_secs, .. }) => Err(Box::new(too_many(retry_after_secs))),
        Err(_) => {
            eprintln!("vitral: auth limit: database error");
            Err(Box::new(error(StatusCode::INTERNAL_SERVER_ERROR, "internal error")))
        }
    }
}

async fn take(engine: &Engine, scope: Scope, ip: &str, account: Option<&str>) -> Result<Spent, Box<Response>> {
    take_one(engine, scope, SubjectKind::Ip, ip).await?;
    if let Some(account) = account {
        take_one(engine, scope, SubjectKind::Account, account).await?;
    }
    Ok(Spent {
        scope,
        ip: ip.to_string(),
        account: account.map(str::to_string),
    })
}

async fn give_back(engine: &Engine, spent: &Spent) {
    if auth_limits::refund(engine.pool(), spent.scope, SubjectKind::Ip, &spent.ip).await.is_err() {
        eprintln!("vitral: auth limit: could not refund the attempt");
    }
    if let Some(account) = &spent.account
        && auth_limits::refund(engine.pool(), spent.scope, SubjectKind::Account, account).await.is_err()
    {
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

fn password_error(err: PasswordErr) -> Response {
    match err {
        PasswordErr::TooShort | PasswordErr::TooLong => error(StatusCode::BAD_REQUEST, err.message()),
        PasswordErr::Task | PasswordErr::Internal => {
            eprintln!("vitral: auth password: {}", err.message());
            error(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
        PasswordErr::Mismatch | PasswordErr::InvalidHash | PasswordErr::NotArgon2id | PasswordErr::Unsupported => {
            error(StatusCode::UNAUTHORIZED, MSG_BAD_LOGIN)
        }
    }
}

fn mutation_error(err: CallFail) -> Response {
    match err {
        CallFail::Limited(_) => too_many(1),
        CallFail::Internal(message) => {
            if message.contains('@') {
                eprintln!("vitral: auth password: internal error");
            } else {
                eprintln!("vitral: auth password: {}", crate::envvars::logged(&message));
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
            eprintln!("vitral: auth password: {}", other.message());
            error(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
        }
    }
}

fn caller_status(message: &str) -> StatusCode {
    match message {
        MSG_TAKEN | MSG_SAVE | "too many sessions" | "too many outstanding refresh tokens"
        | "duplicate session (23505)" | "duplicate refresh (23505)"
        | "duplicate challenge (23505)" => StatusCode::CONFLICT,
        _ => StatusCode::BAD_REQUEST,
    }
}

fn gate_hook(err: crate::auth_totp::GateErr) -> HookErr {
    match err {
        crate::auth_totp::GateErr::Session(err) => session_hook(err),
        crate::auth_totp::GateErr::Duplicate => HookErr::Conflict("duplicate challenge (23505)".into()),
        crate::auth_totp::GateErr::Internal => HookErr::Internal("auth: database error".into()),
    }
}

fn gate_response(err: crate::auth_totp::GateErr) -> Box<Response> {
    let (status, message) = err.http();
    Box::new(error(status, message))
}

fn session_hook(err: SessionErr) -> HookErr {
    match err {
        SessionErr::TooManySessions
        | SessionErr::TooManyRefresh
        | SessionErr::DuplicateSession
        | SessionErr::DuplicateRefresh => HookErr::Conflict(err.message().into()),
        SessionErr::BadInput => HookErr::Caller("createUser did not return an id".into()),
        _ => HookErr::Internal("auth: database error".into()),
    }
}

fn session_response(err: SessionErr) -> Box<Response> {
    let status = match err {
        SessionErr::TooManySessions
        | SessionErr::TooManyRefresh
        | SessionErr::DuplicateSession
        | SessionErr::DuplicateRefresh => StatusCode::CONFLICT,
        SessionErr::BadInput => StatusCode::BAD_REQUEST,
        SessionErr::NotLoggedIn | SessionErr::Invalid | SessionErr::Inactive => StatusCode::UNAUTHORIZED,
        SessionErr::NotFound => StatusCode::NOT_FOUND,
        SessionErr::Internal => StatusCode::INTERNAL_SERVER_ERROR,
    };
    Box::new(error(status, err.message()))
}

fn db_hook(err: sqlx::Error) -> HookErr {
    if unique_violation(&err) {
        HookErr::Conflict(MSG_TAKEN.into())
    } else if retryable(&err) {
        HookErr::Retry
    } else {
        eprintln!("vitral: auth password: database error");
        HookErr::Internal("auth: database error".into())
    }
}

fn db_response(err: sqlx::Error) -> Box<Response> {
    if unique_violation(&err) {
        Box::new(error(StatusCode::CONFLICT, MSG_TAKEN))
    } else {
        eprintln!("vitral: auth password: database error");
        Box::new(error(StatusCode::INTERNAL_SERVER_ERROR, "internal error"))
    }
}

fn unique_violation(err: &sqlx::Error) -> bool {
    matches!(err, sqlx::Error::Database(db) if db.code().as_deref() == Some("23505"))
}

fn retryable(err: &sqlx::Error) -> bool {
    match err {
        sqlx::Error::Database(db) => matches!(db.code().as_deref(), Some("40001" | "40P01")),
        _ => false,
    }
}

pub(crate) fn normalize_email(raw: &str) -> Result<String, ()> {
    let email = raw.trim().to_lowercase();
    if !(3..=254).contains(&email.len()) {
        return Err(());
    }
    if email.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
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

fn email_subject(email: &str) -> String {
    auth_session::token_hash(email)
}

fn challenge_fields(value: &Value) -> Option<(String, String, String)> {
    let id = value.get("id").and_then(Value::as_str)?.trim();
    let secret = value.get("browserSecret").and_then(Value::as_str)?;
    let code = value.get("code").and_then(Value::as_str)?;
    if id.is_empty() || id.len() > 128 || secret.is_empty() || secret.len() > 512 {
        return None;
    }
    if secret.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return None;
    }
    Some((id.to_string(), secret.to_string(), code.to_string()))
}

fn code_shape(code: &str) -> bool {
    code.len() == 8 && code.bytes().all(|byte| byte.is_ascii_digit())
}

fn valid_user_id(user: &str) -> bool {
    !user.is_empty() && user.len() <= 256 && !user.chars().any(|ch| ch.is_control() || ch.is_whitespace())
}

fn hash_eq(left: &str, right: &str) -> bool {
    left.len() == right.len() && bool::from(left.as_bytes().ct_eq(right.as_bytes()))
}

fn check_mail(id: &str, secret: &str) -> Value {
    json!({ "message": MSG_CHECK_MAIL, "id": id, "browserSecret": secret })
}

fn fresh_challenge() -> (String, String) {
    (random_id(), random_secret())
}

fn random_id() -> String {
    let mut bytes = [0u8; 16];
    OsRng.fill_bytes(&mut bytes);
    hex_encode(&bytes)
}

fn random_secret() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn email_code() -> String {
    let mut out = String::with_capacity(8);
    while out.len() < 8 {
        let mut byte = [0u8; 1];
        OsRng.fill_bytes(&mut byte);
        if byte[0] < 250 {
            out.push(char::from(b'0' + (byte[0] % 10)));
        }
    }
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
