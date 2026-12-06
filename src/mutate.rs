use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use crate::sequence::Kick;
use rand::Rng;
use serde_json::Value;
use sqlx::types::Json;
use sqlx::{PgPool, Postgres, Row, Transaction};

use crate::anno::{self, Change, Read, Scope};
use crate::db::{self, Mode, Session};
use crate::exec;
use crate::idempotency::KeyScope;
use crate::isolate::{CallFail, Pool};
use crate::limits::{MAX_ATTEMPTS, MUTATION_LIMIT};
use crate::registry::{self, Kind, Registry};
use crate::script;

/// `effects` row that an action's mutation inserts in its own transaction.
#[derive(Clone, Copy)]
pub struct Effect<'a> {
    pub key: &'a str,
    pub job: &'a str,
    pub step: i64,
    pub owner: crate::actions::Owner<'a>,
}

pub struct MutOut {
    pub commit: i64,
    pub result: Value,
    /// `logLines` for the client (see `QueryOut::logs`).
    pub logs: Vec<String>,
    /// The key already had this result: the handler did not run (or this transaction was rolled back).
    pub replayed: bool,
}

#[derive(Debug)]
pub enum StepErr {
    Internal(String),
    Retry,
    Conflict,
}

/// Error from a hook that runs inside the mutation attempt.
pub enum HookErr {
    /// 400. The text may reach the client: it carries no secrets.
    Caller(String),
    /// 409. The text may reach the client.
    Conflict(String),
    /// Another attempt. This attempt's transaction is rolled back.
    Retry,
    /// 500. The text is written to the log: it must be fixed, with no rows or secrets.
    Internal(String),
}

/// Work in the same transaction as the mutation, before and after the handler.
/// `prepare` opens the transaction (which is why it must set `session.now_ms`).
pub trait AttemptHook: Send + Sync {
    fn prepare<'a>(
        &'a self,
        tx: &'a mut Transaction<'static, Postgres>,
        session: &'a mut Session,
    ) -> Pin<Box<dyn Future<Output = Result<(), HookErr>> + Send + 'a>>;

    fn finish<'a>(
        &'a self,
        tx: &'a mut Transaction<'static, Postgres>,
        session: &'a mut Session,
        result: &'a Value,
    ) -> Pin<Box<dyn Future<Output = Result<(), HookErr>> + Send + 'a>>;
}

pub async fn conflict_sleep(attempt: u32) {
    let unit = rand::thread_rng().gen_range(0u64..=20);
    let wait = unit.saturating_mul(u64::from(attempt.max(1)));
    if wait > 0 {
        tokio::time::sleep(Duration::from_millis(wait)).await;
    }
}

static JOB_INFLIGHT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// FIFO queue for the lane: the first to wait is the first in (no cutting in line).
static JOB_GATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A slot in the job lane; released on drop. Only `job_lane` creates it.
pub struct JobLane(());

