use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The longest a job `fetch` waits for a permit from the tenant's limit.
const FETCH_PERMIT_WAIT: Duration = Duration::from_secs(10);

use crate::sequence::Kick;
use serde_json::{Map, Value};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::cmd::Cmd;
use crate::db;
use crate::isolate::{self, CallFail, Fail, Pool};
use crate::limits::{ACTION_LIMIT, FETCH_LIMIT, MAX_FETCH_BODY_BYTES};
use crate::mutate;
use crate::registry::Registry;
use crate::script;

/// Runs the action outside the transaction that claimed the job.
/// Each `fetch` and each `runMutation` is a step `n` with key `<idempotencyKey>:<n>`.
/// The error keeps its class: a route answers 503 only for `CallFail::Busy`.
pub async fn run(
    pool: &PgPool,
    isolates: &Pool,
    scenes: &crate::script::Scenes,
    registry: &Arc<Mutex<Registry>>,
    kick: &Kick,
    name: &str,
    args: &Value,
    attempt: i32,
    idempotency_key: &str,
    owner: Option<Owner<'_>>,
    identity: Option<&Value>,
) -> Result<Value, CallFail> {
    // Without an `owner` (an httpAction) steps are not stored: the request is synchronous and
    // idempotency is up to the handler.
    // A route (`httpAction`) carries the policy Rust validated at load time: if the scene's `access`
    // changed with `vitral env set`, it fails before the handler runs (`script::Check`). A job has no gate.
    let check = script::Check {
        expected: registry
            .lock()
            .map_err(|_| CallFail::internal("registry lock poisoned"))?
            .get(name)
            .and_then(crate::access::expected_policy),
        gate_only: false,
    };
    let source = script::build_checked(
        scenes,
        true,
        name,
        args,
        "action",
        i64::from(attempt),
        identity,
        None,
        &check,
    );
    let mut step: i64 = 0;
    // Tenant for `fetch` calls (per-tenant limit): `tenantId` from the arguments; in an httpAction,
    // the one from `?tenantId=` or from the scoped key.
    let scope = identity
        .and_then(|i| i.get("$serverKey"))
        .and_then(|k| k.get("tenantId"))
        .and_then(Value::as_str);
    let tenant = match args.get("tenantId").and_then(Value::as_str) {
        Some(t) if !t.is_empty() => t.to_string(),
        _ => crate::tenants::tenant_of(args.get("query").unwrap_or(&Value::Null), scope).to_string(),
    };
    // An httpAction (no owner) is public and synchronous: a shorter limit than a job's.
    let limit = if owner.is_none() {
        crate::limits::HTTP_ACTION_LIMIT
    } else {
        ACTION_LIMIT
    };
    let mut running = isolate::start_action_in(isolates, source, limit).await?;
    loop {
        tokio::select! {
            biased;
            req = running.bridge_rx.recv() => {
                match req {
                    Some(req) => {
                        let res = match req.cmd {
                            // Declarations build the registry when the scene loads (`register_scenes`) and
                            // an action runs afterwards: even if a handler reached an unwrapped op,
                            // it cannot change the registry for every tenant.
                            cmd if db::is_declaration(&cmd) => Err(Fail::User(
                                "declarations are only valid while loading the scene".into(),
                            )),
                            Cmd::Fetch { url, method, headers, body, sensitive } => {
                                let n = step;
                                step += 1;
                                let res = match owner {
                                    Some(owner) => {
                                        let key = StepKey::new(idempotency_key, n, owner);
                                        let req = FetchReq { url, method, headers, body, sensitive };
                                        step_fetch(pool, &key, &tenant, req).await
                                    }
                                    None => match crate::quota::fetch_permit(&tenant, Duration::ZERO).await {
                                        Ok(()) => http_fetch(&url, method, headers, &format!("{idempotency_key}:{n}"), body)
                                            .await
                                            .and_then(fetch_for_script),
                                        Err(limited) => Err(limited.message),
                                    },
                                };
                                res.map_err(Fail::User)
                            }
                            Cmd::RunMutation { name, args } => {
                                let n = step;
                                step += 1;
                                // The mutation's tenant (from its arguments or the key): it spends a
                                // mutation permit as if it came from a client.
                                let mtenant = crate::tenants::tenant_of(&args, scope).to_string();
                                let res = match owner {
                                    Some(owner) => {
                                        let key = StepKey::new(idempotency_key, n, owner);
                                        step_mutation(pool, isolates, scenes, registry, kick, &key, &mtenant, &name, &args).await
                                    }
                                    None => match crate::quota::permit(&mtenant, crate::quota::Rate::Mutations, Duration::ZERO).await {
                                        Ok(()) => mutate::commit(pool, isolates, scenes, registry, kick, &name, &args, identity, None)
                                            .await
                                            .map(|out| out.result)
                                            .map_err(CallFail::into_message),
                                        Err(limited) => Err(limited.message),
                                    },
                                };
                                res.map_err(Fail::User)
                            }
                            Cmd::IdentityUsed => Ok(serde_json::Value::Null),
                            _ => Err(Fail::User("an action does not use the database".into())),
                        };
                        let _ = req.reply.send(res);
                    }
                    None => {
                        return match running.done_rx.await {
                            Ok(done) => done,
                            Err(_) => Err(CallFail::internal("isolate closed")),
                        };
                    }
                }
            }
            res = &mut running.done_rx => {
                return match res {
                    Ok(done) => done,
                    Err(_) => Err(CallFail::internal("isolate closed")),
                };
            }
        }
    }
}

