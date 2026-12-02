use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The longest a job `fetch` waits for a permit from the tenant's limit.
const FETCH_PERMIT_WAIT: Duration = Duration::from_secs(10);

use crate::sequence::Kick;
use serde_json::{Map, Value};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::action_slots::ClientSlots;
use crate::cmd::Cmd;
use crate::db;
use crate::isolate::{self, CallFail, Fail, Pool};
use crate::limits::{ACTION_LIMIT, MAX_FETCH_BODY_BYTES};
use crate::mutate;
use crate::registry::{Registry, Tier};
use crate::script;

/// Runs action `name` on the tier it is registered for: strict isolates (`run`), a Node worker
/// (`run_node`), or nothing yet for the web tier. Jobs and `/api/action` both come through here.
///
/// The arguments are as in `run`. `owner` is the job that runs it, if any: with one, steps are
/// stored and replayed; without (a client's call) nothing is stored and `idempotency_key` only
/// names the engine-added `Idempotency-Key` of a strict `fetch`. The caller enforces `access`
/// first (`Engine::action_logged`); a job runs as `system` and has no gate.
///
/// A name that is not registered goes to `run`, which fails it the way it always did.
///
/// This is the entry of jobs and crons: the call tree it starts is not a client's, so it has the
/// whole Node pool and action group, and it reads through the main `pool` (there is no client
/// query pool to protect).
pub async fn dispatch(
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
    let func = registry
        .lock()
        .map_err(|_| CallFail::internal("registry lock poisoned"))?
        .get(name)
        .cloned();
    dispatch_func(
        func.as_ref(),
        pool,
        pool,
        isolates,
        scenes,
        registry,
        kick,
        name,
        args,
        attempt,
        idempotency_key,
        owner,
        identity,
        None,
    )
    .await
}

/// `dispatch` for a function the caller already read from the registry. `/api/action` reads it
/// once and uses that same entry to check access, gate and run, so a deploy in between cannot
/// gate one version and run another.
///
/// `reads` is the pool for the reads a Node action's `ctx.runQuery` and the gates of the actions it
/// calls make (a client's call passes the client query pool, so those reads cannot starve the
/// mutation pool). `client` is set for a call a client started: everything the call fans out into
/// then takes its slots from the same caps (`ClientSlots::nested`) instead of the whole pool.
pub async fn dispatch_func(
    func: Option<&crate::registry::Func>,
    pool: &PgPool,
    reads: &PgPool,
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
    client: Option<&ClientSlots>,
) -> Result<Value, CallFail> {
    route(
        0,
        func,
        pool,
        reads,
        isolates,
        scenes,
        registry,
        kick,
        name,
        args,
        attempt,
        idempotency_key,
        owner,
        identity,
        client,
        None,
    )
    .await
}

