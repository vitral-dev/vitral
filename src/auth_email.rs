//! Magic link and email OTP. The routes are POST. If `Origin` is present, it
//! must be in `allowedOrigins`. The code and the browser secret are stored
//! only as hashes. They are not written to the log or to `auth_audit.meta`.
//!
//! The email carries the code (`email_code_hash`). The browser that started the flow stores
//! the secret (`browser_secret_hash`). A GET — from an email scanner — does not have
//! that secret and does not consume the row. Consuming is a POST with both.
//!
//! This signs in an email that is already a verified user. It does not call
//! `createUser` and does not open a signup without a password. Start responds the same if the
//! email does not exist. `sendEmail` is entered in the same transaction as the challenge; the
//! worker runs after the commit. The arguments are `email`, `template`, `code`,
//! and `id`. The browser secret does not go in the job.

use std::net::SocketAddr;
use std::sync::Arc;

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
use crate::auth_http::{allowed_origin, error, finish, json_body, json_ok};
use crate::auth_limits::{self, Attempt, Scope, SubjectKind};
use crate::auth_session;
use crate::registry::{self, Func, Kind};
use crate::subscribe::Engine;

const KIND_MAGIC: &str = "magic";
const KIND_OTP: &str = "otp";
const MSG_CHECK_MAIL: &str = "check your email";
const MSG_BAD_CODE: &str = "invalid code";
const MSG_DUP: &str = "duplicate challenge (23505)";

/// One batch of the hourly sweep. The pass repeats while batches come back full.
const SWEEP_BATCH: i64 = 5000;
/// Cap on batches per pass. The next hour continues with whatever is left.
const SWEEP_MAX_BATCHES: i64 = 8;

/// Deletes expired, unconsumed challenges of any `kind`. It does not filter on magic or
/// otp: if it did, those would be left behind and the verify/recovery sweep would not see them.
const SWEEP_SQL: &str = "\
DELETE FROM auth_challenges WHERE id IN ( \
    SELECT id FROM auth_challenges \
    WHERE consumed_at IS NULL AND expires_at <= now() \
    ORDER BY expires_at \
    LIMIT $1)";

/// Inserts the challenge. No `ON CONFLICT`: a repeated id is 23505. `phc` stays null.
const INSERT_SQL: &str = "\
INSERT INTO auth_challenges \
    (id, kind, email, user_id, email_code_hash, browser_secret_hash, expires_at) \
 VALUES ($1, $2, $3, $4, $5, $6, now() + interval '1 hour')";

struct Spent {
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

pub async fn magic_start(
    State(engine): State<Arc<Engine>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    start(KIND_MAGIC, engine, peer, request).await
}

pub async fn otp_start(
    State(engine): State<Arc<Engine>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    start(KIND_OTP, engine, peer, request).await
}

pub async fn magic_complete(
    State(engine): State<Arc<Engine>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    complete(KIND_MAGIC, engine, peer, request).await
}

pub async fn otp_complete(
    State(engine): State<Arc<Engine>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    complete(KIND_OTP, engine, peer, request).await
}

/// GET of the link. It does not read the challenge, does not mark it consumed, and returns
/// neither the browser secret nor tokens. A scanner that opens the URL does not spend the code.
pub async fn ignore_get(State(engine): State<Arc<Engine>>, request: Request) -> Response {
    let origin = match allowed_origin(&engine, request.headers()) {
        Ok(origin) => origin,
        Err(response) => return *response,
    };
    finish(origin.as_deref(), json_ok(json!({ "message": MSG_CHECK_MAIL })))
}

/// Deletes challenges whose `expires_at` has passed and whose `consumed_at` is null. Repeats
/// while a batch deletes [`SWEEP_BATCH`] rows, up to [`SWEEP_MAX_BATCHES`] batches.
/// Magic, otp, verify_email, and recovery are all included: the SQL does not filter on `kind`.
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
        eprintln!("auth challenge sweep: {total} rows (pass cap reached; the rest continues next pass)");
    } else if total > 0 {
        eprintln!("auth challenge sweep: {total} rows");
    }
    Ok(())
}

