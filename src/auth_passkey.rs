//! Passkeys. The routes are POST. If `Origin` is present, it must be in
//! `allowedOrigins` and be a valid WebAuthn origin for `native.rpID`.
//! The verifier is webauthn-rs. Ceremony state stays in
//! `auth_passkey_challenges`; the client only receives the id. There is no signup without
//! a password: authentication signs in a user that already has the credential.
//! Registering or removing requires an `auth_time` from the last 10 minutes, or a
//! session created in that window. Otherwise, 401 `reauthentication required`.
//! The counter is read with `FOR UPDATE` and is never decreased.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use base64::Engine as _;
use rand::RngCore;
use rand::rngs::OsRng;
use serde_json::{Map, Value, json};
use webauthn_rs::prelude::{
    AttestationFormat, Base64UrlSafeData, CreationChallengeResponse, Credential, CredentialID,
    DiscoverableAuthentication, DiscoverableKey, Passkey, PasskeyRegistration, ParsedAttestation,
    PublicKeyCredential, RegisterPublicKeyCredential, Url, Uuid,
    Webauthn, WebauthnBuilder, WebauthnError,
};

use crate::auth::AuthConfig;
use crate::auth_audit::{self, Event};
use crate::auth_http::{allowed_origin, error, finish, json_body, json_ok, subject, user_identity};
use crate::auth_limits::{self, Attempt, Scope, SubjectKind};
use crate::auth_session::{self, SessionErr};
use crate::auth_totp::{self, GateErr, SignInReady};
use crate::subscribe::Engine;

const MAX_PASSKEYS: i64 = 10;
const USER_HANDLE_MAX: usize = 64;
const LOCK_CLASS: i32 = 7_243_008;
const SWEEP_BATCH: i64 = 5000;
const SWEEP_MAX_BATCHES: i64 = 8;
const DEFAULT_NAME: &str = "Passkey";
const KIND_REGISTER: &str = "register";
const KIND_AUTHENTICATE: &str = "authenticate";
const KIND_STEP_UP: &str = "step_up";
const MSG_BAD: &str = "invalid code";
const MSG_NOT_CONFIGURED: &str = "passkey is not configured";
const MSG_TOO_MANY: &str = "too many passkeys";
const MSG_DUP_CHALLENGE: &str = "duplicate challenge (23505)";
const MSG_DUP_PASSKEY: &str = "duplicate passkey (23505)";
const MSG_REAUTH: &str = "reauthentication required";
/// Window for registering or removing. The same value applies to `auth_time` and to `created_at`.
const RECENT_AUTH_SECS: i64 = 10 * 60;

const SWEEP_SQL: &str = "\
DELETE FROM auth_passkey_challenges WHERE id IN ( \
    SELECT id FROM auth_passkey_challenges \
    WHERE expires_at <= now() \
    ORDER BY expires_at \
    LIMIT $1)";

/// `true` when the assertion can be accepted. A new, higher counter is stored.
/// Both at zero is accepted. A positive value that does not advance, or a zero when
/// the stored counter has already advanced, is rejected.
pub fn counter_accepts(stored: u64, reported: u32) -> bool {
    let reported = u64::from(reported);
    (stored == 0 && reported == 0) || reported > stored
}

/// Hostname shape of an RP ID: no scheme, port, or path. An IPv4 address is not allowed.
pub fn rp_id_shape(id: &str) -> bool {
    if id.is_empty() || id.len() > 253 || id.starts_with('.') || id.ends_with('.') {
        return false;
    }
    let labels: Vec<&str> = id.split('.').collect();
    if labels.len() == 4 && labels.iter().all(|label| label.bytes().all(|byte| byte.is_ascii_digit())) {
        return false;
    }
    labels.iter().all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    })
}

/// `https` with the RP ID as the effective domain, or `http` only for `localhost`.
pub fn origin_for_rp(origin: &str, rp_id: &str) -> bool {
    if !rp_id_shape(rp_id) {
        return false;
    }
    let Some((scheme, rest)) = origin.split_once("://") else {
        return false;
    };
    if rest.is_empty()
        || rest.contains('/')
        || rest.contains('?')
        || rest.contains('#')
        || rest.contains('@')
        || rest.contains('[')
    {
        return false;
    }
    let host = match rest.rsplit_once(':') {
        Some((host, port))
            if !host.is_empty() && !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            host
        }
        Some(_) => return false,
        None => rest,
    };
    if host.eq_ignore_ascii_case(rp_id) {
        // The RP ID is compared exactly as configured: the builder does not lowercase it.
        if host != rp_id && !host.ends_with(&format!(".{rp_id}")) {
            return false;
        }
    }
    let domain_ok = host == rp_id || host.ends_with(&format!(".{rp_id}"));
    match scheme {
        "https" => domain_ok,
        "http" => domain_ok && host == "localhost",
        _ => false,
    }
}

struct Spent {
    ip: String,
    account: Option<String>,
}