/// The one router behind `dispatch_func`, which is level 0. A Node action's `ctx.runAction` comes
/// back here one level deeper (`run_node`), so a nested call takes the same path by tier. It
/// returns a boxed future because that call makes it recursive.
///
/// `cap` is the time left of the outer call, for a nested one: it runs for no longer than that.
fn route<'a>(
    depth: u8,
    func: Option<&'a crate::registry::Func>,
    pool: &'a PgPool,
    reads: &'a PgPool,
    isolates: &'a Pool,
    scenes: &'a crate::script::Scenes,
    registry: &'a Arc<Mutex<Registry>>,
    kick: &'a Kick,
    name: &'a str,
    args: &'a Value,
    attempt: i32,
    idempotency_key: &'a str,
    owner: Option<Owner<'a>>,
    identity: Option<&'a Value>,
    client: Option<&'a ClientSlots>,
    cap: Option<Duration>,
) -> futures_util::future::BoxFuture<'a, Result<Value, CallFail>> {
    Box::pin(async move {
        let func = func.map(|func| (func.tier, func.returns.clone()));
        match func {
            None | Some((Tier::Strict, _)) => {
                run(
                    pool,
                    isolates,
                    scenes,
                    registry,
                    kick,
                    name,
                    args,
                    attempt,
                    idempotency_key,
                    owner,
                    identity,
                    cap,
                )
                .await
            }
            Some((Tier::Web, _)) => Err(CallFail::Unavailable(format!(
                "{name} is a web action, and the web tier is not supported yet"
            ))),
            Some((Tier::Node, returns)) => {
                // A Node action runs once. Its code is not deterministic (SDK retries, timers,
                // `Promise.all`), so replaying a journal by call position could hand one mutation
                // another's stored result, and its external calls cannot be replayed at all. A job
                // (`owner`) therefore keeps the longer action limit but gets no journal: its
                // `runMutation` calls commit directly, and `jobs::finish_action` makes a failure final.
                let limit = if owner.is_some() {
                    ACTION_LIMIT
                } else {
                    crate::limits::HTTP_ACTION_LIMIT
                };
                let limit = cap.map_or(limit, |cap| limit.min(cap));
                let node = scenes.node();
                let (Some(workers), Some(module)) = (node.pool(), node.module()) else {
                    return Err(CallFail::Unavailable(node.call_error()));
                };
                // The app's variables, as `process.env` is for a strict action; `version` is what a
                // worker's warm key follows.
                let env = scenes.env();
                let vars = env
                    .vars
                    .iter()
                    .map(|(k, (v, _))| (k.clone(), v.clone()))
                    .collect();
                let value = run_node(
                    workers,
                    &module,
                    env.version,
                    &vars,
                    pool,
                    reads,
                    isolates,
                    scenes,
                    registry,
                    kick,
                    name,
                    args,
                    idempotency_key,
                    limit,
                    None,
                    identity,
                    depth,
                    client,
                )
                .await?;
                // A strict action checks `returns` inside its isolate, before the call ends.
                if let Some(returns) = returns {
                    crate::registry::validate_value(&returns, &value)
                        .map_err(|err| CallFail::caller(format!("returns: {err}")))?;
                }
                Ok(value)
            }
        }
    })
}

/// A public action called by a client (`/api/action`): the same checks a query or mutation gets,
/// in the same order. An internal function does not exist for the caller, and a public action
/// that declares no `access` is refused whatever `VITRAL_ACCESS` says: nothing a client could not
/// call before becomes callable by deploying this engine, and an action reaches outside the
/// engine. Returns the function so the caller can read its `access`.
pub(crate) fn ensure_action(
    registry: &Arc<Mutex<Registry>>,
    name: &str,
    args: &Value,
) -> Result<crate::registry::Func, CallFail> {
    check_action(registry, name, args, true)
}

/// `ensure_action` for an action another action calls (`ctx.runAction` in a Node action): an
/// `internalAction` exists for it, as an `internalMutation` does for `runMutation`. A route
/// (`httpAction`) is not callable by name. A public action still has to declare its `access`.
fn ensure_nested_action(
    registry: &Arc<Mutex<Registry>>,
    name: &str,
    args: &Value,
) -> Result<crate::registry::Func, CallFail> {
    check_action(registry, name, args, false)
}

fn check_action(
    registry: &Arc<Mutex<Registry>>,
    name: &str,
    args: &Value,
    client: bool,
) -> Result<crate::registry::Func, CallFail> {
    let registry = registry
        .lock()
        .map_err(|_| CallFail::internal("registry lock poisoned"))?;
    let func = registry
        .get(name)
        .ok_or_else(|| CallFail::not_registered(name))?;
    if func.http || (client && func.internal) {
        return Err(CallFail::not_registered(name));
    }
    if func.kind != crate::registry::Kind::Action {
        return Err(CallFail::caller("it is not an action"));
    }
    crate::registry::validate_args(&func.args, args).map_err(CallFail::caller)?;
    if !func.internal && func.access.is_none() {
        return Err(CallFail::caller(crate::access::NOT_DECLARED));
    }
    Ok(func.clone())
}

/// Runs the action outside the transaction that claimed the job.
/// Each `fetch` and each `runMutation` is a step `n` with key `<idempotencyKey>:<n>`.
/// The error keeps its class: a route answers 503 only for `CallFail::Busy`.
/// `cap` is the time left of an outer call, when an action called this one: the run is not
/// longer than it.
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
    cap: Option<Duration>,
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
        ..Default::default()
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
    let limit = cap.map_or(limit, |cap| limit.min(cap));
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