async fn start(kind: &str, engine: Arc<Engine>, peer: SocketAddr, request: Request) -> Response {
    let (origin, headers, value) = match read_json(&engine, request).await {
        Ok(read) => read,
        Err(response) => return *response,
    };
    if let Err(response) = require_method(&engine, kind) {
        return finish(origin.as_deref(), *response);
    }
    let send_email = match require_send_email(&engine) {
        Ok(callback) => callback,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    if !value.is_object() {
        return finish(origin.as_deref(), error(StatusCode::BAD_REQUEST, "invalid json"));
    }
    let Some(email) = value.get("email").and_then(Value::as_str).and_then(|raw| normalize_email(raw).ok()) else {
        return finish(origin.as_deref(), error(StatusCode::BAD_REQUEST, "invalid email"));
    };
    let ip = client_ip(&engine, peer.ip(), &headers);
    // The subject is the hash of the email, whether or not it exists. That way the limit does not reveal whether there is an account.
    let account = email_subject(&email);
    if let Err(response) = take(&engine, &ip, Some(&account)).await {
        return finish(origin.as_deref(), *response);
    }
    // Start never refunds the attempt: not for the stored challenge, the job, or the
    // dummy insert for an unknown email.
    match start_tx(&engine, &send_email, kind, &email).await {
        Ok(body) => finish(origin.as_deref(), json_ok(body)),
        Err(response) => finish(origin.as_deref(), *response),
    }
}

async fn complete(kind: &str, engine: Arc<Engine>, peer: SocketAddr, request: Request) -> Response {
    let (origin, headers, value) = match read_json(&engine, request).await {
        Ok(read) => read,
        Err(response) => return *response,
    };
    if let Err(response) = require_method(&engine, kind) {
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
    // The subject comes only from the request id, before reading or locking the row.
    // A known email, an unknown one, and a wrong secret all spend the same bucket.
    let account = challenge_subject(&id);
    let ip = client_ip(&engine, peer.ip(), &headers);
    let spent = match take(&engine, &ip, Some(&account)).await {
        Ok(spent) => spent,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    match complete_tx(&engine, kind, &id, &secret_hash, &code_hash, Device::from_headers(&headers)).await {
        Ok(body) => {
            give_back(&engine, &spent).await;
            finish(origin.as_deref(), json_ok(body))
        }
        Err(response) => finish(origin.as_deref(), *response),
    }
}

async fn start_tx(
    engine: &Engine,
    send_email: &(String, Func),
    kind: &str,
    email: &str,
) -> Result<Value, Box<Response>> {
    let mut tx = engine.pool().begin().await.map_err(db_response)?;
    let user_id: Option<String> = sqlx::query_scalar("SELECT user_id FROM auth_verified_emails WHERE email = $1")
        .bind(email)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_response)?;
    let (id, secret) = fresh_challenge();
    if let Some(user_id) = user_id.filter(|user| valid_user_id(user)) {
        let code = email_code();
        sqlx::query(INSERT_SQL)
        .bind(&id)
        .bind(kind)
        .bind(email)
        .bind(&user_id)
        .bind(auth_session::token_hash(&code))
        .bind(auth_session::token_hash(&secret))
        .execute(&mut *tx)
        .await
        .map_err(db_response)?;
        let tenant = enqueue_email(&mut tx, send_email, email, kind, &code, &id).await?;
        tx.commit().await.map_err(db_response)?;
        crate::quota::jobs_committed(std::slice::from_ref(&tenant));
    } else {
        tx.commit().await.map_err(db_response)?;
    }
    Ok(check_mail(&id, &secret))
}

async fn complete_tx(
    engine: &Engine,
    kind: &str,
    id: &str,
    secret_hash: &str,
    code_hash: &str,
    device: Device,
) -> Result<Value, Box<Response>> {
    let mut tx = engine.pool().begin().await.map_err(db_response)?;
    let row = match lock_challenge(&mut tx, id, secret_hash).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            let _ = tx.rollback().await;
            let _ = audit(engine.pool(), Event::SignInFailure, None, None).await;
            return Err(bad_code());
        }
        Err(response) => return Err(response),
    };
    if !challenge_ok(&row, kind, code_hash) {
        let user = row.user_id.filter(|user| valid_user_id(user));
        let _ = tx.rollback().await;
        let _ = audit(engine.pool(), Event::SignInFailure, user.as_deref(), None).await;
        return Err(bad_code());
    }
    let Some(user_id) = row.user_id.clone().filter(|user| valid_user_id(user)) else {
        let _ = tx.rollback().await;
        let _ = audit(engine.pool(), Event::SignInFailure, None, None).await;
        return Err(bad_code());
    };
    let owner: Option<String> = sqlx::query_scalar("SELECT user_id FROM auth_verified_emails WHERE email = $1")
        .bind(&row.email)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_response)?;
    if owner.as_deref() != Some(user_id.as_str()) {
        let _ = tx.rollback().await;
        let _ = audit(engine.pool(), Event::SignInFailure, Some(&user_id), None).await;
        return Err(bad_code());
    }
    if auth_session::user_disabled(&mut *tx, &user_id).await.map_err(db_response)? {
        mark_consumed(&mut tx, id).await?;
        audit(&mut *tx, Event::SignInFailure, Some(&user_id), None)
            .await
            .map_err(|_| internal())?;
        tx.commit().await.map_err(db_response)?;
        return Err(Box::new(error(StatusCode::UNAUTHORIZED, "NOT_LOGGED_IN")));
    }
    mark_consumed(&mut tx, id).await?;
    let mut profile = Map::new();
    profile.insert("email".into(), Value::String(row.email));
    let ready = crate::auth_totp::finish_sign_in(engine, &mut tx, &user_id, kind, &profile, device)
        .await
        .map_err(gate_response)?;
    tx.commit().await.map_err(db_response)?;
    Ok(crate::auth_totp::committed_body(ready))
}