/// Key of a step: `<idempotencyKey>:<n>`. `job` and `step` are also stored in columns
/// so we can tell, without parsing the key, whether the same job has a later step.
pub struct StepKey<'a> {
    pub job: &'a str,
    pub step: i64,
    pub key: String,
    pub owner: Owner<'a>,
}

impl<'a> StepKey<'a> {
    pub fn new(job: &'a str, step: i64, owner: Owner<'a>) -> Self {
        Self {
            job,
            step,
            key: format!("{job}:{step}"),
            owner,
        }
    }
}

/// The job's current claim: `jobs.locked_by` equals `token` while this run owns it.
/// If `recover_stale` put it back to pending and another run took it, this one
/// no longer commits steps or touches the job's status.
#[derive(Clone, Copy)]
pub struct Owner<'a> {
    pub job_id: Uuid,
    pub token: &'a str,
}

/// A job `ctx.fetch`, as the scene requested it.
struct FetchReq {
    url: String,
    method: Option<String>,
    headers: Option<Map<String, Value>>,
    body: Option<String>,
    sensitive: bool,
}

async fn step_fetch(
    pool: &PgPool,
    key: &StepKey<'_>,
    tenant: &str,
    req: FetchReq,
) -> Result<Value, String> {
    if let Some(cached) = load_effect(pool, &key.key).await? {
        return fetch_for_script(cached);
    }
    // A step that already ran does not spend a permit. A new one waits for its own (up to
    // FETCH_PERMIT_WAIT): failing would retry the whole job.
    crate::quota::fetch_permit(tenant, FETCH_PERMIT_WAIT)
        .await
        .map_err(|limited| limited.message)?;
    let result = http_fetch(&req.url, req.method, req.headers, &key.key, req.body).await?;
    // Every response is stored in `effects` before the action sees it, including a 429
    // or a 5xx (marked `retry`). That way a later step that commits always has the
    // response that produced it behind it, and a retry replays it instead of calling again.
    // If the action fails, `forget_retriable` deletes, in the same transaction as
    // `fail_job`, a 429/5xx that is the last step: only then is the call made again.
    // G7: what gets stored may be a copy without the body (`sensitive`) or without credentials
    // (`VITRAL_EFFECTS_REDACT_SECRETS`); this run gets the full response, a retry gets the copy.
    let copy = effect_copy(&result, req.sensitive, crate::limits::effects_redact_secrets());
    let stored = save_fetch(pool, key, &result, copy.as_ref()).await?;
    fetch_for_script(stored)
}

/// Field names (lowercase, without `_` or `-`) whose value is not stored with
/// `VITRAL_EFFECTS_REDACT_SECRETS`: OAuth credentials (e.g. Meta's `access_token`) and the like.
const SECRET_FIELDS: &[&str] = &[
    "accesstoken",
    "refreshtoken",
    "idtoken",
    "token",
    "authtoken",
    "bearertoken",
    "sessiontoken",
    "clientsecret",
    "secret",
    "password",
    "apikey",
    "privatekey",
];