enum Fail {
    Response(Box<Response>),
    /// The signature is invalid. The challenge stays alive.
    BadSig { user: String },
    /// The signature is valid but cannot be accepted. The challenge is consumed in the transaction.
    Policy { status: StatusCode, message: &'static str },
}

pub async fn sweep(pool: &sqlx::PgPool) -> Result<(), String> {
    let mut total = 0_u64;
    let mut full = 0_i64;
    for _ in 0..SWEEP_MAX_BATCHES {
        let done = sqlx::query(SWEEP_SQL)
            .bind(SWEEP_BATCH)
            .execute(pool)
            .await
            .map_err(|_| "database error".to_string())?
            .rows_affected();
        total += done;
        if done < SWEEP_BATCH as u64 {
            if total > 0 {
                eprintln!("passkey sweep: {total} rows");
            }
            return Ok(());
        }
        full += 1;
    }
    if full == SWEEP_MAX_BATCHES {
        eprintln!("passkey sweep: {total} rows (pass limit reached; the rest continues later)");
    }
    Ok(())
}

pub async fn register_start(
    State(engine): State<Arc<Engine>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    let (origin, headers, value) = match read_json(&engine, request).await {
        Ok(read) => read,
        Err(response) => return *response,
    };
    if !only_keys(&value, &[]) {
        return finish(origin.as_deref(), error(StatusCode::BAD_REQUEST, "invalid json"));
    }
    let webauthn = match gate(&engine, origin.as_deref()) {
        Ok(webauthn) => webauthn,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    let opened = match open_native(&engine, &headers).await {
        Ok(opened) => opened,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    if let Err(response) = require_recent(&engine, &opened).await {
        return finish(origin.as_deref(), *response);
    }
    let ip = client_ip(&engine, peer.ip(), &headers);
    // The start attempt is never refunded, even on success: same as authentication.
    if let Err(response) = take_both(&engine, &ip, &opened.user).await {
        return finish(origin.as_deref(), *response);
    }
    match register_start_tx(&engine, &webauthn, &opened.user, &opened.sid).await {
        Ok(body) => finish(origin.as_deref(), json_ok(body)),
        Err(response) => finish(origin.as_deref(), *response),
    }
}

pub async fn register_complete(
    State(engine): State<Arc<Engine>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    let (origin, headers, value) = match read_json(&engine, request).await {
        Ok(read) => read,
        Err(response) => return *response,
    };
    let parsed = match register_body(&value) {
        Ok(parsed) => parsed,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    let webauthn = match gate(&engine, origin.as_deref()) {
        Ok(webauthn) => webauthn,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    let opened = match open_native(&engine, &headers).await {
        Ok(opened) => opened,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    if let Err(response) = require_recent(&engine, &opened).await {
        return finish(origin.as_deref(), *response);
    }
    let ip = client_ip(&engine, peer.ip(), &headers);
    let spent = match take_both(&engine, &ip, &opened.user).await {
        Ok(spent) => spent,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    match register_complete_tx(&engine, &webauthn, &opened.user, &opened.sid, &parsed).await {
        Ok(body) => {
            give_back(&engine, &spent).await;
            finish(origin.as_deref(), json_ok(body))
        }
        Err(response) => finish(origin.as_deref(), *response),
    }
}

pub async fn authenticate_start(
    State(engine): State<Arc<Engine>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    let (origin, headers, value) = match read_json(&engine, request).await {
        Ok(read) => read,
        Err(response) => return *response,
    };
    let step_up = match step_flag(&value) {
        Ok(flag) => flag,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    let webauthn = match gate(&engine, origin.as_deref()) {
        Ok(webauthn) => webauthn,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    let user = if step_up {
        match native_session(&engine, &headers).await {
            Ok((user, _)) => Some(user),
            Err(response) => return finish(origin.as_deref(), *response),
        }
    } else {
        None
    };
    let ip = client_ip(&engine, peer.ip(), &headers);
    if !step_up && let Err(response) = take_ip(&engine, &ip).await {
        return finish(origin.as_deref(), *response);
    }
    match auth_start_tx(&engine, &webauthn, user.as_deref(), step_up).await {
        Ok(body) => finish(origin.as_deref(), json_ok(body)),
        Err(response) => finish(origin.as_deref(), *response),
    }
}

pub async fn authenticate_complete(
    State(engine): State<Arc<Engine>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    let (origin, headers, value) = match read_json(&engine, request).await {
        Ok(read) => read,
        Err(response) => return *response,
    };
    let parsed = match auth_body(&value) {
        Ok(parsed) => parsed,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    let webauthn = match gate(&engine, origin.as_deref()) {
        Ok(webauthn) => webauthn,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    let ip = client_ip(&engine, peer.ip(), &headers);
    let mut spent = match take_ip(&engine, &ip).await {
        Ok(spent) => spent,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    let outcome = authenticate_complete_tx(&engine, &webauthn, &headers, &parsed, &mut spent).await;
    match outcome {
        Ok(body) => {
            give_back(&engine, &spent).await;
            finish(origin.as_deref(), json_ok(body))
        }
        Err(Fail::BadSig { user }) => {
            let _ = auth_audit::append(engine.pool(), Event::SignInFailure, Some(&user), None, &json!({})).await;
            finish(origin.as_deref(), error(StatusCode::BAD_REQUEST, MSG_BAD))
        }
        Err(Fail::Response(response)) => finish(origin.as_deref(), *response),
        Err(Fail::Policy { status, message }) => finish(origin.as_deref(), error(status, message)),
    }
}

pub async fn list(
    State(engine): State<Arc<Engine>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    managed(&engine, peer, request, &[], false, |engine, user, _value| async move {
        list_tx(&engine, &user).await
    })
    .await
}

pub async fn rename(
    State(engine): State<Arc<Engine>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    managed(&engine, peer, request, &["id", "name"], false, |engine, user, value| async move {
        let id = match hex_id(&value, "id") {
            Some(id) => id,
            None => return Err(bad(StatusCode::BAD_REQUEST, "invalid json")),
        };
        let name = match value.get("name").and_then(Value::as_str) {
            Some(name) if name_ok(name) => name.to_string(),
            _ => return Err(bad(StatusCode::BAD_REQUEST, "invalid json")),
        };
        rename_tx(&engine, &user, &id, &name).await
    })
    .await
}

pub async fn remove(
    State(engine): State<Arc<Engine>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    managed(&engine, peer, request, &["id"], true, |engine, user, value| async move {
        let id = match hex_id(&value, "id") {
            Some(id) => id,
            None => return Err(bad(StatusCode::BAD_REQUEST, "invalid json")),
        };
        remove_tx(&engine, &user, &id).await
    })
    .await
}

struct RegisterIn {
    id: String,
    credential: RegisterPublicKeyCredential,
    name: String,
}

struct AuthIn {
    id: String,
    credential: PublicKeyCredential,
}

async fn managed<F, Fut>(
    engine: &Arc<Engine>,
    peer: SocketAddr,
    request: Request,
    keys: &[&str],
    recent: bool,
    run: F,
) -> Response
where
    F: FnOnce(Arc<Engine>, String, Value) -> Fut,
    Fut: std::future::Future<Output = Result<Value, Box<Response>>>,
{
    let (origin, headers, value) = match read_json(engine, request).await {
        Ok(read) => read,
        Err(response) => return *response,
    };
    if !only_keys(&value, keys) {
        return finish(origin.as_deref(), error(StatusCode::BAD_REQUEST, "invalid json"));
    }
    if let Err(response) = gate(engine, origin.as_deref()) {
        return finish(origin.as_deref(), *response);
    }
    let opened = match open_native(engine, &headers).await {
        Ok(opened) => opened,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    if recent && let Err(response) = require_recent(engine, &opened).await {
        return finish(origin.as_deref(), *response);
    }
    let ip = client_ip(engine, peer.ip(), &headers);
    let spent = match take_both(engine, &ip, &opened.user).await {
        Ok(spent) => spent,
        Err(response) => return finish(origin.as_deref(), *response),
    };
    match run(Arc::clone(engine), opened.user, value).await {
        Ok(body) => {
            give_back(engine, &spent).await;
            finish(origin.as_deref(), json_ok(body))
        }
        Err(response) => finish(origin.as_deref(), *response),
    }
}

async fn register_start_tx(
    engine: &Engine,
    webauthn: &Webauthn,
    user: &str,
    _sid: &str,
) -> Result<Value, Box<Response>> {
    let rp_id = rp_of(engine)?.to_string();
    if user.is_empty() || user.len() > USER_HANDLE_MAX {
        return Err(bad(StatusCode::BAD_REQUEST, MSG_BAD));
    }
    let mut tx = engine.pool().begin().await.map_err(db_response)?;
    lock_user(&mut tx, user).await?;
    if auth_session::user_disabled(&mut *tx, user).await.map_err(db_response)? {
        return Err(bad(StatusCode::UNAUTHORIZED, "NOT_LOGGED_IN"));
    }
    // The cap check runs before reading `public_key`, so an unreadable row cannot hide the 409.
    let count: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM auth_passkeys WHERE user_id = $1")
        .bind(user)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_response)?;
    if count >= MAX_PASSKEYS {
        return Err(bad(StatusCode::CONFLICT, MSG_TOO_MANY));
    }
    if mixed_rp(&mut tx, user, &rp_id).await? {
        return Err(bad(StatusCode::BAD_REQUEST, MSG_BAD));
    }
    let exclude = load_user_keys(&mut tx, user).await?;
    let (ccr, state) = webauthn
        .start_passkey_registration(Uuid::nil(), user, user, Some(exclude))
        .map_err(|_| {
            eprintln!("vitral: auth passkey: could not build the challenge");
            internal()
        })?;
    let body = creation_body(&ccr, user).map_err(|_| internal())?;
    let state_json = serde_json::to_value(&state).map_err(|_| {
        eprintln!("vitral: auth passkey: could not store the challenge");
        internal()
    })?;
    let id = fresh_id();
    sqlx::query(
        "UPDATE auth_passkey_challenges SET consumed_at = now() \
         WHERE user_id = $1 AND kind = $2 AND consumed_at IS NULL",
    )
    .bind(user)
    .bind(KIND_REGISTER)
    .execute(&mut *tx)
    .await
    .map_err(db_response)?;
    sqlx::query(
        "INSERT INTO auth_passkey_challenges (id, user_id, kind, state, expires_at) \
         VALUES ($1, $2, $3, $4, now() + interval '5 minutes')",
    )
    .bind(&id)
    .bind(user)
    .bind(KIND_REGISTER)
    .bind(sqlx::types::Json(&state_json))
    .execute(&mut *tx)
    .await
    .map_err(db_challenge)?;
    tx.commit().await.map_err(db_response)?;
    let mut body = body;
    body["id"] = json!(id);
    Ok(body)
}

async fn register_complete_tx(
    engine: &Engine,
    webauthn: &Webauthn,
    user: &str,
    sid: &str,
    input: &RegisterIn,
) -> Result<Value, Box<Response>> {
    let rp_id = rp_of(engine)?.to_string();
    let mut tx = engine.pool().begin().await.map_err(db_response)?;
    lock_user(&mut tx, user).await?;
    if auth_session::user_disabled(&mut *tx, user).await.map_err(db_response)? {
        return Err(bad(StatusCode::UNAUTHORIZED, "NOT_LOGGED_IN"));
    }
    let Some(state) = lock_challenge(&mut tx, &input.id).await? else {
        return Err(bad(StatusCode::BAD_REQUEST, MSG_BAD));
    };
    if state.kind != KIND_REGISTER || state.user_id.as_deref() != Some(user) {
        return Err(bad(StatusCode::BAD_REQUEST, MSG_BAD));
    }
    let saved: PasskeyRegistration = serde_json::from_value(state.state.0).map_err(|_| {
        eprintln!("vitral: auth passkey: unreadable challenge");
        internal()
    })?;
    let created = match webauthn.finish_passkey_registration(&input.credential, &saved) {
        Ok(passkey) => without_attestation(passkey),
        Err(_) => {
            eprintln!("vitral: auth passkey: verification rejected");
            return Err(bad(StatusCode::BAD_REQUEST, MSG_BAD));
        }
    };
    if auth_session::user_disabled(&mut *tx, user).await.map_err(db_response)? {
        consume_challenge(&mut tx, &input.id).await?;
        tx.commit().await.map_err(db_response)?;
        return Err(bad(StatusCode::UNAUTHORIZED, "NOT_LOGGED_IN"));
    }
    if mixed_rp(&mut tx, user, &rp_id).await? {
        consume_challenge(&mut tx, &input.id).await?;
        tx.commit().await.map_err(db_response)?;
        return Err(bad(StatusCode::BAD_REQUEST, MSG_BAD));
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM auth_passkeys WHERE user_id = $1")
        .bind(user)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_response)?;
    if count >= MAX_PASSKEYS {
        return Err(bad(StatusCode::CONFLICT, MSG_TOO_MANY));
    }
    let id = fresh_id();
    let cred_id = created.cred_id().as_ref().to_vec();
    let transports = transport_names(&created);
    let counter = i64::from(credential_of(&created).counter);
    sqlx::query(
        "INSERT INTO auth_passkeys \
            (id, user_id, credential_id, public_key, counter, transports, name, rp_id) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(&id)
    .bind(user)
    .bind(cred_id)
    .bind(sqlx::types::Json(&created))
    .bind(counter)
    .bind(&transports)
    .bind(&input.name)
    .bind(&rp_id)
    .execute(&mut *tx)
    .await
    .map_err(db_passkey)?;
    consume_challenge(&mut tx, &input.id).await?;
    auth_audit::append(&mut *tx, Event::FactorAdd, Some(user), Some(sid), &json!({ "method": "passkey" }))
        .await
        .map_err(|_| {
            eprintln!("vitral: auth passkey: database error");
            internal()
        })?;
    tx.commit().await.map_err(db_response)?;
    Ok(json!({ "id": id, "name": input.name }))
}

async fn auth_start_tx(
    engine: &Engine,
    webauthn: &Webauthn,
    user: Option<&str>,
    step_up: bool,
) -> Result<Value, Box<Response>> {
    let (mut response, state) = webauthn.start_discoverable_authentication().map_err(|_| {
        eprintln!("vitral: auth passkey: could not build the challenge");
        internal()
    })?;
    response.mediation = None;
    if !response.public_key.allow_credentials.is_empty() {
        eprintln!("vitral: auth passkey: could not build the challenge");
        return Err(internal());
    }
    let mut tx = engine.pool().begin().await.map_err(db_response)?;
    if let Some(user) = user
        && auth_session::user_disabled(&mut *tx, user).await.map_err(db_response)?
    {
        return Err(bad(StatusCode::UNAUTHORIZED, "NOT_LOGGED_IN"));
    }
    let state_json = serde_json::to_value(&state).map_err(|_| {
        eprintln!("vitral: auth passkey: could not store the challenge");
        internal()
    })?;
    let id = fresh_id();
    let kind = if step_up { KIND_STEP_UP } else { KIND_AUTHENTICATE };
    sqlx::query(
        "INSERT INTO auth_passkey_challenges (id, user_id, kind, state, expires_at) \
         VALUES ($1, $2, $3, $4, now() + interval '5 minutes')",
    )
    .bind(&id)
    .bind(user)
    .bind(kind)
    .bind(sqlx::types::Json(&state_json))
    .execute(&mut *tx)
    .await
    .map_err(db_challenge)?;
    tx.commit().await.map_err(db_response)?;
    let mut body = serde_json::to_value(&response).map_err(|_| internal())?;
    body["id"] = json!(id);
    Ok(body)
}

async fn authenticate_complete_tx(
    engine: &Engine,
    webauthn: &Webauthn,
    headers: &HeaderMap,
    input: &AuthIn,
    spent: &mut Spent,
) -> Result<Value, Fail> {
    let rp_id = rp_of(engine).map_err(Fail::Response)?.to_string();
    let cred_id = input.credential.raw_id.as_ref();
    let preview = preview_key(engine, cred_id).await.map_err(Fail::Response)?;
    let Some(preview) = preview else {
        return Err(Fail::Response(bad(StatusCode::BAD_REQUEST, MSG_BAD)));
    };
    if !account_ok(&preview.user_id) {
        return Err(Fail::Response(bad(StatusCode::BAD_REQUEST, MSG_BAD)));
    }
    take_account(engine, &preview.user_id).await.map_err(Fail::Response)?;
    spent.account = Some(preview.user_id.clone());

    let mut tx = engine.pool().begin().await.map_err(fail_db)?;
    let Some(challenge) = lock_challenge(&mut tx, &input.id).await.map_err(Fail::Response)? else {
        return Err(Fail::Response(bad(StatusCode::BAD_REQUEST, MSG_BAD)));
    };
    let step = match challenge.kind.as_str() {
        KIND_AUTHENTICATE => None,
        KIND_STEP_UP => {
            let (user, sid) = native_session(engine, headers).await.map_err(Fail::Response)?;
            if challenge.user_id.as_deref() != Some(user.as_str()) || preview.user_id != user {
                return Err(Fail::Response(bad(StatusCode::BAD_REQUEST, MSG_BAD)));
            }
            Some((user, sid))
        }
        _ => return Err(Fail::Response(bad(StatusCode::BAD_REQUEST, MSG_BAD))),
    };
    let Some(row) = lock_key(&mut tx, cred_id).await.map_err(Fail::Response)? else {
        return Err(Fail::Response(bad(StatusCode::BAD_REQUEST, MSG_BAD)));
    };
    if row.user_id != preview.user_id {
        return Err(Fail::Response(bad(StatusCode::BAD_REQUEST, MSG_BAD)));
    }
    let Some(stored_u32) = u32::try_from(row.counter).ok().filter(|_| row.counter >= 0) else {
        return Err(Fail::Response(bad(StatusCode::BAD_REQUEST, MSG_BAD)));
    };
    let saved: DiscoverableAuthentication = serde_json::from_value(challenge.state.0).map_err(|_| {
        eprintln!("vitral: auth passkey: unreadable challenge");
        Fail::Response(internal())
    })?;
    let keyed = with_counter(&row.public_key.0, stored_u32);
    let result = match webauthn.finish_discoverable_authentication(
        &input.credential,
        saved,
        &[DiscoverableKey::from(keyed.clone())],
    ) {
        Ok(result) => result,
        Err(WebauthnError::CredentialPossibleCompromise) => {
            return reject_assertion(tx, &input.id, &row.user_id, StatusCode::BAD_REQUEST, MSG_BAD).await;
        }
        Err(_) => {
            eprintln!("vitral: auth passkey: verification rejected");
            return Err(Fail::BadSig { user: row.user_id });
        }
    };
    if !counter_accepts(u64::from(stored_u32), result.counter()) {
        return reject_assertion(tx, &input.id, &row.user_id, StatusCode::BAD_REQUEST, MSG_BAD).await;
    }
    if row.rp_id != rp_id {
        return reject_assertion(tx, &input.id, &row.user_id, StatusCode::BAD_REQUEST, MSG_BAD).await;
    }
    if auth_session::user_disabled(&mut *tx, &row.user_id).await.map_err(fail_db)? {
        return reject_assertion(tx, &input.id, &row.user_id, StatusCode::UNAUTHORIZED, "NOT_LOGGED_IN").await;
    }
    let body = accept_assertion(engine, &mut tx, &input.id, &row, keyed, &result, step).await?;
    tx.commit().await.map_err(fail_db)?;
    Ok(body)
}

async fn accept_assertion(
    engine: &Engine,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    challenge_id: &str,
    row: &KeyRow,
    mut passkey: Passkey,
    result: &webauthn_rs::prelude::AuthenticationResult,
    step: Option<(String, String)>,
) -> Result<Value, Fail> {
    passkey.update_credential(result);
    let new_counter = i64::from(result.counter());
    let wrote = sqlx::query(
        "UPDATE auth_passkeys SET counter = $2, public_key = $3 WHERE id = $1 AND counter = $4",
    )
    .bind(&row.id)
    .bind(new_counter)
    .bind(sqlx::types::Json(&passkey))
    .bind(row.counter)
    .execute(&mut **tx)
    .await
    .map_err(fail_db)?
    .rows_affected();
    if wrote != 1 {
        eprintln!("vitral: auth passkey: database error");
        return Err(Fail::Response(internal()));
    }
    consume_challenge(tx, challenge_id).await.map_err(Fail::Response)?;
    let profile = profile_of(tx, &row.user_id).await.map_err(Fail::Response)?;
    issued_body(engine, tx, &row.user_id, &profile, step).await
}

async fn issued_body(
    engine: &Engine,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user_id: &str,
    profile: &Map<String, Value>,
    step: Option<(String, String)>,
) -> Result<Value, Fail> {
    if let Some((user, sid)) = step {
        let access = engine
            .auth()
            .issue_access_token_amr(&user, &sid, profile, Some(&["passkey"]))
            .await
            .map_err(|_| {
                eprintln!("vitral: auth passkey: could not sign the token");
                Fail::Response(internal())
            })?;
        return Ok(json!({ "accessToken": access }));
    }
    match auth_totp::finish_sign_in(engine, tx, user_id, "passkey", profile).await {
        Ok(SignInReady::Tokens { access_token, refresh_token }) => {
            Ok(json!({ "accessToken": access_token, "refreshToken": refresh_token }))
        }
        Ok(SignInReady::Mfa { id, token }) => Ok(json!({ "mfaRequired": true, "id": id, "mfaToken": token })),
        Err(err) => {
            let (status, message) = gate_http(&err);
            Err(Fail::Response(bad(status, message)))
        }
    }
}

async fn reject_assertion(
    mut tx: sqlx::Transaction<'_, sqlx::Postgres>,
    challenge_id: &str,
    user: &str,
    status: StatusCode,
    message: &'static str,
) -> Result<Value, Fail> {
    consume_challenge(&mut tx, challenge_id).await.map_err(Fail::Response)?;
    auth_audit::append(&mut *tx, Event::SignInFailure, Some(user), None, &json!({}))
        .await
        .map_err(|_| {
            eprintln!("vitral: auth passkey: database error");
            Fail::Response(internal())
        })?;
    tx.commit().await.map_err(fail_db)?;
    Err(Fail::Policy { status, message })
}

async fn list_tx(engine: &Engine, user: &str) -> Result<Value, Box<Response>> {
    let rows: Vec<ListRow> = sqlx::query_as(
        "SELECT id, name, transports, created_at, credential_id FROM auth_passkeys \
         WHERE user_id = $1 ORDER BY created_at, id",
    )
    .bind(user)
    .fetch_all(engine.pool())
    .await
    .map_err(db_response)?;
    let passkeys: Vec<Value> = rows
        .iter()
        .map(|row| {
            json!({
                "id": row.id,
                "name": row.name,
                "transports": row.transports,
                "createdAt": row.created_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                "credentialId": base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&row.credential_id),
            })
        })
        .collect();
    Ok(json!({ "passkeys": passkeys }))
}

async fn rename_tx(engine: &Engine, user: &str, id: &str, name: &str) -> Result<Value, Box<Response>> {
    let mut tx = engine.pool().begin().await.map_err(db_response)?;
    if auth_session::user_disabled(&mut *tx, user).await.map_err(db_response)? {
        return Err(bad(StatusCode::UNAUTHORIZED, "NOT_LOGGED_IN"));
    }
    let wrote = sqlx::query("UPDATE auth_passkeys SET name = $3 WHERE id = $1 AND user_id = $2")
        .bind(id)
        .bind(user)
        .bind(name)
        .execute(&mut *tx)
        .await
        .map_err(db_response)?
        .rows_affected();
    if wrote != 1 {
        return Err(bad(StatusCode::BAD_REQUEST, MSG_BAD));
    }
    tx.commit().await.map_err(db_response)?;
    Ok(json!({ "id": id, "name": name }))
}

async fn remove_tx(engine: &Engine, user: &str, id: &str) -> Result<Value, Box<Response>> {
    let mut tx = engine.pool().begin().await.map_err(db_response)?;
    if auth_session::user_disabled(&mut *tx, user).await.map_err(db_response)? {
        return Err(bad(StatusCode::UNAUTHORIZED, "NOT_LOGGED_IN"));
    }
    let sid: Option<String> = None;
    let wrote = sqlx::query("DELETE FROM auth_passkeys WHERE id = $1 AND user_id = $2")
        .bind(id)
        .bind(user)
        .execute(&mut *tx)
        .await
        .map_err(db_response)?
        .rows_affected();
    if wrote != 1 {
        return Err(bad(StatusCode::BAD_REQUEST, MSG_BAD));
    }
    auth_audit::append(&mut *tx, Event::FactorRemove, Some(user), sid.as_deref(), &json!({ "method": "passkey" }))
        .await
        .map_err(|_| {
            eprintln!("vitral: auth passkey: database error");
            internal()
        })?;
    tx.commit().await.map_err(db_response)?;
    Ok(json!({ "ok": true }))
}

#[derive(sqlx::FromRow)]
struct KeyPreview {
    user_id: String,
}

#[derive(sqlx::FromRow)]
struct KeyRow {
    id: String,
    user_id: String,
    public_key: sqlx::types::Json<Passkey>,
    counter: i64,
    rp_id: String,
}

#[derive(sqlx::FromRow)]
struct ChallengeRow {
    user_id: Option<String>,
    kind: String,
    state: sqlx::types::Json<Value>,
}

#[derive(sqlx::FromRow)]
struct ListRow {
    id: String,
    name: String,
    transports: Vec<String>,
    created_at: chrono::DateTime<chrono::Utc>,
    credential_id: Vec<u8>,
}

async fn preview_key(engine: &Engine, cred_id: &[u8]) -> Result<Option<KeyPreview>, Box<Response>> {
    sqlx::query_as("SELECT user_id FROM auth_passkeys WHERE credential_id = $1")
        .bind(cred_id)
        .fetch_optional(engine.pool())
        .await
        .map_err(db_response)
}

async fn lock_key(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    cred_id: &[u8],
) -> Result<Option<KeyRow>, Box<Response>> {
    sqlx::query_as(
        "SELECT id, user_id, public_key, counter, rp_id FROM auth_passkeys \
         WHERE credential_id = $1 FOR UPDATE",
    )
    .bind(cred_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_response)
}

async fn lock_challenge(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: &str,
) -> Result<Option<ChallengeRow>, Box<Response>> {
    sqlx::query_as(
        "SELECT user_id, kind, state FROM auth_passkey_challenges \
         WHERE id = $1 AND consumed_at IS NULL AND expires_at > now() FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_response)
}

async fn consume_challenge(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: &str,
) -> Result<(), Box<Response>> {
    let wrote = sqlx::query(
        "UPDATE auth_passkey_challenges SET consumed_at = now() WHERE id = $1 AND consumed_at IS NULL",
    )
    .bind(id)
    .execute(&mut **tx)
    .await
    .map_err(db_response)?
    .rows_affected();
    if wrote == 1 {
        Ok(())
    } else {
        eprintln!("vitral: auth passkey: database error");
        Err(internal())
    }
}

async fn load_user_keys(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user: &str,
) -> Result<Vec<CredentialID>, Box<Response>> {
    let rows: Vec<sqlx::types::Json<Passkey>> =
        sqlx::query_scalar("SELECT public_key FROM auth_passkeys WHERE user_id = $1 ORDER BY created_at, id")
            .bind(user)
            .fetch_all(&mut **tx)
            .await
            .map_err(db_response)?;
    Ok(rows.into_iter().map(|key| key.0.cred_id().clone()).collect())
}

async fn mixed_rp(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user: &str,
    rp_id: &str,
) -> Result<bool, Box<Response>> {
    let mixed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM auth_passkeys WHERE user_id = $1 AND rp_id <> $2)",
    )
    .bind(user)
    .bind(rp_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(db_response)?;
    Ok(mixed)
}

async fn profile_of(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    user: &str,
) -> Result<Map<String, Value>, Box<Response>> {
    let email: Option<String> = sqlx::query_scalar(
        "SELECT email FROM auth_verified_emails WHERE user_id = $1 ORDER BY email LIMIT 1",
    )
    .bind(user)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_response)?;
    let mut profile = Map::new();
    if let Some(email) = email.filter(|value| profile_text_ok(value)) {
        profile.insert("email".into(), Value::String(email));
    }
    Ok(profile)
}

async fn lock_user(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, user: &str) -> Result<(), Box<Response>> {
    sqlx::query("SELECT pg_advisory_xact_lock($1, hashtext($2))")
        .bind(LOCK_CLASS)
        .bind(user)
        .execute(&mut **tx)
        .await
        .map_err(db_response)?;
    Ok(())
}

fn gate(engine: &Engine, origin: Option<&str>) -> Result<Webauthn, Box<Response>> {
    if !engine.auth().native_active() {
        return Err(bad(StatusCode::BAD_REQUEST, "native auth is off"));
    }
    if !engine.auth().has_method("passkey") {
        return Err(bad(StatusCode::BAD_REQUEST, "method unavailable"));
    }
    let webauthn = webauthn_for(engine.auth()).ok_or_else(|| bad(StatusCode::BAD_REQUEST, MSG_NOT_CONFIGURED))?;
    if let Some(origin) = origin {
        let rp = engine.auth().passkey_rp_id().unwrap_or("");
        if !origin_for_rp(origin, rp) {
            return Err(bad(StatusCode::FORBIDDEN, "origin not allowed"));
        }
    }
    Ok(webauthn)
}

fn rp_of(engine: &Engine) -> Result<&str, Box<Response>> {
    engine
        .auth()
        .passkey_rp_id()
        .filter(|id| rp_id_shape(id))
        .ok_or_else(|| bad(StatusCode::BAD_REQUEST, MSG_NOT_CONFIGURED))
}

fn webauthn_for(auth: &AuthConfig) -> Option<Webauthn> {
    let rp_id = auth.passkey_rp_id().filter(|id| rp_id_shape(id))?;
    let mut urls = Vec::new();
    for origin in auth.allowed_origin_list() {
        if !origin_for_rp(origin, rp_id) {
            continue;
        }
        let Ok(url) = Url::parse(origin) else {
            continue;
        };
        if WebauthnBuilder::new(rp_id, &url).is_err() {
            continue;
        }
        urls.push(url);
    }
    let (first, rest) = urls.split_first()?;
    let mut builder = WebauthnBuilder::new(rp_id, first).ok()?;
    builder = builder.rp_name(auth.passkey_rp_name());
    for url in rest {
        builder = builder.append_allowed_origin(url);
    }
    builder.build().ok()
}

fn creation_body(ccr: &CreationChallengeResponse, user_id: &str) -> Result<Value, ()> {
    let mut ccr = ccr.clone();
    ccr.public_key.user.id = Base64UrlSafeData::from(user_id.as_bytes().to_vec());
    ccr.public_key.user.name = user_id.to_string();
    ccr.public_key.user.display_name = user_id.to_string();
    let mut body = serde_json::to_value(&ccr).map_err(|_| ())?;
    if let Some(sel) = body.get_mut("publicKey").and_then(|value| value.get_mut("authenticatorSelection")) {
        sel["residentKey"] = json!("preferred");
        sel["requireResidentKey"] = json!(false);
    }
    Ok(body)
}

fn without_attestation(passkey: Passkey) -> Passkey {
    let mut cred: Credential = passkey.into();
    cred.attestation = ParsedAttestation::default();
    cred.attestation_format = AttestationFormat::None;
    Passkey::from(cred)
}

fn with_counter(passkey: &Passkey, counter: u32) -> Passkey {
    let mut cred: Credential = passkey.clone().into();
    cred.counter = counter;
    Passkey::from(cred)
}

fn credential_of(passkey: &Passkey) -> Credential {
    passkey.clone().into()
}

fn transport_names(passkey: &Passkey) -> Vec<String> {
    credential_of(passkey)
        .transports
        .unwrap_or_default()
        .into_iter()
        .map(|item| item.to_string())
        .collect()
}

fn register_body(value: &Value) -> Result<RegisterIn, Box<Response>> {
    if !only_keys(value, &["id", "credential", "name"]) {
        return Err(bad(StatusCode::BAD_REQUEST, "invalid json"));
    }
    let Some(id) = hex_id(value, "id") else {
        return Err(bad(StatusCode::BAD_REQUEST, "invalid json"));
    };
    if !value.get("credential").is_some_and(Value::is_object) {
        return Err(bad(StatusCode::BAD_REQUEST, "invalid json"));
    }
    let name = match value.get("name") {
        None | Some(Value::Null) => DEFAULT_NAME.to_string(),
        Some(Value::String(name)) if name_ok(name) => name.clone(),
        _ => return Err(bad(StatusCode::BAD_REQUEST, "invalid json")),
    };
    let credential: RegisterPublicKeyCredential = serde_json::from_value(value["credential"].clone()).map_err(|_| {
        bad(StatusCode::BAD_REQUEST, MSG_BAD)
    })?;
    Ok(RegisterIn { id, credential, name })
}

fn auth_body(value: &Value) -> Result<AuthIn, Box<Response>> {
    if !only_keys(value, &["id", "credential"]) {
        return Err(bad(StatusCode::BAD_REQUEST, "invalid json"));
    }
    let Some(id) = hex_id(value, "id") else {
        return Err(bad(StatusCode::BAD_REQUEST, "invalid json"));
    };
    if !value.get("credential").is_some_and(Value::is_object) {
        return Err(bad(StatusCode::BAD_REQUEST, "invalid json"));
    }
    let credential: PublicKeyCredential = serde_json::from_value(value["credential"].clone()).map_err(|_| {
        bad(StatusCode::BAD_REQUEST, MSG_BAD)
    })?;
    Ok(AuthIn { id, credential })
}

fn step_flag(value: &Value) -> Result<bool, Box<Response>> {
    if !only_keys(value, &["stepUp"]) {
        return Err(bad(StatusCode::BAD_REQUEST, "invalid json"));
    }
    match value.get("stepUp") {
        None => Ok(false),
        Some(Value::Bool(flag)) => Ok(*flag),
        _ => Err(bad(StatusCode::BAD_REQUEST, "invalid json")),
    }
}

fn only_keys(value: &Value, keys: &[&str]) -> bool {
    value.as_object().is_some_and(|map| map.keys().all(|key| keys.contains(&key.as_str())))
}

fn hex_id(value: &Value, key: &str) -> Option<String> {
    let text = value.get(key).and_then(Value::as_str)?;
    if text.len() == 32 && text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Some(text.to_string())
    } else {
        None
    }
}

fn name_ok(name: &str) -> bool {
    let len = name.chars().count();
    (1..=64).contains(&len) && !name.chars().any(|ch| ch.is_control())
}

fn profile_text_ok(text: &str) -> bool {
    !text.is_empty() && text.len() <= 256 && !text.chars().any(|ch| ch.is_control())
}

fn account_ok(subject: &str) -> bool {
    !subject.is_empty()
        && subject.len() <= 256
        && !subject.chars().any(|ch| ch.is_whitespace() || ch.is_control() || ch == '@')
}

fn fresh_id() -> String {
    let mut bytes = [0_u8; 16];
    OsRng.fill_bytes(&mut bytes);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(32);
    for byte in bytes {
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    out
}

fn gate_http(err: &GateErr) -> (StatusCode, &'static str) {
    match err {
        GateErr::Session(session) => (session_status(*session), session.message()),
        GateErr::Duplicate => (StatusCode::CONFLICT, MSG_DUP_CHALLENGE),
        GateErr::Internal => (StatusCode::INTERNAL_SERVER_ERROR, "internal error"),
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

async fn read_json(engine: &Engine, request: Request) -> Result<(Option<String>, HeaderMap, Value), Box<Response>> {
    let (parts, body) = request.into_parts();
    let origin = allowed_origin(engine, &parts.headers)?;
    let value = json_body(body).await.map_err(|response| Box::new(finish(origin.as_deref(), *response)))?;
    Ok((origin, parts.headers, value))
}

struct Bearer {
    user: String,
    sid: String,
    auth_time: Option<u64>,
}

async fn open_native(engine: &Engine, headers: &HeaderMap) -> Result<Bearer, Box<Response>> {
    let identity = user_identity(engine, headers).await?;
    let Some(user) = subject(&identity).filter(|user| account_ok(user)) else {
        return Err(bad(StatusCode::UNAUTHORIZED, "invalid token"));
    };
    let Some(sid) = identity.sid.as_deref().filter(|sid| !sid.is_empty()) else {
        return Err(bad(StatusCode::UNAUTHORIZED, "invalid token"));
    };
    Ok(Bearer {
        user: user.to_string(),
        sid: sid.to_string(),
        auth_time: identity.value.get("auth_time").and_then(Value::as_u64),
    })
}

async fn native_session(engine: &Engine, headers: &HeaderMap) -> Result<(String, String), Box<Response>> {
    let opened = open_native(engine, headers).await?;
    Ok((opened.user, opened.sid))
}

/// `auth_time` is compared with `now_secs` (the clock that signed the access token). The session
/// is compared with the database `now()` (the clock behind `created_at`). Either one is enough.
fn auth_time_recent(stamp: Option<u64>) -> bool {
    let Some(stamp) = stamp else {
        return false;
    };
    match crate::auth::now_secs().checked_sub(stamp) {
        Some(age) => i64::try_from(age).is_ok_and(|age| age <= RECENT_AUTH_SECS),
        // An `auth_time` in the future was just issued.
        None => true,
    }
}

async fn require_recent(engine: &Engine, opened: &Bearer) -> Result<(), Box<Response>> {
    if auth_time_recent(opened.auth_time) {
        return Ok(());
    }
    let fresh: Option<bool> = sqlx::query_scalar(
        "SELECT created_at >= now() - ($3::bigint * interval '1 second') \
         FROM auth_sessions \
         WHERE id = $1 AND user_id = $2 AND revoked_at IS NULL AND expires_at > now()",
    )
    .bind(&opened.sid)
    .bind(&opened.user)
    .bind(RECENT_AUTH_SECS)
    .fetch_optional(engine.pool())
    .await
    .map_err(db_response)?;
    match fresh {
        Some(true) => Ok(()),
        Some(false) => Err(bad(StatusCode::UNAUTHORIZED, MSG_REAUTH)),
        None => Err(bad(StatusCode::UNAUTHORIZED, "NOT_LOGGED_IN")),
    }
}

fn client_ip(engine: &Engine, peer: std::net::IpAddr, headers: &HeaderMap) -> String {
    auth_limits::client_ip_from_headers(peer, engine.auth_proxy(), headers).to_string()
}

async fn take_ip(engine: &Engine, ip: &str) -> Result<Spent, Box<Response>> {
    match auth_limits::consume(engine.pool(), Scope::Passkey, SubjectKind::Ip, ip).await {
        Ok(Attempt::Allowed { .. }) => Ok(Spent { ip: ip.to_string(), account: None }),
        Ok(Attempt::Limited { retry_after_secs, .. }) => Err(Box::new(too_many(retry_after_secs))),
        Err(_) => {
            eprintln!("vitral: auth limit: database error");
            Err(internal())
        }
    }
}

async fn take_account(engine: &Engine, account: &str) -> Result<(), Box<Response>> {
    match auth_limits::consume(engine.pool(), Scope::Passkey, SubjectKind::Account, account).await {
        Ok(Attempt::Allowed { .. }) => Ok(()),
        Ok(Attempt::Limited { retry_after_secs, .. }) => Err(Box::new(too_many(retry_after_secs))),
        Err(_) => {
            eprintln!("vitral: auth limit: database error");
            Err(internal())
        }
    }
}

async fn take_both(engine: &Engine, ip: &str, account: &str) -> Result<Spent, Box<Response>> {
    let spent = take_ip(engine, ip).await?;
    take_account(engine, account).await?;
    Ok(Spent { ip: spent.ip, account: Some(account.to_string()) })
}

async fn give_back(engine: &Engine, spent: &Spent) {
    if auth_limits::refund(engine.pool(), Scope::Passkey, SubjectKind::Ip, &spent.ip).await.is_err() {
        eprintln!("vitral: auth limit: could not refund the attempt");
    }
    if let Some(account) = &spent.account
        && auth_limits::refund(engine.pool(), Scope::Passkey, SubjectKind::Account, account)
            .await
            .is_err()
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

fn fail_db(err: sqlx::Error) -> Fail {
    Fail::Response(db_response(err))
}

fn db_response(err: sqlx::Error) -> Box<Response> {
    if unique_violation(&err) {
        eprintln!("vitral: auth passkey: duplicate challenge (23505)");
        bad(StatusCode::CONFLICT, MSG_DUP_CHALLENGE)
    } else {
        eprintln!("vitral: auth passkey: database error");
        internal()
    }
}

fn db_challenge(err: sqlx::Error) -> Box<Response> {
    if unique_violation(&err) {
        eprintln!("vitral: auth passkey: duplicate challenge (23505)");
        bad(StatusCode::CONFLICT, MSG_DUP_CHALLENGE)
    } else {
        eprintln!("vitral: auth passkey: database error");
        internal()
    }
}

fn db_passkey(err: sqlx::Error) -> Box<Response> {
    if unique_violation(&err) {
        eprintln!("vitral: auth passkey: duplicate passkey (23505)");
        bad(StatusCode::CONFLICT, MSG_DUP_PASSKEY)
    } else {
        eprintln!("vitral: auth passkey: database error");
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counter_accepts_zero_and_rejects_clone() {
        assert!(counter_accepts(0, 0));
        assert!(counter_accepts(0, 1));
        assert!(counter_accepts(5, 6));
        assert!(!counter_accepts(5, 5));
        assert!(!counter_accepts(5, 2));
        assert!(!counter_accepts(5, 0));
    }

    #[test]
    fn sweep_deletes_expired_challenges_even_if_consumed() {
        assert!(SWEEP_SQL.contains("expires_at <= now()"));
        assert!(SWEEP_SQL.contains("LIMIT"));
        assert!(!SWEEP_SQL.contains("consumed_at"));
    }

    #[test]
    fn rp_id_is_hostname() {
        assert!(rp_id_shape("app.test"));
        assert!(rp_id_shape("localhost"));
        assert!(!rp_id_shape(""));
        assert!(!rp_id_shape("https://app.test"));
        assert!(!rp_id_shape("app.test:443"));
        assert!(!rp_id_shape("app.test/login"));
        assert!(!rp_id_shape("127.0.0.1"));
        assert!(origin_for_rp("https://app.test", "app.test"));
        assert!(origin_for_rp("https://login.app.test", "app.test"));
        assert!(origin_for_rp("http://localhost", "localhost"));
        assert!(origin_for_rp("http://localhost:8080", "localhost"));
        assert!(!origin_for_rp("http://app.test", "app.test"));
        assert!(!origin_for_rp("http://127.0.0.1", "localhost"));
        assert!(!origin_for_rp("https://notapp.test", "app.test"));
        assert!(!origin_for_rp("https://evil.test", "app.test"));
        assert!(!origin_for_rp("https://app.test/", "app.test"));
        assert!(!origin_for_rp("https://app.test", "https://app.test"));
    }
}