/// `email`, `template`, `code`, and `id`. Never `browserSecret`: whoever opens the
/// email cannot complete the sign-in without the browser that started it.
fn email_job_args(email: &str, template: &str, code: &str, id: &str) -> Value {
    json!({
        "email": email,
        "template": template,
        "code": code,
        "id": id,
    })
}

async fn enqueue_email(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    send_email: &(String, Func),
    email: &str,
    template: &str,
    code: &str,
    id: &str,
) -> Result<String, Box<Response>> {
    let args = email_job_args(email, template, code, id);
    debug_assert!(args.get("browserSecret").is_none());
    if registry::validate_args(&send_email.1.args, &args).is_err() {
        return Err(Box::new(error(StatusCode::BAD_REQUEST, "sendEmail does not accept the arguments")));
    }
    let tenant = crate::tenants::tenant_of(&args, None).to_string();
    let usage = crate::tenants::usage(&tenant);
    if crate::quota::job_check(&usage, &tenant, 0).is_err() {
        return Err(Box::new(too_many(1)));
    }
    insert_email_job(tx, &send_email.0, &args).await.map_err(db_response)?;
    Ok(tenant)
}

/// The `jobs` row that runs `sendEmail` after the commit. The caller has validated `args`.
/// The idempotency key is random: the address is not part of it.
pub(crate) async fn insert_email_job(
    conn: &mut sqlx::PgConnection,
    name: &str,
    args: &Value,
) -> Result<(), sqlx::Error> {
    let key = format!("auth:{}", uuid::Uuid::new_v4().simple());
    sqlx::query(
        "INSERT INTO jobs (id, name, args, idempotency_key, run_at, status, attempts) \
         VALUES ($1, $2, $3, $4, now(), 'pending', 0)",
    )
    .bind(uuid::Uuid::new_v4())
    .bind(name)
    .bind(sqlx::types::Json(args))
    .bind(key)
    .execute(conn)
    .await?;
    Ok(())
}