/// What goes into `effects` when it is not the response as is; `None` = stored unchanged.
/// - `sensitive`: status and `bodyTooLarge`, no body or headers, with `redacted: true`.
/// - `redact_secrets`: a JSON or `x-www-form-urlencoded` body with those fields set to `[redacted]`,
///   and no `set-cookie`; `redacted: true` only if something changed.
fn effect_copy(result: &Value, sensitive: bool, redact_secrets: bool) -> Option<Value> {
    if sensitive {
        let mut copy = Map::new();
        if let Some(status) = result.get("status") {
            copy.insert("status".into(), status.clone());
        }
        copy.insert("headers".into(), Value::Object(Map::new()));
        copy.insert("body".into(), Value::String(String::new()));
        if let Some(flag) = result.get("bodyTooLarge") {
            copy.insert("bodyTooLarge".into(), flag.clone());
        }
        copy.insert("redacted".into(), Value::Bool(true));
        return Some(Value::Object(copy));
    }
    if !redact_secrets {
        return None;
    }
    let mut copy = result.clone();
    let mut changed = false;
    if let Some(headers) = copy.get_mut("headers").and_then(Value::as_object_mut) {
        changed |= headers.remove("set-cookie").is_some();
    }
    if let Some(Value::String(body)) = copy.get_mut("body")
        && let Some(clean) = redact_body(body)
    {
        *body = clean;
        changed = true;
    }
    if !changed {
        return None;
    }
    copy.as_object_mut()?.insert("redacted".into(), Value::Bool(true));
    Some(copy)
}

fn secret_field(name: &str) -> bool {
    let norm: String = name
        .chars()
        .filter(|c| *c != '_' && *c != '-')
        .flat_map(char::to_lowercase)
        .collect();
    SECRET_FIELDS.contains(&norm.as_str())
}

/// The body without credentials, or `None` if it had none (or is neither JSON nor a form).
fn redact_body(body: &str) -> Option<String> {
    fn walk(value: &mut Value) -> bool {
        match value {
            Value::Object(map) => {
                let mut changed = false;
                for (key, inner) in map.iter_mut() {
                    if secret_field(key) && !inner.is_null() {
                        *inner = Value::String("[redacted]".into());
                        changed = true;
                    } else {
                        changed |= walk(inner);
                    }
                }
                changed
            }
            Value::Array(items) => items.iter_mut().fold(false, |acc, item| walk(item) | acc),
            _ => false,
        }
    }
    let trimmed = body.trim_start();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        let mut value: Value = serde_json::from_str(body).ok()?;
        return walk(&mut value).then(|| value.to_string());
    }
    // `access_token=…&expires_in=…` (old-style OAuth). Only if the whole body looks like a form.
    if body.is_empty() || body.contains(char::is_whitespace) || !body.contains('=') {
        return None;
    }
    let mut changed = false;
    let pairs: Vec<(String, String)> = form_urlencoded::parse(body.as_bytes())
        .map(|(k, v)| {
            if secret_field(&k) {
                changed = true;
                (k.into_owned(), "[redacted]".to_string())
            } else {
                (k.into_owned(), v.into_owned())
            }
        })
        .collect();
    changed.then(|| form_urlencoded::Serializer::new(String::new()).extend_pairs(pairs).finish())
}

/// 429 and 5xx: the next attempt may repeat the call if nothing came after it.
fn fetch_is_retriable(result: &Value) -> bool {
    match result.get("status").and_then(Value::as_u64) {
        Some(status) => status == 429 || (500..600).contains(&status),
        None => true,
    }
}

/// A 2xx without a body is useless: the action gets an error, the same on every retry,
/// without calling again. A 3xx, 4xx or 5xx arrives with `body: ""` and `bodyTooLarge: true`:
/// the status is enough to decide.
fn fetch_for_script(result: Value) -> Result<Value, String> {
    let too_large = result
        .get("bodyTooLarge")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let status = result.get("status").and_then(Value::as_u64).unwrap_or(0);
    if too_large && (200..300).contains(&status) {
        return Err(fetch_body_too_large(status));
    }
    Ok(result)
}

async fn step_mutation(
    pool: &PgPool,
    isolates: &Pool,
    scenes: &crate::script::Scenes,
    registry: &Arc<Mutex<Registry>>,
    kick: &Kick,
    key: &StepKey<'_>,
    tenant: &str,
    name: &str,
    args: &Value,
) -> Result<Value, String> {
    if let Some(cached) = load_effect(pool, &key.key).await? {
        return Ok(cached);
    }
    // Like fetch: a new step waits for its permit instead of making the whole job retry.
    crate::quota::permit(tenant, crate::quota::Rate::Mutations, FETCH_PERMIT_WAIT)
        .await
        .map_err(|limited| limited.message)?;
    let effect = mutate::Effect {
        key: &key.key,
        job: key.job,
        step: key.step,
        owner: key.owner,
    };
    let out =
        mutate::commit_with_effect(pool, isolates, scenes, registry, kick, name, args, effect)
            .await
            .map_err(CallFail::into_message)?;
    Ok(out.result)
}