impl Drop for JobLane {
    fn drop(&mut self) {
        JOB_INFLIGHT.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// Lane for job mutations: outside a job it does not wait at all. Inside one, it waits for a
/// slot according to the pressure (`pressure::job_limit`): with clients waiting for an isolate
/// or high CPU, jobs run one at a time; with idle CPU, up to `limits::job_mutations()`. Clients
/// and fan-out never wait here.
pub async fn job_lane() -> Option<JobLane> {
    use std::sync::atomic::Ordering;
    if crate::metrics::path() != crate::metrics::Path::Job {
        return None;
    }
    let started = std::time::Instant::now();
    let max = crate::limits::job_mutations();
    // Only the head of the queue checks for a slot; the rest wait their turn behind it.
    let _turn = JOB_GATE.lock().await;
    loop {
        let now = JOB_INFLIGHT.load(Ordering::Acquire);
        if now < crate::pressure::job_limit(max) {
            JOB_INFLIGHT.fetch_add(1, Ordering::AcqRel);
            let lane = JobLane(());
            crate::metrics::JOB_LANE_WAIT.since(started);
            return Some(lane);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

pub async fn commit(
    pool: &PgPool,
    isolates: &Pool,
    scenes: &crate::script::Scenes,
    registry: &Arc<std::sync::Mutex<Registry>>,
    kick: &Kick,
    name: &str,
    args: &Value,
    identity: Option<&Value>,
    key: Option<&KeyScope>,
) -> Result<MutOut, CallFail> {
    commit_effect(
        pool, isolates, scenes, registry, kick, name, args, None, identity, key, false,
    )
    .await
}

/// `commit` for a call from a client (WebSocket or `POST /api/mutation`): an `internalMutation`
/// is not registered for it. The check runs after the write pass, against the registry the
/// mutation will run with, so a call that waited out a deploy sees the new visibility.
pub async fn commit_client(
    pool: &PgPool,
    isolates: &Pool,
    scenes: &crate::script::Scenes,
    registry: &Arc<std::sync::Mutex<Registry>>,
    kick: &Kick,
    name: &str,
    args: &Value,
    identity: Option<&Value>,
    key: Option<&KeyScope>,
) -> Result<MutOut, CallFail> {
    commit_effect(
        pool, isolates, scenes, registry, kick, name, args, None, identity, key, true,
    )
    .await
}

/// Same as `commit`, and also inserts the `effects` row in the same transaction.
pub async fn commit_with_effect(
    pool: &PgPool,
    isolates: &Pool,
    scenes: &crate::script::Scenes,
    registry: &Arc<std::sync::Mutex<Registry>>,
    kick: &Kick,
    name: &str,
    args: &Value,
    effect: Effect<'_>,
) -> Result<MutOut, CallFail> {
    commit_effect(
        pool,
        isolates,
        scenes,
        registry,
        kick,
        name,
        args,
        Some(effect),
        None,
        None,
        false,
    )
    .await
}

/// Runs the mutation and always rolls the transaction back: whatever the handler writes,
/// schedules or reserves does not persist (`migrate run --dry-run`).
pub async fn dry_run(
    pool: &PgPool,
    isolates: &Pool,
    scenes: &crate::script::Scenes,
    registry: &Arc<std::sync::Mutex<Registry>>,
    name: &str,
    args: &Value,
) -> Result<Value, CallFail> {
    let source = script::build(scenes, true, name, args, "mutation", 0, None);
    let running = crate::isolate::start_in(isolates, source, MUTATION_LIMIT).await?;
    let mut tx = pool
        .begin()
        .await
        .map_err(|err| CallFail::internal(err.to_string()))?;
    let now_ms = db::read_now_ms(&mut tx).await.map_err(CallFail::internal)?;
    let mut session = Session::new(Mode::Mutation, now_ms, registry.clone());
    let driven = exec::drive_running(running, &mut tx, &mut session).await;
    let _ = tx.rollback().await;
    driven.map_err(|err| err.as_engine(session.engine_fault))
}

async fn commit_effect(
    pool: &PgPool,
    isolates: &Pool,
    scenes: &crate::script::Scenes,
    registry: &Arc<std::sync::Mutex<Registry>>,
    kick: &Kick,
    name: &str,
    args: &Value,
    effect: Option<Effect<'_>>,
    identity: Option<&Value>,
    key: Option<&KeyScope>,
    client: bool,
) -> Result<MutOut, CallFail> {
    // Before reading the registry: a deploy swaps it while it holds the write side. That includes
    // visibility: a client call checked before the pass could run a mutation the deploy made internal.
    let _pass = scenes.write_pass().await;
    ensure_mutation(registry, name, args, client)?;
    let _lane = job_lane().await;
    let started = std::time::Instant::now();
    let out = commit_attempts(
        pool, isolates, scenes, registry, kick, name, args, effect, identity, key, None,
    )
    .await;
    crate::metrics::MUTATION_TOTAL.since(started);
    out
}

/// Like `commit`, with a null (system) identity and a hook in the same transaction.
/// The caller has already checked that `name` is an `internalMutation`; otherwise it is not
/// called (a public function with a null identity goes through the access gate).
pub async fn commit_with_hook(
    pool: &PgPool,
    isolates: &Pool,
    scenes: &crate::script::Scenes,
    registry: &Arc<std::sync::Mutex<Registry>>,
    kick: &Kick,
    name: &str,
    args: &Value,
    hook: &dyn AttemptHook,
) -> Result<MutOut, CallFail> {
    let _pass = scenes.write_pass().await;
    ensure_internal_mutation(registry, name)?;
    ensure_mutation(registry, name, args, false)?;
    let _lane = job_lane().await;
    let started = std::time::Instant::now();
    let out = commit_attempts(
        pool, isolates, scenes, registry, kick, name, args, None, None, None, Some(hook),
    )
    .await;
    crate::metrics::MUTATION_TOTAL.since(started);
    out
}

fn ensure_internal_mutation(
    registry: &Arc<std::sync::Mutex<Registry>>,
    name: &str,
) -> Result<(), CallFail> {
    let registry = registry.lock().map_err(|_| CallFail::internal("registry lock poisoned"))?;
    let func = registry
        .get(name)
        .ok_or_else(|| CallFail::not_registered(name))?;
    if func.internal && func.kind == Kind::Mutation && !func.http {
        Ok(())
    } else {
        Err(CallFail::caller("must be an internalMutation"))
    }
}

#[allow(clippy::too_many_arguments)]
async fn commit_attempts(
    pool: &PgPool,
    isolates: &Pool,
    scenes: &crate::script::Scenes,
    registry: &Arc<std::sync::Mutex<Registry>>,
    kick: &Kick,
    name: &str,
    args: &Value,
    effect: Option<Effect<'_>>,
    identity: Option<&Value>,
    key: Option<&KeyScope>,
    hook: Option<&dyn AttemptHook>,
) -> Result<MutOut, CallFail> {
    // The policy the engine validated at load time: the prelude compares it with its own (`script::Check`).
    let check = script::Check {
        expected: registry
            .lock()
            .map_err(|_| CallFail::internal("registry lock poisoned"))?
            .get(name)
            .and_then(crate::access::expected_policy),
        ..Default::default()
    };
    // A retry after a conflict does not keep the earlier attempt's log lines.
    let log_mark = crate::logs::mark();
    for attempt in 1..=MAX_ATTEMPTS {
        if attempt > 1 {
            crate::metrics::bump(crate::metrics::Counter::MutationRetry, 1);
            crate::logs::rewind(log_mark);
        }
        // The connection is acquired by the first op that hits the database (`LazyTx`), not
        // before running the script.
        let mut lazy = exec::LazyTx::new(pool);
        let mut session = Session::new(Mode::Mutation, 0, registry.clone());
        if let Some(hook) = hook {
            if lazy.get().await.is_err() {
                eprintln!("vitral: auth: could not open the transaction");
                return Err(CallFail::internal("internal error"));
            }
            // `drive_lazy` does not overwrite `now_ms` if the transaction is already open.
            session.now_ms = lazy.now_ms;
            let prepared = {
                let tx = match lazy.get().await {
                    Ok(tx) => tx,
                    Err(_) => return Err(CallFail::internal("internal error")),
                };
                hook.prepare(tx, &mut session).await
            };
            if let Err(err) = prepared {
                lazy.rollback().await;
                match err {
                    HookErr::Retry => {
                        conflict_sleep(attempt).await;
                        continue;
                    }
                    HookErr::Caller(message) | HookErr::Conflict(message) => {
                        return Err(CallFail::caller(message));
                    }
                    HookErr::Internal(message) => return Err(CallFail::internal(message)),
                }
            }
        }
        let source =
            script::build_checked(scenes, true, name, args, "mutation", 0, identity, None, &check);
        let driven =
            exec::drive_lazy(isolates, &mut lazy, &mut session, source, MUTATION_LIMIT).await;
        if session.force_retry {
            lazy.rollback().await;
            conflict_sleep(attempt).await;
            continue;
        }
        let result = match driven {
            // A limit fails the whole mutation even if the scene catches it: nothing is committed.
            Ok(_) if session.limited.is_some() => {
                lazy.rollback().await;
                return Err(session.limited.take().expect("limited").into());
            }
            Ok(result) => result,
            Err(err) => {
                lazy.rollback().await;
                if let Some(limited) = session.limited.take()
                    && !session.engine_fault
                {
                    return Err(limited.into());
                }
                return Err(err.as_engine(session.engine_fault));
            }
        };
        if let Err(err) = lazy.get().await {
            return Err(CallFail::internal(err));
        }
        let snapshot = lazy.snapshot.clone();
        let scope = session.scope();
        let tx = lazy.get().await.map_err(CallFail::internal)?;
        let locked = match validate_timed(tx, &snapshot, &session.reads, &scope).await {
            Ok(at) => at,
            Err(StepErr::Conflict) | Err(StepErr::Retry) => {
                lazy.rollback().await;
                conflict_sleep(attempt).await;
                continue;
            }
            Err(StepErr::Internal(message)) => {
                lazy.rollback().await;
                return Err(CallFail::internal(message));
            }
        };
        if let Some(hook) = hook {
            let finished = {
                let tx = match lazy.get().await {
                    Ok(tx) => tx,
                    Err(_) => {
                        lazy.rollback().await;
                        return Err(CallFail::internal("internal error"));
                    }
                };
                hook.finish(tx, &mut session, &result).await
            };
            if let Err(err) = finished {
                lazy.rollback().await;
                match err {
                    HookErr::Retry => {
                        conflict_sleep(attempt).await;
                        continue;
                    }
                    HookErr::Caller(message) | HookErr::Conflict(message) => {
                        return Err(CallFail::caller(message));
                    }
                    HookErr::Internal(message) => return Err(CallFail::internal(message)),
                }
            }
        }
        if let Some(effect) = effect {
            let tx = lazy.get().await.map_err(CallFail::internal)?;
            // Only the run that owns the job commits a step. FOR SHARE conflicts with
            // the FOR UPDATE in `finish_action`: forgetting a 429/5xx and this commit
            // cannot interleave.
            let owned = sqlx::query(
                "SELECT 1 FROM jobs WHERE id = $1 AND status = 'running' AND locked_by = $2 \
                 FOR SHARE",
            )
            .bind(effect.owner.job_id)
            .bind(effect.owner.token)
            .fetch_optional(&mut **tx)
            .await;
            match owned {
                Ok(Some(_)) => {}
                Ok(None) => {
                    lazy.rollback().await;
                    return Err(CallFail::internal("the job no longer belongs to this run"));
                }
                Err(err) => {
                    lazy.rollback().await;
                    match step_sql(err) {
                        StepErr::Internal(message) => return Err(CallFail::internal(message)),
                        StepErr::Retry | StepErr::Conflict => {
                            conflict_sleep(attempt).await;
                            continue;
                        }
                    }
                }
            }
            let inserted = sqlx::query(
                "INSERT INTO effects (key, kind, result, job_key, step) \
                 VALUES ($1, 'mutation', $2, $3, $4) ON CONFLICT (key) DO NOTHING",
            )
            .bind(effect.key)
            .bind(Json(&result))
            .bind(effect.job)
            .bind(effect.step)
            .execute(&mut **tx)
            .await;
            match inserted {
                Ok(done) if done.rows_affected() == 1 => {}
                Ok(_) => {
                    // Another process already did this step: this write does not go in twice.
                    lazy.rollback().await;
                    let stored = crate::actions::load_effect(pool, effect.key)
                        .await
                        .map_err(CallFail::internal)?
                        .ok_or_else(|| CallFail::internal("the mutation step disappeared"))?;
                    return Ok(MutOut {
                        commit: 0,
                        result: stored,
                        logs: Vec::new(),
                        replayed: false,
                    });
                }
                Err(err) => {
                    lazy.rollback().await;
                    match step_sql(err) {
                        StepErr::Internal(message) => return Err(CallFail::internal(message)),
                        StepErr::Retry | StepErr::Conflict => {
                            conflict_sleep(attempt).await;
                            continue;
                        }
                    }
                }
            }
        }
        if let Some(scope) = key {
            let stored_commit = if session.changes.is_empty() {
                Some(lazy.c0)
            } else {
                None
            };
            let hours = i32::try_from(crate::limits::mutation_key_ttl_hours()).unwrap_or(24);
            let tx = lazy.get().await.map_err(CallFail::internal)?;
            let inserted = sqlx::query(crate::idempotency::insert_sql())
                .bind(&scope.tenant)
                .bind(&scope.principal)
                .bind(&scope.key)
                .bind(&scope.func)
                .bind(&scope.args_hash)
                .bind(Json(&result))
                .bind(stored_commit)
                .bind(hours)
                .execute(&mut **tx)
                .await;
            match inserted {
                Ok(done) if done.rows_affected() == 1 => {}
                Ok(_) => {
                    // Another transaction already left the key live, or this transaction's
                    // `now()` and the lookup's differ near the TTL: the WHERE does not
                    // overwrite it. This write does not go in.
                    lazy.rollback().await;
                    crate::logs::rewind(log_mark);
                    match replay_stored(pool, kick, scope).await? {
                        Some(out) => return Ok(out),
                        // The row cannot be read. Not an engine failure: try again,
                        // within the `MAX_ATTEMPTS` cap.
                        None => {
                            conflict_sleep(attempt).await;
                            continue;
                        }
                    }
                }
                Err(err) => {
                    lazy.rollback().await;
                    match step_sql(err) {
                        StepErr::Internal(message) => return Err(CallFail::internal(message)),
                        StepErr::Retry | StepErr::Conflict => {
                            conflict_sleep(attempt).await;
                            continue;
                        }
                    }
                }
            }
        }
        // The commit goes last, in a single round trip (INSERT + COMMIT) and with no global
        // lock: the number is assigned by a sequencing pass after it commits (`sequence`).
        let commit_num = if session.changes.is_empty() {
            let num = lazy.c0;
            let committed = lazy.commit().await;
            crate::metrics::COMMIT_LOCK_HOLD.since(locked);
            if let Err(err) = committed {
                if is_retryable_sql(&err) {
                    conflict_sleep(attempt).await;
                    continue;
                }
                return Err(CallFail::internal(err.to_string()));
            }
            num
        } else {
            let insert = insert_pending_sql(&session.changes, key).map_err(CallFail::internal)?;
            let sql = format!("{insert}; COMMIT; BEGIN");
            let committed = lazy.commit_with(&sql).await;
            crate::metrics::COMMIT_LOCK_HOLD.since(locked);
            let id = match pending_id(committed) {
                Ok(id) => id,
                Err(Some(message)) => return Err(CallFail::internal(message)),
                Err(None) => {
                    conflict_sleep(attempt).await;
                    continue;
                }
            };
            // Already committed: from here on there are no retries (that would write twice).
            crate::quota::jobs_committed(&session.scheduled);
            session.scheduled.clear();
            let num = kick.settle(pool, id).await.map_err(CallFail::internal)?;
            if let Some(scope) = key {
                // The client already has the number. If this fails, a retry gets it from `commit_id`.
                let _ = sqlx::query(
                    "UPDATE mutation_keys SET commit_num = $4 \
                     WHERE tenant = $1 AND principal = $2 AND key = $3 AND commit_num IS NULL",
                )
                .bind(&scope.tenant)
                .bind(&scope.principal)
                .bind(&scope.key)
                .bind(num)
                .execute(pool)
                .await;
            }
            crate::metrics::committed(num);
            kick.notify_one();
            num
        };
        crate::quota::jobs_committed(&session.scheduled);
        return Ok(MutOut {
            commit: commit_num,
            result,
            logs: Vec::new(),
            replayed: false,
        });
    }
    crate::metrics::bump(crate::metrics::Counter::ConflictExhausted, 1);
    Err(CallFail::internal("conflict"))
}

/// The `id` returned by INSERT + COMMIT; `Err(None)` if it must be retried.
fn pending_id(
    committed: Result<Vec<sqlx::postgres::PgRow>, sqlx::Error>,
) -> Result<i64, Option<String>> {
    match committed {
        Ok(rows) => match rows.first() {
            Some(row) => row
                .try_get::<i64, _>(0)
                .map_err(|err| Some(err.to_string())),
            None => Err(Some("the commit did not return its id".into())),
        },
        Err(err) if is_retryable_sql(&err) => Err(None),
        Err(err) => Err(Some(err.to_string())),
    }
}

/// The key's live row, as a replay. We only get here after THIS attempt ran its handler, and
/// with it the gate (and, for `custom`, the handler's rule), in the same transaction that lost
/// the key's `INSERT`: what is returned has already passed the caller's check. The replay for a
/// client that has not run anything is `Engine::prepare_idempotency`, which checks first.
///
/// `None` if it is gone: the INSERT's `now()` and this read's are not the same, and near the
/// TTL the WHERE does not overwrite a row the lookup cannot see either. The caller retries; it
/// is not a 500.
async fn replay_stored(
    pool: &PgPool,
    kick: &Kick,
    scope: &KeyScope,
) -> Result<Option<MutOut>, CallFail> {
    match crate::idempotency::lookup(pool, scope).await? {
        Some(stored) => {
            let commit = crate::idempotency::resolve_commit(
                pool,
                kick,
                stored.commit_num,
                stored.commit_id,
            )
            .await
            .map_err(CallFail::internal)?;
            Ok(Some(MutOut {
                commit,
                result: stored.result,
                logs: Vec::new(),
                replayed: true,
            }))
        }
        None => Ok(None),
    }
}

/// `client`: the call comes from outside (WebSocket or HTTP API). An internal function does not
/// exist for it: the same error as an unregistered one, checked before the kind and the args so a
/// client cannot probe it.
pub(crate) fn ensure_mutation(
    registry: &Arc<std::sync::Mutex<Registry>>,
    name: &str,
    args: &Value,
    client: bool,
) -> Result<(), CallFail> {
    let registry = registry
        .lock()
        .map_err(|_| CallFail::internal("registry lock poisoned"))?;
    let func = registry
        .get(name)
        .ok_or_else(|| CallFail::not_registered(name))?;
    if client && func.internal {
        return Err(CallFail::not_registered(name));
    }
    if func.kind != Kind::Mutation {
        return Err(CallFail::caller("it is not a mutation"));
    }
    registry::validate_args(&func.args, args).map_err(CallFail::caller)
}

pub async fn validate(
    tx: &mut Transaction<'_, Postgres>,
    snapshot: &str,
    reads: &[Read],
    scope: &Scope,
) -> Result<(), StepErr> {
    validate_timed(tx, snapshot, reads, scope).await.map(|_| ())
}

/// Class of the per-tenant locks (two-integer form: a different space from the `bigint` of
/// `ADVISORY_LOCK_KEY`). The scope lock is `(SCOPE_CLASS, 0)`.
const SCOPE_CLASS: i32 = 58_234;
const TENANT_CLASS: i32 = 58_235;

/// Stable key for a tenant (FNV-1a). Two tenants that collide are merely over-serialized.
pub fn tenant_key(tenant: &str) -> i32 {
    let mut h: u32 = 0x811c_9dc5;
    for b in tenant.as_bytes() {
        h ^= *b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    h as i32
}

/// Takes the locks for `scope`, always in the same order (scope, then tenants by key) to avoid
/// deadlocks. Reentrant within the transaction.
pub async fn lock_scope(tx: &mut Transaction<'_, Postgres>, scope: &Scope) -> Result<(), StepErr> {
    match scope {
        Scope::All => {
            crate::metrics::bump(crate::metrics::Counter::ScopeAll, 1);
            sqlx::query("SELECT pg_advisory_xact_lock($1, 0)")
                .bind(SCOPE_CLASS)
                .execute(&mut **tx)
                .await
                .map_err(step_sql)?;
        }
        Scope::Tenants(tenants) => {
            crate::metrics::bump(crate::metrics::Counter::ScopeTenant, 1);
            let mut keys: Vec<i32> = tenants.iter().map(|t| tenant_key(t)).collect();
            keys.sort_unstable();
            keys.dedup();
            match keys.as_slice() {
                [] => {
                    sqlx::query("SELECT pg_advisory_xact_lock_shared($1, 0)")
                        .bind(SCOPE_CLASS)
                        .execute(&mut **tx)
                        .await
                        .map_err(step_sql)?;
                }
                [one] => {
                    // One round trip: the SELECT list is evaluated in order.
                    sqlx::query(
                        "SELECT pg_advisory_xact_lock_shared($1, 0), pg_advisory_xact_lock($2, $3)",
                    )
                    .bind(SCOPE_CLASS)
                    .bind(TENANT_CLASS)
                    .bind(*one)
                    .execute(&mut **tx)
                    .await
                    .map_err(step_sql)?;
                }
                many => {
                    sqlx::query("SELECT pg_advisory_xact_lock_shared($1, 0)")
                        .bind(SCOPE_CLASS)
                        .execute(&mut **tx)
                        .await
                        .map_err(step_sql)?;
                    for key in many {
                        sqlx::query("SELECT pg_advisory_xact_lock($1, $2)")
                            .bind(TENANT_CLASS)
                            .bind(*key)
                            .execute(&mut **tx)
                            .await
                            .map_err(step_sql)?;
                    }
                }
            }
        }
    }
    Ok(())
}

/// Takes the locks for `scope` and looks for a commit after `c0` that touches `reads`.
/// Returns when the locks were acquired (to measure how long they are held).
///
/// Why looking only at the commits of the in-scope tenants is enough: every commit that changes
/// data of tenant t holds t's lock (or the exclusive scope lock) until its COMMIT, and `num` is
/// assigned under the sequence lock, so `num` order is visibility order. With our locks held,
/// every earlier commit from those tenants is already visible and no new one gets in until we
/// commit. Reads that cannot be attributed to a tenant give `Scope::All`, which excludes
/// everyone and checks every commit, as before.
pub async fn validate_timed(
    tx: &mut Transaction<'_, Postgres>,
    snapshot: &str,
    reads: &[Read],
    scope: &Scope,
) -> Result<std::time::Instant, StepErr> {
    let asked = std::time::Instant::now();
    lock_scope(tx, scope).await?;
    let locked = std::time::Instant::now();
    crate::metrics::COMMIT_LOCK_WAIT
        .get(crate::metrics::path())
        .record(locked - asked);
    if reads.is_empty() {
        return Ok(locked);
    }
    let rows: Vec<(i64, Value)> = match scope {
        Scope::All => sqlx::query_as(
            "SELECT id, changed FROM commits \
                 WHERE xid >= pg_snapshot_xmin($1::pg_snapshot) \
                   AND NOT pg_visible_in_snapshot(xid, $1::pg_snapshot) ORDER BY id",
        )
        .bind(snapshot)
        .fetch_all(&mut **tx)
        .await
        .map_err(step_sql)?,
        Scope::Tenants(tenants) => sqlx::query_as(
            "SELECT id, changed FROM commits \
             WHERE xid >= pg_snapshot_xmin($1::pg_snapshot) \
               AND NOT pg_visible_in_snapshot(xid, $1::pg_snapshot) AND (wide OR tenants && $2) ORDER BY id",
        )
        .bind(snapshot)
        .bind(tenants)
        .fetch_all(&mut **tx)
        .await
        .map_err(step_sql)?,
    };
    for (_num, changed) in rows {
        let conflict = match db::changes_from(&changed) {
            Ok(changes) => anno::overlaps(reads, &changes),
            Err(()) => true,
        };
        if conflict {
            // The lock was held during the read; it is released by the caller's rollback.
            crate::metrics::COMMIT_LOCK_HOLD.since(locked);
            return Err(StepErr::Conflict);
        }
    }
    Ok(locked)
}

fn commit_tenants(changes: &[Change]) -> Vec<String> {
    let mut tenants: Vec<String> = changes.iter().map(|c| c.tenant_id.clone()).collect();
    tenants.sort();
    tenants.dedup();
    tenants
}

/// Writes the unnumbered commit. Takes the locks of the tenants it changes (if the caller
/// already holds them, there is no wait). For commits that did not go through `validate`
/// (import, files): after committing, the caller requests a pass with `Kick::sequence_soon`.
/// Returns the `id`, or `None` if there were no changes.
pub async fn write_commit(
    tx: &mut Transaction<'_, Postgres>,
    changes: &[Change],
) -> Result<Option<i64>, StepErr> {
    if changes.is_empty() {
        return Ok(None);
    }
    lock_scope(tx, &Scope::Tenants(commit_tenants(changes))).await?;
    let id: i64 =
        sqlx::query_scalar("INSERT INTO commits (changed, tenants) VALUES ($1, $2) RETURNING id")
            .bind(Json(anno::slim(changes)))
            .bind(commit_tenants(changes))
            .fetch_one(&mut **tx)
            .await
            .map_err(step_sql)?;
    Ok(Some(id))
}

/// `write_commit` for a commit that does not come from a mutation: its `origin`, and `wide` for a
/// change to every tenant of a table. A wide commit takes the exclusive scope lock and lists no
/// tenants, exactly as the capture's COMMIT-time step writes one (`extwrites.rs`); any other takes
/// the locks of the tenants it names. Returns the `id`, or `None` if there were no changes.
pub async fn write_commit_as(
    tx: &mut Transaction<'_, Postgres>,
    changes: &[Change],
    origin: &str,
    wide: bool,
) -> Result<Option<i64>, StepErr> {
    if changes.is_empty() {
        return Ok(None);
    }
    let tenants = if wide { Vec::new() } else { commit_tenants(changes) };
    let scope = if wide {
        Scope::All
    } else {
        Scope::Tenants(tenants.clone())
    };
    lock_scope(tx, &scope).await?;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO commits (changed, tenants, wide, origin) VALUES ($1, $2, $3, $4) RETURNING id",
    )
    .bind(Json(anno::slim(changes)))
    .bind(tenants)
    .bind(wide)
    .bind(origin)
    .fetch_one(&mut **tx)
    .await
    .map_err(step_sql)?;
    Ok(Some(id))
}

/// The INSERT of the unnumbered commit, with the values inlined in the text so it can be sent
/// together with the COMMIT in a single round trip (`raw_sql` takes no parameters). Literals only
/// double the single quote: the schema requires `standard_conforming_strings` (the default since
/// PG 9.1). With a key, the commit's `id` only exists inside this statement: a CTE copies it to
/// `mutation_keys` before the COMMIT. Without a key, the plain INSERT.
pub fn insert_pending_sql(changes: &[Change], key: Option<&KeyScope>) -> Result<String, String> {
    let slim = serde_json::to_string(&anno::slim(changes)).unwrap_or_else(|_| "[]".into());
    let tenants: Vec<String> = commit_tenants(changes)
        .iter()
        .map(|t| sql_literal(t))
        .collect::<Result<Vec<_>, _>>()?;
    let insert = format!(
        "INSERT INTO commits (changed, tenants) VALUES ({}::jsonb, ARRAY[{}]::text[]) RETURNING id",
        sql_literal(&slim)?,
        tenants.join(", ")
    );
    let Some(scope) = key else {
        return Ok(insert);
    };
    let tenant = sql_literal(&scope.tenant)?;
    let principal = sql_literal(&scope.principal)?;
    let idem_key = sql_literal(&scope.key)?;
    Ok(format!(
        "WITH c AS ({insert}), k AS (UPDATE mutation_keys SET commit_id = (SELECT id FROM c) \
         WHERE tenant = {tenant} AND principal = {principal} AND key = {idem_key}) SELECT id FROM c"
    ))
}

/// Literals that only double the single quote. A NUL would truncate the text in Postgres.
fn sql_literal(text: &str) -> Result<String, String> {
    if text.contains('\0') {
        return Err("SQL literals cannot contain the null character".into());
    }
    Ok(format!("'{}'", text.replace('\'', "''")))
}

fn step_sql(err: sqlx::Error) -> StepErr {
    if is_retryable_sql(&err) {
        StepErr::Retry
    } else {
        StepErr::Internal(err.to_string())
    }
}

fn is_retryable_sql(err: &sqlx::Error) -> bool {
    match err {
        sqlx::Error::Database(db) => {
            let state = db.code().map(|code| code.to_string()).unwrap_or_default();
            state == "40001" || state == "40P01"
        }
        _ => false,
    }
}

/// Same as the import batch: eight attempts, and the eighth is not retried.
pub const DIRECT_ATTEMPTS: u32 = 8;

/// What happened in a `commit_direct` attempt. An internal failure is not covered here: it is
/// returned immediately, without a retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttemptClass {
    /// The work failed and did not ask for a retry.
    Apply,
    /// 40001/40P01 in the work (`session.force_retry`).
    ApplyConflict,
    /// `write_commit` or the closing step after it asked for a retry.
    StepConflict,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttemptDecision {
    Retry,
    Exhausted,
    ReturnApply,
}

fn attempt_decision(class: AttemptClass, attempt: u32) -> AttemptDecision {
    match class {
        AttemptClass::Apply => AttemptDecision::ReturnApply,
        AttemptClass::ApplyConflict | AttemptClass::StepConflict => {
            if attempt < DIRECT_ATTEMPTS {
                AttemptDecision::Retry
            } else {
                AttemptDecision::Exhausted
            }
        }
    }
}

/// What `commit_direct` returns when the work finished and the transaction committed.
#[derive(Debug)]
pub struct DirectOut<T> {
    /// `commits.id` if there were changes. The `num` clients see is assigned by a sequencing
    /// pass (`Kick::settle` or the `sequence_soon` this function already requested).
    pub commit_id: Option<i64>,
    pub value: T,
}

/// Error from `commit_direct`. `ConflictExhausted` means serialization retries ran out.
#[derive(Debug)]
pub enum DirectErr<E> {
    Apply(E),
    /// Eight attempts with 40001/40P01. `apply` is the work's error if exhaustion came from
    /// there (`session.force_retry`); `None` if it came from `write_commit` or the closing step.
    ConflictExhausted { apply: Option<E> },
    Internal(String),
}

/// Error from the closing step that runs after `write_commit` and before the COMMIT (the import
/// progress). An `Internal` is not retried: that is how the `import_progress` `INSERT` fails today.
#[derive(Debug)]
pub enum AfterErr {
    Internal(String),
    Retry,
}

/// Future of the direct work. The alias exists so the trait's type does not trigger
/// `clippy::type_complexity`.
pub type DirectFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Work for a write that does not come from a scene: it runs inside the transaction and may be
/// repeated in full if there is a serialization conflict.
pub trait DirectWork {
    type Out: Send;
    type Err: Send;

    fn apply<'a>(
        &'a mut self,
        tx: &'a mut Transaction<'_, Postgres>,
        session: &'a mut Session,
    ) -> DirectFut<'a, Result<Self::Out, Self::Err>>;

    /// After `write_commit`, in the same transaction. Does nothing by default.
    fn after<'a>(
        &'a mut self,
        _tx: &'a mut Transaction<'_, Postgres>,
        _session: &'a Session,
        _value: &'a Self::Out,
    ) -> DirectFut<'a, Result<(), AfterErr>> {
        Box::pin(async { Ok(()) })
    }
}

/// A mutation-mode session, one transaction, the work, `write_commit`, COMMIT and the notice to
/// subscribers. On 40001/40P01 it retries up to eight times, like the import. If they run out,
/// `DirectErr::ConflictExhausted`.
pub async fn commit_direct<W: DirectWork>(
    pool: &PgPool,
    registry: &Arc<std::sync::Mutex<Registry>>,
    kick: &Kick,
    work: &mut W,
) -> Result<DirectOut<W::Out>, DirectErr<W::Err>> {
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let mut session = Session::new(Mode::Mutation, now_ms, registry.clone());
        let mut tx = match pool.begin().await {
            Ok(tx) => tx,
            Err(err) => return Err(DirectErr::Internal(err.to_string())),
        };
        let value = match work.apply(&mut tx, &mut session).await {
            Ok(value) => value,
            Err(err) => {
                let _ = tx.rollback().await;
                let class = if session.force_retry {
                    AttemptClass::ApplyConflict
                } else {
                    AttemptClass::Apply
                };
                match attempt_decision(class, attempt) {
                    AttemptDecision::Retry => {
                        conflict_sleep(attempt).await;
                        continue;
                    }
                    AttemptDecision::Exhausted => {
                        return Err(DirectErr::ConflictExhausted { apply: Some(err) });
                    }
                    AttemptDecision::ReturnApply => return Err(DirectErr::Apply(err)),
                }
            }
        };
        let commit_id = match write_commit(&mut tx, &session.changes).await {
            Ok(id) => id,
            Err(StepErr::Internal(message)) => {
                let _ = tx.rollback().await;
                return Err(DirectErr::Internal(message));
            }
            Err(StepErr::Retry | StepErr::Conflict) => {
                let _ = tx.rollback().await;
                match attempt_decision(AttemptClass::StepConflict, attempt) {
                    AttemptDecision::Retry => {
                        conflict_sleep(attempt).await;
                        continue;
                    }
                    AttemptDecision::Exhausted | AttemptDecision::ReturnApply => {
                        return Err(DirectErr::ConflictExhausted { apply: None });
                    }
                }
            }
        };
        match work.after(&mut tx, &session, &value).await {
            Ok(()) => {}
            Err(AfterErr::Internal(message)) => {
                let _ = tx.rollback().await;
                return Err(DirectErr::Internal(message));
            }
            Err(AfterErr::Retry) => {
                let _ = tx.rollback().await;
                match attempt_decision(AttemptClass::StepConflict, attempt) {
                    AttemptDecision::Retry => {
                        conflict_sleep(attempt).await;
                        continue;
                    }
                    AttemptDecision::Exhausted | AttemptDecision::ReturnApply => {
                        return Err(DirectErr::ConflictExhausted { apply: None });
                    }
                }
            }
        }
        if let Err(err) = tx.commit().await {
            // Same as the import: a failed COMMIT is not retried here.
            return Err(DirectErr::Internal(err.to_string()));
        }
        if !session.changes.is_empty() {
            kick.sequence_soon();
        }
        return Ok(DirectOut { commit_id, value });
    }
}

#[cfg(test)]
mod direct_tests {
    use super::*;