async fn lock_challenge(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: &str,
    secret_hash: &str,
) -> Result<Option<ChallengeRow>, Box<Response>> {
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
    .map_err(db_response)
}

async fn mark_consumed(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, id: &str) -> Result<(), Box<Response>> {
    let updated = sqlx::query("UPDATE auth_challenges SET consumed_at = now() WHERE id = $1 AND consumed_at IS NULL")
        .bind(id)
        .execute(&mut **tx)
        .await
        .map_err(db_response)?
        .rows_affected();
    if updated == 1 {
        Ok(())
    } else {
        Err(bad_code())
    }
}

fn challenge_ok(row: &ChallengeRow, kind: &str, code_hash: &str) -> bool {
    let code_ok = hash_eq(&row.email_code_hash, code_hash);
    row.kind == kind && !row.consumed && !row.expired && row.phc.is_none() && code_ok
}

async fn audit<'e, E>(executor: E, event: Event, user_id: Option<&str>, session_id: Option<&str>) -> Result<(), auth_audit::AuditErr>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    auth_audit::append(executor, event, user_id, session_id, &json!({})).await
}

fn require_method(engine: &Engine, method: &str) -> Result<(), Box<Response>> {
    if !engine.auth().native_active() {
        return Err(Box::new(error(StatusCode::BAD_REQUEST, "native auth is off")));
    }
    if !engine.auth().has_method(method) {
        return Err(Box::new(error(StatusCode::BAD_REQUEST, "method unavailable")));
    }
    Ok(())
}