#[derive(sqlx::FromRow)]
struct EffectRow {
    result: Value,
}

pub(crate) async fn load_effect(pool: &PgPool, key: &str) -> Result<Option<Value>, String> {
    let row: Option<EffectRow> = sqlx::query_as("SELECT result FROM effects WHERE key = $1")
        .bind(key)
        .fetch_optional(pool)
        .await
        .map_err(|err| err.to_string())?;
    Ok(row.map(|row| row.result))
}

/// Stores the response (or its G7 copy, `copy`). If another process already stored that step (a job
/// recovered by `recover_stale` while the first run was still going), the existing row wins.
async fn save_fetch(
    pool: &PgPool,
    key: &StepKey<'_>,
    result: &Value,
    copy: Option<&Value>,
) -> Result<Value, String> {
    let inserted = sqlx::query(
        "INSERT INTO effects (key, kind, result, job_key, step, retry) \
         VALUES ($1, 'fetch', $2, $3, $4, $5) ON CONFLICT (key) DO NOTHING",
    )
    .bind(&key.key)
    .bind(sqlx::types::Json(copy.unwrap_or(result)))
    .bind(key.job)
    .bind(key.step)
    .bind(fetch_is_retriable(result))
    .execute(pool)
    .await
    .map_err(|err| err.to_string())?
    .rows_affected();
    if inserted == 1 {
        return Ok(result.clone());
    }
    load_effect(pool, &key.key)
        .await?
        .ok_or_else(|| "the fetch step disappeared".to_string())
}