    #[test]
    fn conflict_retries_up_to_eight() {
        for attempt in 1..DIRECT_ATTEMPTS {
            assert_eq!(
                attempt_decision(AttemptClass::ApplyConflict, attempt),
                AttemptDecision::Retry
            );
            assert_eq!(
                attempt_decision(AttemptClass::StepConflict, attempt),
                AttemptDecision::Retry
            );
        }
        assert_eq!(
            attempt_decision(AttemptClass::ApplyConflict, DIRECT_ATTEMPTS),
            AttemptDecision::Exhausted
        );
        assert_eq!(
            attempt_decision(AttemptClass::StepConflict, DIRECT_ATTEMPTS),
            AttemptDecision::Exhausted
        );
        assert_eq!(
            attempt_decision(AttemptClass::Apply, 1),
            AttemptDecision::ReturnApply
        );
        assert_eq!(
            attempt_decision(AttemptClass::Apply, DIRECT_ATTEMPTS),
            AttemptDecision::ReturnApply
        );
        assert_eq!(DIRECT_ATTEMPTS, 8);
    }

    #[test]
    fn literal_sql_rejects_null() {
        assert_eq!(sql_literal("ok").unwrap(), "'ok'");
        assert_eq!(sql_literal("a'b").unwrap(), "'a''b'");
        assert!(sql_literal("a\0b").is_err());
    }
}