fn require_send_email(engine: &Engine) -> Result<(String, Func), Box<Response>> {
    let Some(name) = engine.auth().send_email_callback() else {
        return Err(Box::new(error(StatusCode::BAD_REQUEST, "sendEmail is required")));
    };
    let func = engine.registered_func(name).map_err(|_| {
        eprintln!("vitral: auth email: registry lock poisoned");
        Box::new(error(StatusCode::INTERNAL_SERVER_ERROR, "internal error"))
    })?;
    let Some(func) = func else {
        return Err(Box::new(error(StatusCode::BAD_REQUEST, "sendEmail is required")));
    };
    if func.internal && func.kind == Kind::Action && !func.http {
        Ok((name.to_string(), func))
    } else {
        Err(Box::new(error(
            StatusCode::BAD_REQUEST,
            "sendEmail must be an internalAction",
        )))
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

async fn take(engine: &Engine, ip: &str, account: Option<&str>) -> Result<Spent, Box<Response>> {
    match auth_limits::consume(engine.pool(), Scope::Otp, SubjectKind::Ip, ip).await {
        Ok(Attempt::Allowed { .. }) => {}
        Ok(Attempt::Limited { retry_after_secs, .. }) => return Err(Box::new(too_many(retry_after_secs))),
        Err(_) => {
            eprintln!("vitral: auth limit: database error");
            return Err(internal());
        }
    }
    if let Some(account) = account {
        match auth_limits::consume(engine.pool(), Scope::Otp, SubjectKind::Account, account).await {
            Ok(Attempt::Allowed { .. }) => {}
            Ok(Attempt::Limited { retry_after_secs, .. }) => return Err(Box::new(too_many(retry_after_secs))),
            Err(_) => {
                eprintln!("vitral: auth limit: database error");
                return Err(internal());
            }
        }
    }
    Ok(Spent {
        ip: ip.to_string(),
        account: account.map(str::to_string),
    })
}

async fn give_back(engine: &Engine, spent: &Spent) {
    if auth_limits::refund(engine.pool(), Scope::Otp, SubjectKind::Ip, &spent.ip).await.is_err() {
        eprintln!("vitral: auth limit: could not refund the attempt");
    }
    if let Some(account) = &spent.account
        && auth_limits::refund(engine.pool(), Scope::Otp, SubjectKind::Account, account).await.is_err()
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

fn gate_response(err: crate::auth_totp::GateErr) -> Box<Response> {
    let (status, message) = err.http();
    Box::new(error(status, message))
}

fn db_response(err: sqlx::Error) -> Box<Response> {
    if unique_violation(&err) {
        eprintln!("vitral: auth email: duplicate id");
        Box::new(error(StatusCode::CONFLICT, MSG_DUP))
    } else {
        eprintln!("vitral: auth email: database error");
        internal()
    }
}

fn unique_violation(err: &sqlx::Error) -> bool {
    matches!(err, sqlx::Error::Database(db) if db.code().as_deref() == Some("23505"))
}

fn bad_code() -> Box<Response> {
    Box::new(error(StatusCode::BAD_REQUEST, MSG_BAD_CODE))
}

fn internal() -> Box<Response> {
    Box::new(error(StatusCode::INTERNAL_SERVER_ERROR, "internal error"))
}

fn normalize_email(raw: &str) -> Result<String, ()> {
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

/// Account subject for complete. It is the hash of `challenge:` plus the request
/// id: it does not depend on a row or a user, and two challenges for the same
/// email do not share a bucket.
fn challenge_subject(id: &str) -> String {
    auth_session::token_hash(&format!("challenge:{id}"))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn email_does_not_carry_the_browser_secret() {
        let secret = "not-in-the-job";
        let args = email_job_args("ana@x.test", KIND_MAGIC, "12345678", "abc");
        let mut keys: Vec<&str> = args.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["code", "email", "id", "template"]);
        assert!(args.get("browserSecret").is_none());
        assert!(!args.to_string().contains(secret));
        assert_eq!(args["template"], KIND_MAGIC);
        assert_eq!(args["code"], "12345678");
        assert_eq!(args["id"], "abc");
        let otp = email_job_args("ana@x.test", KIND_OTP, "87654321", "def");
        assert_eq!(otp["template"], KIND_OTP);
        assert!(otp.get("browserSecret").is_none());
    }

    #[test]
    fn sweep_does_not_filter_kind() {
        assert!(SWEEP_SQL.contains("consumed_at IS NULL"));
        assert!(SWEEP_SQL.contains("expires_at <= now()"));
        assert!(!SWEEP_SQL.contains("verify_email"));
        assert!(!SWEEP_SQL.contains("recovery"));
        assert!(!SWEEP_SQL.contains("'magic'"));
        assert!(!SWEEP_SQL.contains("'otp'"));
    }

    #[test]
    fn insert_does_not_overwrite_id() {
        let sql = INSERT_SQL.to_ascii_lowercase();
        assert!(!sql.contains("on conflict"));
        assert!(!sql.contains("browsersecret"));
        assert!(sql.contains("browser_secret_hash"));
        assert!(sql.contains("email_code_hash"));
        assert!(!sql.contains("phc"));
    }

    #[test]
    fn complete_subject_comes_from_id() {
        let one = challenge_subject("one");
        let two = challenge_subject("two");
        assert_ne!(one, two);
        assert_eq!(one, auth_session::token_hash("challenge:one"));
        assert_ne!(one, auth_session::token_hash("one"));
        assert_ne!(one, email_subject("ana@x.test"));
        assert!(!one.contains('@'));
        assert!(!one.contains("one"));
    }

    #[test]
    fn code_is_eight_digits() {
        assert!(code_shape("12345678"));
        assert!(!code_shape("1234567"));
        assert!(!code_shape("123456789"));
        assert!(!code_shape("1234567a"));
        assert_eq!(normalize_email(" Ana@X.Test ").unwrap(), "ana@x.test");
        assert!(normalize_email("no-at-sign").is_err());
    }
}