/// When the action fails: deletes the 429/5xx steps that are not followed by a step that is
/// not a 429/5xx. A later step that remains (a committed mutation, a 2xx/4xx) pins
/// them: the retry replays those responses and does not leave behind something written
/// from a different one. Several consecutive 429/5xx steps at the end are deleted together.
/// Runs in the `fail_job` transaction, with the job's row locked.
pub async fn forget_retriable(
    tx: &mut Transaction<'_, Postgres>,
    job: &str,
) -> Result<u64, String> {
    let done = sqlx::query(
        "DELETE FROM effects e WHERE e.job_key = $1 AND e.retry \
         AND NOT EXISTS (SELECT 1 FROM effects h \
         WHERE h.job_key = $1 AND h.step > e.step AND NOT h.retry)",
    )
    .bind(job)
    .execute(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    Ok(done.rows_affected())
}

/// G7: deletes stored steps older than `days` days whose job is no longer `pending` or
/// `running` (it finished, failed for good or was already purged), 2xx included. A live job keeps
/// its own: its retry replays them instead of calling again. Rows from before `job_key` existed are
/// tied to their job by the key (`<idempotencyKey>:<n>`). In batches; returns how many were deleted.
pub async fn expire_effects(pool: &PgPool, days: u32) -> Result<u64, String> {
    const BATCH: i64 = 1000;
    const MAX_BATCHES: usize = 50;
    let mut total = 0;
    for _ in 0..MAX_BATCHES {
        let done = sqlx::query(
            "DELETE FROM effects WHERE key IN ( \
               SELECT e.key FROM effects e \
               WHERE e.at < now() - make_interval(days => $1) \
                 AND NOT EXISTS (SELECT 1 FROM jobs j \
                   WHERE j.idempotency_key = coalesce(e.job_key, regexp_replace(e.key, ':[0-9]+$', '')) \
                     AND j.status IN ('pending', 'running')) \
               LIMIT $2)",
        )
        .bind(days.min(i32::MAX as u32) as i32)
        .bind(BATCH)
        .execute(pool)
        .await
        .map_err(|err| err.to_string())?
        .rows_affected();
        total += done;
        if done < BATCH as u64 {
            break;
        }
    }
    Ok(total)
}

#[cfg(test)]
mod effect_copy_tests {
    use serde_json::{Value, json};

    fn copy(result: Value, sensitive: bool, redact: bool) -> Option<Value> {
        super::effect_copy(&result, sensitive, redact)
    }

    #[test]
    fn without_flags_stored_as_is() {
        let r = json!({"status": 200, "headers": {"set-cookie": "a=b"}, "body": "{\"access_token\":\"EAAG\"}"});
        assert_eq!(copy(r, false, false), None);
    }

    #[test]
    fn sensitive_stores_only_status() {
        let r = json!({"status": 200, "headers": {"x": "1"}, "body": "{\"access_token\":\"EAAG\"}"});
        assert_eq!(
            copy(r, true, false),
            Some(json!({"status": 200, "headers": {}, "body": "", "redacted": true}))
        );
        let big = json!({"status": 200, "headers": {}, "body": "", "bodyTooLarge": true});
        assert_eq!(copy(big, true, false).unwrap()["bodyTooLarge"], true);
    }

    #[test]
    fn redacts_credentials_in_json_and_form() {
        let body = json!({
            "access_token": "EAAGsecret",
            "token_type": "bearer",
            "expires_in": 5183944,
            "data": [{"Client-Secret": "x", "name": "ok"}],
            "refreshToken": null,
        });
        let r = json!({"status": 200, "headers": {"set-cookie": "s=1", "x": "1"}, "body": body.to_string()});
        let out = copy(r, false, true).unwrap();
        assert_eq!(out["redacted"], true);
        assert_eq!(out["headers"], json!({"x": "1"}));
        let stored: Value = serde_json::from_str(out["body"].as_str().unwrap()).unwrap();
        assert_eq!(stored["access_token"], "[redacted]");
        assert_eq!(stored["token_type"], "bearer");
        assert_eq!(stored["expires_in"], 5183944);
        assert_eq!(stored["data"][0]["Client-Secret"], "[redacted]");
        assert_eq!(stored["data"][0]["name"], "ok");
        assert_eq!(stored["refreshToken"], Value::Null);
        assert!(!out["body"].as_str().unwrap().contains("EAAG"));

        let form = json!({"status": 200, "headers": {}, "body": "access_token=EAAG&expires_in=60"});
        let out = copy(form, false, true).unwrap();
        assert_eq!(out["body"], "access_token=%5Bredacted%5D&expires_in=60");

        // Nothing to remove: stored unchanged, with no marker.
        let plain = json!({"status": 200, "headers": {}, "body": "{\"messages\":[{\"id\":\"wamid.1\"}]}"});
        assert_eq!(copy(plain, false, true), None);
        let text = json!({"status": 200, "headers": {}, "body": "hello = world"});
        assert_eq!(copy(text, false, true), None);
    }
}

/// Clients already built, keyed by (host, IP that passed the guard). Building one costs ~11 ms of CPU
/// (TLS roots and connector); with one per request it was 28% of the engine's CPU at 50 tenants. The IP
/// is part of the key: if the name resolves to another one, it is another client, and the guard runs on every request.
static CLIENTS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<(String, std::net::SocketAddr), reqwest::Client>>,
> = std::sync::LazyLock::new(Default::default);
/// Cap on cached clients: when full, one is evicted, not all of them.
const CLIENTS_MAX: usize = 256;
static CLIENT_BUILDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(test)]
fn client_builds() -> u64 {
    CLIENT_BUILDS.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(test)]
fn client_cached(host: &str, addr: std::net::SocketAddr) -> bool {
    CLIENTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains_key(&(host.to_string(), addr))
}

/// The client for (host, pinned IP): reqwest does not resolve the name again, there are no proxies from
/// the environment forwarding elsewhere, and no cookies (nothing carries over from one request to another
/// except the connection). The client is cached, not the connection: with no idle pool and HTTP/1 only, each
/// fetch opens its own connection, as before, and two tenants never share one.
fn pinned_client(host: &str, addr: std::net::SocketAddr) -> Result<reqwest::Client, String> {
    let key = (host.to_string(), addr);
    if let Some(client) = CLIENTS.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return Ok(client.clone());
    }
    let client = reqwest::Client::builder()
        .timeout(FETCH_LIMIT)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .resolve(host, addr)
        .pool_max_idle_per_host(0)
        .http1_only()
        .build()
        .map_err(|_| "could not build the network client".to_string())?;
    CLIENT_BUILDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut clients = CLIENTS.lock().unwrap_or_else(|e| e.into_inner());
    if clients.len() >= CLIENTS_MAX
        && !clients.contains_key(&key)
        && let Some(old) = clients.keys().next().cloned()
    {
        clients.remove(&old);
    }
    Ok(clients.entry(key).or_insert(client).clone())
}