/// Runs a `"use node"` action on a Node worker (`node::pool`), with the same step keys and
/// permits as `run`. `unit` and `env_version` say which module and which version of the app's
/// variables (`env`) the worker must hold.
///
/// Failure classes are those of `run`, except that `server busy` is kept as `Busy` when the pool
/// had no slot in time or when a callback answered it and the action let it through unchanged
/// (`run` reports the latter as the caller's failure).
///
/// The caller must enforce the function's `access` before calling this: nothing here checks it.
/// `dispatch` passes no `owner` for a Node action, so no step is journaled (see there).
///
/// What the action's `ctx` reaches, all as the caller (`identity`) and under the tenant's limits
/// (a limit answers at once, nothing waits for a permit):
/// - `runMutation`: `mutate::commit`, so a public mutation passes its own `access` gate and an
///   `internalMutation` is callable. It is step `n` with key `<idempotencyKey>:<n>` when there is
///   an `owner`, numbered in the order the action made its calls (`node::host`).
/// - `runQuery`: `query::run_keyed` on `reads`, with the same visibility rules (an `internalQuery`
///   is callable, a public query goes through its gate). A strict action has no `runQuery`, so
///   this is new with Node. The nested gate checks read from `reads` too.
/// - `runAction`: the same router a client's call takes (`route`) one level deeper, after the
///   target's visibility and gate checks. At most `node::host::MAX_ACTION_DEPTH` levels, and a nested Node
///   action never waits for a worker (`NodePool::run_nested`). Nothing nested is journaled: a
///   Node action runs once, so there is no stable key to derive a step from. It runs for no
///   longer than what is left of this call.
/// - `ctx.auth`: `caller_state(identity)`, answered by the host.
///
/// `pool` is the main pool (mutations), `reads` the pool for queries and gates: a client's call
/// passes the client query pool, so what it reads cannot hold up writes. `client` is set when a
/// client started the call tree: a nested action then also takes a slot from the client caps.
///
/// `depth` is how many actions deep this one is: 0 for a call from a client or a job.
pub async fn run_node(
    node: &crate::node::pool::NodePool,
    unit: &crate::node::pool::Artifact,
    env_version: i64,
    env: &std::collections::BTreeMap<String, String>,
    pool: &PgPool,
    reads: &PgPool,
    isolates: &Pool,
    scenes: &crate::script::Scenes,
    registry: &Arc<Mutex<Registry>>,
    kick: &Kick,
    name: &str,
    args: &Value,
    idempotency_key: &str,
    limit: Duration,
    owner: Option<Owner<'_>>,
    identity: Option<&Value>,
    depth: u8,
    client: Option<&ClientSlots>,
) -> Result<Value, CallFail> {
    use crate::quota::{Rate, permit};
    use futures_util::future::BoxFuture;

    let scope = identity
        .and_then(|i| i.get("$serverKey"))
        .and_then(|k| k.get("tenantId"))
        .and_then(Value::as_str);
    let deadline = tokio::time::Instant::now() + limit;
    // Same as the `RunMutation` arm of `run`.
    let mutation = |n: i64, mname: String, margs: Value| -> BoxFuture<'_, Result<Value, String>> {
        Box::pin(async move {
            let mtenant = crate::tenants::tenant_of(&margs, scope).to_string();
            match owner {
                Some(owner) => {
                    let key = StepKey::new(idempotency_key, n, owner);
                    step_mutation(
                        pool, isolates, scenes, registry, kick, &key, &mtenant, &mname, &margs,
                    )
                    .await
                }
                None => match crate::quota::permit(
                    &mtenant,
                    crate::quota::Rate::Mutations,
                    Duration::ZERO,
                )
                .await
                {
                    Ok(()) => mutate::commit(
                        pool, isolates, scenes, registry, kick, &mname, &margs, identity, None,
                    )
                    .await
                    .map(|out| out.result)
                    .map_err(host_message),
                    Err(limited) => Err(limited.message),
                },
            }
        })
    };
    // The caller's own limits, as a client's `/api/query` call has them. A query of a job runs as
    // `system`, which no gate refuses.
    let query = |qname: String, qargs: Value| -> BoxFuture<'_, Result<Value, String>> {
        Box::pin(async move {
            let qtenant = crate::tenants::tenant_of(&qargs, scope).to_string();
            permit(&qtenant, Rate::Queries, Duration::ZERO)
                .await
                .map_err(|limited| limited.message)?;
            // Not a client call (`client: false`): an `internalQuery` is there for an action.
            // A component's internal queries are reachable by name here, as they are for
            // `runMutation` in a strict action (one shared scope). When the components' `exports`
            // check applies to calls between units, `runQuery` and `runAction` must go through it.
            crate::query::run_keyed(
                reads, isolates, scenes, registry, &qname, &qargs, identity, None, false,
            )
            .await
            .map(|out| out.result)
            .map_err(host_message)
        })
    };
    let action = |aname: String, aargs: Value| -> BoxFuture<'_, Result<Value, String>> {
        Box::pin(async move {
            // The host has already refused a call past `MAX_ACTION_DEPTH`.
            let func = ensure_nested_action(registry, &aname, &aargs).map_err(host_message)?;
            // In a client's tree the call takes a slot from the client caps, so the tree cannot
            // grow into what jobs and crons are left. Held until the nested call ends; a full cap
            // answers `server busy` at once.
            let _slot = client
                .map(|slots| slots.nested(func.tier))
                .transpose()
                .map_err(host_message)?;
            let atenant = crate::tenants::tenant_of(&aargs, scope).to_string();
            permit(&atenant, Rate::Actions, Duration::ZERO)
                .await
                .map_err(|limited| limited.message)?;
            // A public action passes the gate a client's call would: the caller's `access` rule, with
            // the caller's identity. An internal one has none, and a job (`system`) passes any.
            let gated = !func.internal
                && identity.is_some_and(|i| !i.is_null())
                && func
                    .access
                    .as_ref()
                    .is_some_and(crate::access::Access::has_gate_rule);
            if gated {
                permit(&atenant, Rate::Queries, Duration::ZERO)
                    .await
                    .map_err(|limited| limited.message)?;
                crate::query::gate_check_func(
                    reads, isolates, scenes, registry, &func, &aname, &aargs, identity,
                )
                .await
                .map_err(host_message)?;
            }
            // The key only names the `Idempotency-Key` a strict `fetch` sends.
            let key = format!("action:{}", ulid::Ulid::new());
            let nested = route(
                depth + 1,
                Some(&func),
                pool,
                reads,
                isolates,
                scenes,
                registry,
                kick,
                &aname,
                &aargs,
                1,
                &key,
                None,
                identity,
                client,
                Some(deadline.saturating_duration_since(tokio::time::Instant::now())),
            );
            // Not past the end of this call: its answer would be dropped anyway.
            match tokio::time::timeout_at(deadline, nested).await {
                Ok(out) => out.map_err(host_message),
                Err(_) => Err(isolate::TIMED_OUT.to_string()),
            }
        })
    };
    let calls = crate::node::host::Calls {
        mutation: Box::new(mutation),
        query: Box::new(query),
        action: Box::new(action),
    };
    let host = crate::node::host::ActionHost::new(calls, identity, depth, crate::logs::current());
    let out = if depth == 0 {
        node.run(unit, env_version, name, args, env, deadline, &host)
            .await
    } else {
        node.run_nested(unit, env_version, name, args, env, deadline, &host)
            .await
    };
    out.map_err(|err| host.call_fail(err))
}