async fn http_fetch(
    url: &str,
    method: Option<String>,
    headers: Option<Map<String, Value>>,
    step_key: &str,
    body: Option<String>,
) -> Result<Value, String> {
    let method = method.unwrap_or_else(|| "GET".into());
    let method = reqwest::Method::from_bytes(method.as_bytes())
        .map_err(|_| "invalid method".to_string())?;
    let mut header_map = reqwest::header::HeaderMap::new();
    if let Some(headers) = headers {
        for (name, value) in headers {
            let text = value
                .as_str()
                .ok_or_else(|| format!("header {name} is not a string"))?;
            let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| "invalid header".to_string())?;
            let value = reqwest::header::HeaderValue::from_str(text)
                .map_err(|_| "invalid header".to_string())?;
            header_map.append(name, value);
        }
    }
    let already = header_map
        .keys()
        .any(|name| name.as_str().eq_ignore_ascii_case("idempotency-key"));
    if !already {
        let value = reqwest::header::HeaderValue::from_str(step_key)
            .map_err(|_| "invalid idempotency key".to_string())?;
        header_map.insert(
            reqwest::header::HeaderName::from_static("idempotency-key"),
            value,
        );
    }
    let (host, addr) = crate::netguard::check(url).await?;
    let mut request = pinned_client(&host, addr)?
        .request(method, url)
        .headers(header_map);
    if let Some(body) = body {
        request = request.body(body);
    }
    let response = request.send().await.map_err(|err| err.to_string())?;
    let status = response.status().as_u16();
    let mut headers_out = Map::new();
    for (name, value) in response.headers() {
        if let Ok(text) = value.to_str() {
            headers_out.insert(name.as_str().to_string(), Value::String(text.to_string()));
        }
    }
    let declared_over = response
        .content_length()
        .is_some_and(|len| len > MAX_FETCH_BODY_BYTES);
    let body = if declared_over {
        None
    } else {
        read_fetch_body(response).await?
    };
    Ok(match body {
        Some(body) => serde_json::json!({
            "status": status,
            "headers": headers_out,
            "body": body,
        }),
        // Status and headers are kept even if the body does not fit:
        // a definitive 400/404 is not requested again.
        None => serde_json::json!({
            "status": status,
            "headers": headers_out,
            "body": "",
            "bodyTooLarge": true,
        }),
    })
}

fn fetch_body_too_large(status: u64) -> String {
    format!(
        "fetch response (status {status}) exceeds the limit of {MAX_FETCH_BODY_BYTES} bytes"
    )
}

/// `None` if the body goes over the limit: reading stops there.
async fn read_fetch_body(mut response: reqwest::Response) -> Result<Option<String>, String> {
    let mut received: u64 = 0;
    let mut buf = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|err| err.to_string())? {
        let next = received.saturating_add(chunk.len() as u64);
        if next > MAX_FETCH_BODY_BYTES {
            return Ok(None);
        }
        received = next;
        buf.extend_from_slice(&chunk);
    }
    // Same as `text()` did before: a byte that is not UTF-8 is replaced, it does not fail.
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

#[cfg(test)]
mod client_cache_tests {
    use std::net::SocketAddr;

    /// Building a client costs ~11 ms of CPU (TLS roots, connector): one per fetch was 28% of
    /// the engine's CPU at 50 tenants. The same (host, pinned IP) reuses its client; another IP gets another.
    #[test]
    fn client_reused_by_host_and_ip() {
        // Hosts unique to this test: another test that fetches does not touch these keys.
        let a: SocketAddr = "127.0.0.1:9000".parse().unwrap();
        let b: SocketAddr = "127.0.0.2:9000".parse().unwrap();
        assert!(!super::client_cached("cache-test.invalid", a));
        super::pinned_client("cache-test.invalid", a).unwrap();
        assert!(
            super::client_cached("cache-test.invalid", a),
            "same host and IP: cached"
        );
        assert!(
            !super::client_cached("cache-test.invalid", b),
            "different pinned IP: different key"
        );
        super::pinned_client("cache-test.invalid", b).unwrap();
        assert!(super::client_cached("cache-test.invalid", b));
        assert!(
            !super::client_cached("cache-test-2.invalid", a),
            "different host: different key"
        );
        assert!(super::client_builds() >= 2);
    }
}