/// The text a failed host call gives the Node code: an engine failure (SQL, an isolate, a lock) is
/// "internal error", with its detail in the engine's log, as for an external client. The caller's
/// own errors, limits and `server busy` pass as they are.
fn host_message(fail: CallFail) -> String {
    fail.public_message("node action call")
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
    // Manual redirects: a 3xx comes back to the action as it is, and no hop is followed for it.
    let options = crate::outbound::Options {
        redirect: crate::outbound::Redirect::Manual,
        // `https://user:token@host/` has always become a Basic Authorization header here.
        url_credentials: crate::outbound::UrlCredentials::BasicAuth,
        ..Default::default()
    };
    let request = crate::outbound::Request {
        method,
        url: url.to_string(),
        headers: header_map,
        body: body.map(String::into_bytes),
    };
    let (status, headers, body) = match crate::outbound::send(request, &options).await {
        Ok(response) => {
            // Same as `text()` did before: a byte that is not UTF-8 is replaced, it does not fail.
            let body = String::from_utf8_lossy(&response.body).into_owned();
            (response.status, response.headers, Some(body))
        }
        Err(crate::outbound::Error::BodyTooLarge { status, headers }) => (status, headers, None),
        Err(err) => return Err(err.to_string()),
    };
    let mut headers_out = Map::new();
    for (name, value) in &headers {
        if let Ok(text) = value.to_str() {
            headers_out.insert(name.as_str().to_string(), Value::String(text.to_string()));
        }
    }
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

#[cfg(test)]
mod dispatch_tests {
    use std::collections::BTreeMap;

    use serde_json::{Value, json};

    use super::*;
    use crate::access::Access;
    use crate::registry::{Func, Kind, V};

    fn func(kind: Kind, tier: Tier, internal: bool, access: Option<Access>) -> Func {
        let mut args = BTreeMap::new();
        args.insert("n".to_string(), V::Number);
        Func {
            kind,
            args,
            returns: None,
            internal,
            http: false,
            access,
            tier,
        }
    }

    fn registry() -> Arc<Mutex<Registry>> {
        let mut reg = Registry::default();
        let user = || Some(Access::User);
        let funcs = [
            ("open", func(Kind::Action, Tier::Strict, false, user())),
            ("noAccess", func(Kind::Action, Tier::Strict, false, None)),
            ("hidden", func(Kind::Action, Tier::Strict, true, None)),
            ("read", func(Kind::Query, Tier::Strict, false, user())),
            ("web", func(Kind::Action, Tier::Web, false, user())),
            ("node", func(Kind::Action, Tier::Node, false, user())),
        ];
        for (name, func) in funcs {
            reg.insert(name.into(), func);
        }
        Arc::new(Mutex::new(reg))
    }

    #[test]
    fn a_client_call_sees_only_public_actions_with_access_and_valid_args() {
        let reg = registry();
        let good = json!({ "n": 1 });
        assert!(ensure_action(&reg, "open", &good).is_ok());
        assert!(matches!(
            ensure_action(&reg, "missing", &good),
            Err(CallFail::NotRegistered(_))
        ));
        // An internal function does not exist for a client, whatever the arguments are.
        assert!(matches!(
            ensure_action(&reg, "hidden", &json!({})),
            Err(CallFail::NotRegistered(_))
        ));
        let Err(CallFail::Caller(text)) = ensure_action(&reg, "read", &good) else {
            panic!("a query is not an action")
        };
        assert_eq!(text, "it is not an action");
        let Err(CallFail::Caller(text)) = ensure_action(&reg, "open", &json!({ "n": "x" })) else {
            panic!("bad args")
        };
        assert!(text.contains("n"), "{text}");
        // Nothing becomes callable from outside by being deployed without `access`.
        let Err(CallFail::Caller(text)) = ensure_action(&reg, "noAccess", &good) else {
            panic!("no access")
        };
        assert_eq!(text, "access not declared");
    }

    async fn dispatch_on(reg: &Arc<Mutex<Registry>>, name: &str) -> Result<Value, CallFail> {
        // Neither tier below reaches the database or an isolate: the pool never connects.
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://nobody@127.0.0.1:1/none")
            .unwrap();
        let isolates = Pool::new(1, 1);
        let scenes = script::Scenes::new(String::new(), Default::default());
        dispatch(
            &pool,
            &isolates,
            &scenes,
            reg,
            &Kick::new(),
            name,
            &json!({}),
            1,
            "key",
            None,
            None,
        )
        .await
    }

    #[tokio::test]
    async fn the_web_tier_is_not_supported_yet() {
        let Err(CallFail::Unavailable(text)) = dispatch_on(&registry(), "web").await else {
            panic!("expected Unavailable")
        };
        assert!(text.contains("not supported yet"), "{text}");
    }

    #[tokio::test]
    async fn a_node_action_without_node_says_node_runtime_unavailable() {
        // No runtime is set on these scenes: Node is off.
        let Err(err) = dispatch_on(&registry(), "node").await else {
            panic!("expected an error")
        };
        assert!(
            err.is_engine(),
            "it is the engine's to fix, not the caller's"
        );
        let CallFail::Unavailable(text) = err else {
            panic!("expected Unavailable")
        };
        // The caller does not learn how the operator configures the engine.
        assert_eq!(text, "node_runtime_unavailable");
    }

    #[test]
    fn a_nested_call_sees_internal_actions_but_not_routes_or_undeclared_public_ones() {
        let mut reg = Registry::default();
        let mut route = func(Kind::Action, Tier::Strict, true, None);
        route.http = true;
        for (name, func) in [
            (
                "open",
                func(Kind::Action, Tier::Strict, false, Some(Access::User)),
            ),
            ("noAccess", func(Kind::Action, Tier::Strict, false, None)),
            ("hidden", func(Kind::Action, Tier::Strict, true, None)),
            ("route", route),
            (
                "read",
                func(Kind::Query, Tier::Strict, false, Some(Access::User)),
            ),
        ] {
            reg.insert(name.into(), func);
        }
        let reg = Arc::new(Mutex::new(reg));
        let good = json!({ "n": 1 });
        assert!(ensure_nested_action(&reg, "open", &good).is_ok());
        // An `internalAction` is there for an action, as an `internalMutation` is for `runMutation`;
        // for a client it does not exist.
        assert!(ensure_nested_action(&reg, "hidden", &good).is_ok());
        assert!(matches!(
            ensure_action(&reg, "hidden", &good),
            Err(CallFail::NotRegistered(_))
        ));
        // A route is not called by name, from anywhere.
        assert!(matches!(
            ensure_nested_action(&reg, "route", &good),
            Err(CallFail::NotRegistered(_))
        ));
        assert!(matches!(
            ensure_action(&reg, "route", &good),
            Err(CallFail::NotRegistered(_))
        ));
        // A public action must declare its access for a nested call too.
        let Err(CallFail::Caller(text)) = ensure_nested_action(&reg, "noAccess", &good) else {
            panic!("no access")
        };
        assert_eq!(text, "access not declared");
        assert!(matches!(
            ensure_nested_action(&reg, "read", &good),
            Err(CallFail::Caller(_))
        ));
        assert!(matches!(
            ensure_nested_action(&reg, "open", &json!({ "n": "x" })),
            Err(CallFail::Caller(_))
        ));
        assert!(matches!(
            ensure_nested_action(&reg, "gone", &good),
            Err(CallFail::NotRegistered(_))
        ));
    }

    /// Node actions that call each other, through the real router and a real worker pool, with
    /// no database: everything here is decided before a query or a mutation would run.
    mod nested {
        use super::*;
        use crate::node::config::{Egress, Mode, NodeConfig};
        use crate::node::pool::Artifact;
        use crate::node::runtime::NodeRuntime;

        const MODULE: &str = r#"
            export const who = { handler: async (ctx) => ({
                kind: ctx.auth.kind,
                identity: await ctx.auth.getUserIdentity(),
                server: ctx.auth.serverKey(),
            }) };
            export const double = { handler: (_ctx, a) => a.n * 2 };
            export const fails = { handler: () => { throw new Error("the nested one failed"); } };
            export const callsWho = { handler: (ctx) => ctx.runAction("who", { n: 0 }) };
            export const tries = { handler: async (ctx) => {
                const out = {};
                const attempt = async (key, fn) => { try { out[key] = await fn(); } catch (e) { out[key] = "error: " + e.message; } };
                await attempt("double", () => ctx.runAction("double", { n: 21 }));
                await attempt("fails", () => ctx.runAction("fails", { n: 0 }));
                await attempt("missing", () => ctx.runAction("missing", { n: 0 }));
                await attempt("web", () => ctx.runAction("web", { n: 0 }));
                await attempt("noAccess", () => ctx.runAction("noAccess", { n: 0 }));
                await attempt("badArgs", () => ctx.runAction("double", { n: "x" }));
                await attempt("queryIsNotAnAction", () => ctx.runAction("read", { n: 0 }));
                await attempt("actionIsNotAQuery", () => ctx.runQuery("double", { n: 0 }));
                await attempt("noQuery", () => ctx.runQuery("missing", { n: 0 }));
                await attempt("notAMutation", () => ctx.runMutation("double", { n: 0 }));
                return out;
            } };
            export const chain = { handler: (ctx, a) => ctx.runAction("chain", { n: a.n + 1 }) };
            export const hold = { handler: async (_ctx, a) => { await new Promise((r) => setTimeout(r, a.n)); return "held"; } };
            // Three nested calls at once, each holding its worker for `n` ms.
            export const fan = { handler: async (ctx, a) => {
                const all = await Promise.allSettled([1, 2, 3].map(() => ctx.runAction("hold", { n: a.n })));
                return all.map((r) => (r.status === "fulfilled" ? r.value : "error: " + r.reason.message));
            } };
        "#;

        fn node_registry() -> Arc<Mutex<Registry>> {
            let mut reg = Registry::default();
            let public = || Some(Access::Public("test".into()));
            for name in [
                "who", "double", "fails", "callsWho", "tries", "chain", "hold", "fan",
            ] {
                reg.insert(name.into(), func(Kind::Action, Tier::Node, false, public()));
            }
            reg.insert("web".into(), func(Kind::Action, Tier::Web, false, public()));
            reg.insert(
                "noAccess".into(),
                func(Kind::Action, Tier::Strict, false, None),
            );
            reg.insert(
                "read".into(),
                func(Kind::Query, Tier::Strict, false, public()),
            );
            Arc::new(Mutex::new(reg))
        }

        /// Scenes with a Node pool of `workers` and the module above, or `None` without `node`.
        fn scenes_with_node(workers: usize) -> Option<script::Scenes> {
            if crate::node::resolve::resolve_node_from_env(None).is_err() {
                eprintln!("skipping: `node` is not on PATH");
                return None;
            }
            let runtime = NodeRuntime::from_config(&NodeConfig {
                mode: Mode::SpawnUnsafe,
                workers,
                egress: Egress::Guarded,
                node_bin: None,
            });
            runtime.install(Some(Arc::new(Artifact {
                hash: "nested-test".into(),
                source: MODULE.into(),
            })));
            let scenes = script::Scenes::new(String::new(), Default::default());
            scenes.set_node(Arc::new(runtime));
            Some(scenes)
        }

        async fn call(
            scenes: &script::Scenes,
            name: &str,
            args: Value,
            identity: Option<&Value>,
        ) -> Result<Value, CallFail> {
            call_in(scenes, name, args, identity, None).await
        }

        /// `client` is the caps of a client's call tree, or `None` for a job's.
        async fn call_in(
            scenes: &script::Scenes,
            name: &str,
            args: Value,
            identity: Option<&Value>,
            client: Option<&ClientSlots>,
        ) -> Result<Value, CallFail> {
            let reg = node_registry();
            // The pool never connects: nothing here reaches the database.
            let pool = sqlx::postgres::PgPoolOptions::new()
                .connect_lazy("postgres://nobody@127.0.0.1:1/none")
                .unwrap();
            let isolates = Pool::new(1, 1);
            let func = reg.lock().unwrap().get(name).cloned();
            dispatch_func(
                func.as_ref(),
                &pool,
                &pool,
                &isolates,
                scenes,
                &reg,
                &Kick::new(),
                name,
                &args,
                1,
                "key",
                None,
                identity,
                client,
            )
            .await
        }

        fn ok(res: Result<Value, CallFail>) -> Value {
            res.unwrap_or_else(|err| panic!("the call failed: {}", err.message()))
        }

        #[tokio::test]
        async fn a_nested_action_runs_as_the_same_caller_and_its_failures_come_back() {
            let Some(scenes) = scenes_with_node(3) else {
                return;
            };
            // Each level sees who the top call is: the engine passes the identity down, and the
            // nested worker is another process.
            let user = json!({"tokenIdentifier": "t|u1", "subject": "u1"});
            let out = ok(call(&scenes, "callsWho", json!({"n": 0}), Some(&user)).await);
            assert_eq!(
                out,
                json!({"kind": "user", "identity": user, "server": null})
            );
            let key = json!({"$serverKey": {"tenantId": "acme"}});
            let out = ok(call(&scenes, "callsWho", json!({"n": 0}), Some(&key)).await);
            assert_eq!(out["kind"], "server");
            assert_eq!(out["server"], json!({"tenantId": "acme"}));
            let out = ok(call(&scenes, "callsWho", json!({"n": 0}), None).await);
            assert_eq!(out["kind"], "system");

            let out = ok(call(&scenes, "tries", json!({"n": 0}), None).await);
            assert_eq!(out["double"], 42);
            assert_eq!(out["fails"], "error: the nested one failed");
            assert_eq!(out["missing"], "error: function not registered: missing");
            assert!(
                out["web"]
                    .as_str()
                    .unwrap()
                    .contains("web tier is not supported yet"),
                "{out}"
            );
            assert_eq!(out["noAccess"], "error: access not declared");
            assert_eq!(out["badArgs"], "error: n: expected number");
            assert_eq!(out["queryIsNotAnAction"], "error: it is not an action");
            assert_eq!(out["actionIsNotAQuery"], "error: is not a query");
            assert_eq!(out["noQuery"], "error: function not registered: missing");
            assert_eq!(out["notAMutation"], "error: it is not a mutation");
        }

        #[tokio::test]
        async fn actions_calling_actions_stop_at_the_depth_limit() {
            use crate::node::host::MAX_ACTION_DEPTH;
            // Enough workers for every level at once, so only the depth decides.
            let Some(scenes) = scenes_with_node(MAX_ACTION_DEPTH as usize + 2) else {
                return;
            };
            let Err(CallFail::Caller(text)) = call(&scenes, "chain", json!({"n": 0}), None).await
            else {
                panic!("the chain must end in the caller's error")
            };
            assert!(
                text.contains("levels deep at most")
                    && text.contains(&MAX_ACTION_DEPTH.to_string()),
                "{text}"
            );
            // Levels 0 to 4 each ran on a worker of their own: the limit stopped a call from
            // level 4, not an earlier failure.
            let node = scenes.node();
            let workers = node.pool().expect("node is on");
            assert_eq!(workers.spawned(), MAX_ACTION_DEPTH as u64 + 1);
        }

        #[tokio::test]
        async fn a_clients_call_tree_stays_inside_the_client_caps_and_leaves_workers_for_jobs() {
            // Four workers; a client may hold two of them (its own call and one nested).
            let Some(scenes) = scenes_with_node(4) else {
                return;
            };
            let slots = ClientSlots::new(8, 2, 8);
            // What `/api/action` does before it dispatches.
            let top = slots.enter("t1", Tier::Node).ok().expect("a slot");
            let (fan, job) = tokio::join!(
                call_in(&scenes, "fan", json!({"n": 2500}), None, Some(&slots)),
                async {
                    // Let the client's call start its nested ones.
                    tokio::time::sleep(Duration::from_millis(700)).await;
                    // With the client's half of the pool taken, a job finds a worker at once.
                    tokio::time::timeout(
                        Duration::from_millis(1800),
                        call(&scenes, "double", json!({"n": 4}), None),
                    )
                    .await
                },
            );
            drop(top);
            let job = job.expect("the job did not wait for a worker");
            assert_eq!(ok(job), 8);
            // One nested call got the second client slot; the other two were refused at once.
            let fan = ok(fan);
            let mut fan: Vec<String> = fan
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_string())
                .collect();
            fan.sort();
            assert_eq!(
                fan,
                [
                    "error: server busy".to_string(),
                    "error: server busy".to_string(),
                    "held".to_string()
                ]
            );
            // The refused ones took nothing: the slots are all back.
            assert!(slots.enter("t1", Tier::Node).is_ok());
            assert!(slots.nested(Tier::Node).is_ok());
        }

        #[tokio::test]
        async fn a_jobs_call_tree_uses_the_whole_pool() {
            let Some(scenes) = scenes_with_node(4) else {
                return;
            };
            // No client caps: the action and its three nested calls take all four workers.
            let out = ok(call(&scenes, "fan", json!({"n": 400}), None).await);
            assert_eq!(out, json!(["held", "held", "held"]));
        }

        #[tokio::test]
        async fn a_nested_call_with_no_free_worker_is_server_busy_not_a_wait() {
            // Two workers, a chain that needs three: the third level finds none and the whole call
            // fails `server busy` at once, a retryable 503 on a route. It does not wait for the
            // 30 s limit with every worker held.
            let Some(scenes) = scenes_with_node(2) else {
                return;
            };
            let started = std::time::Instant::now();
            let out = call(&scenes, "chain", json!({"n": 0}), None).await;
            assert!(
                matches!(out, Err(CallFail::Busy)),
                "{:?}",
                out.map_err(|e| e.message().to_string())
            );
            assert!(
                started.elapsed() < Duration::from_secs(15),
                "{:?}",
                started.elapsed()
            );
        }
    }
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
