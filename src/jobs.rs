use std::sync::{Arc, OnceLock};

use crate::sequence::Kick;
use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};
use tokio::sync::watch;
use uuid::Uuid;

use crate::actions;
use crate::db::{Mode, Session};
use crate::isolate::{CallFail, Pool};
use crate::limits::{
    JOB_FAIL_AT, JOB_POLL, JOB_RETENTION_DAYS, JOB_RETRY_MAX_SECS, JOB_RETRY_WAIT_SECS,
    JOB_STALE_SECS, MAX_ATTEMPTS, MUTATION_LIMIT,
};
use crate::mutate::{self, StepErr};
use crate::registry::{Kind, Registry, Tier};
use crate::script;

pub const CLAIM_JOB_SQL: &str = "\
SELECT id, name, args, attempts \
FROM jobs \
WHERE status = 'pending' AND run_at <= now() \
ORDER BY run_at \
FOR UPDATE SKIP LOCKED \
LIMIT 1";

/// Cron slots only (key `cron:...`, see `crons::tick`). Uses the partial index `jobs_cron_due`:
/// with thousands of pending jobs, a cron does not wait behind the queue.
pub const CLAIM_CRON_JOB_SQL: &str = "\
SELECT id, name, args, attempts \
FROM jobs \
WHERE status = 'pending' AND run_at <= now() AND idempotency_key LIKE 'cron:%' \
ORDER BY run_at \
FOR UPDATE SKIP LOCKED \
LIMIT 1";

/// Which jobs a worker claims.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lane {
    /// Cron slots only (`VITRAL_CRON_WORKERS`).
    Cron,
    /// A due cron slot first, if there is one; otherwise any job.
    Any,
}

#[derive(Debug, sqlx::FromRow)]
pub struct ClaimedJob {
    pub id: Uuid,
    pub name: String,
    pub args: Value,
    pub attempts: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobTick {
    Empty,
    Ran,
    Failed,
}

pub async fn try_claim(tx: &mut Transaction<'_, Postgres>) -> Result<Option<ClaimedJob>, String> {
    sqlx::query_as::<_, ClaimedJob>(CLAIM_JOB_SQL)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|err| err.to_string())
}

pub async fn try_claim_cron(
    tx: &mut Transaction<'_, Postgres>,
) -> Result<Option<ClaimedJob>, String> {
    sqlx::query_as::<_, ClaimedJob>(CLAIM_CRON_JOB_SQL)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|err| err.to_string())
}

pub async fn claim(
    tx: &mut Transaction<'_, Postgres>,
    lane: Lane,
) -> Result<Option<ClaimedJob>, String> {
    if let Some(claimed) = try_claim_cron(tx).await? {
        return Ok(Some(claimed));
    }
    match lane {
        Lane::Cron => Ok(None),
        Lane::Any => try_claim(tx).await,
    }
}

pub async fn run_once(
    pool: &PgPool,
    isolates: &Pool,
    scenes: &crate::script::Scenes,
    registry: &Arc<std::sync::Mutex<Registry>>,
    kick: &Kick,
) -> Result<JobTick, String> {
    run_once_in(pool, isolates, scenes, registry, kick, Lane::Any).await
}

pub async fn run_once_in(
    pool: &PgPool,
    isolates: &Pool,
    scenes: &crate::script::Scenes,
    registry: &Arc<std::sync::Mutex<Registry>>,
    kick: &Kick,
    lane: Lane,
) -> Result<JobTick, String> {
    recover_stale(pool, &node_actions(registry)).await?;
    let mut tx = pool.begin().await.map_err(|err| err.to_string())?;
    let Some(claimed) = claim(&mut tx, lane).await? else {
        let _ = tx.rollback().await;
        return Ok(JobTick::Empty);
    };
    let (kind, is_route) = {
        let registry = registry
            .lock()
            .map_err(|_| "registry lock poisoned".to_string())?;
        let func = registry.get(&claimed.name);
        (func.map(|func| func.kind), func.is_some_and(|func| func.http))
    };
    // A route (`http:…`) is never scheduled (`db::schedule`, `crons`), but an old `jobs` row (or
    // `crons` row) may name one: it would run as `system`, which the route gate lets through. It fails
    // without retries, even if the route no longer exists.
    if is_route || claimed.name.starts_with("http:") {
        fail_job_final(&mut tx, &claimed, ROUTE_JOB_ERROR).await?;
        tx.commit().await.map_err(|err| err.to_string())?;
        return Ok(JobTick::Failed);
    }
    // The function is gone (a deploy removed or renamed it). The usual bounded retries apply
    // (`JOB_FAIL_AT`, with backoff): in development the next deploy may bring it back.
    if kind.is_none() {
        let message = format!("{MISSING_JOB_FUNCTION}: {}", claimed.name);
        fail_job(&mut tx, &claimed, &message).await?;
        tx.commit().await.map_err(|err| err.to_string())?;
        return Ok(JobTick::Failed);
    }
    if kind != Some(Kind::Action) && kind != Some(Kind::Mutation) {
        fail_job(&mut tx, &claimed, "the job does not run a mutation").await?;
        tx.commit().await.map_err(|err| err.to_string())?;
        return Ok(JobTick::Failed);
    }
    let key: Option<String> = if kind == Some(Kind::Action) {
        let key: Option<String> =
            sqlx::query_scalar("SELECT idempotency_key FROM jobs WHERE id = $1")
                .bind(claimed.id)
                .fetch_one(&mut *tx)
                .await
                .map_err(|err| err.to_string())?;
        if key.is_none() {
            fail_job(&mut tx, &claimed, "an action requires idempotencyKey").await?;
            tx.commit().await.map_err(|err| err.to_string())?;
            return Ok(JobTick::Failed);
        }
        key
    } else {
        None
    };
    // The claim is a short transaction: it moves to running with a token and commits. The
    // handler runs afterwards, without the lock on the job's row.
    let token = format!("{}:{}", worker_id(), Uuid::new_v4());
    sqlx::query(
        "UPDATE jobs SET status = 'running', locked_at = now(), locked_by = $2 WHERE id = $1",
    )
    .bind(claimed.id)
    .bind(&token)
    .execute(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    tx.commit().await.map_err(|err| err.to_string())?;
    let meta = crate::logs::Meta {
        function: &claimed.name,
        kind: if key.is_some() { "action" } else { "mutation" },
        tenant: Some(crate::tenants::tenant_of(&claimed.args, None)),
    };
    let run = async {
        match key {
            Some(key) => {
                finish_action(
                    pool, isolates, scenes, registry, kick, &claimed, &key, &token,
                )
                .await
            }
            None => {
                let started = std::time::Instant::now();
                let out =
                    run_mutation_job(pool, isolates, scenes, registry, kick, &claimed, &token).await;
                crate::metrics::MUTATION_TOTAL.since(started);
                out
            }
        }
    };
    // `ok` means the job finished successfully: one that fails comes back as `Ok(JobTick::Failed)` (its error
    // was already logged as a line in `fail_job`).
    let ok = |out: &Result<JobTick, String>| matches!(out, Ok(JobTick::Ran));
    crate::logs::capture_as(scenes.log_writer(), meta, |err: &String| crate::logs::FailLine::public(err.clone()), ok, run)
        .await
        .0
}

async fn run_mutation_job(
    pool: &PgPool,
    isolates: &Pool,
    scenes: &crate::script::Scenes,
    registry: &Arc<std::sync::Mutex<Registry>>,
    kick: &Kick,
    claimed: &ClaimedJob,
    token: &str,
) -> Result<JobTick, String> {
    // A deploy pauses writes while it reconciles indexes and swaps the code (`Scenes::writes`).
    let _pass = scenes.write_pass().await;
    // The policy the engine validated at load time: the prelude compares it with the scene's and fails if
    // they differ (an `access` that depends on `process.env`). The job does not go through the gate, but it does go through this.
    let check = script::Check {
        expected: registry
            .lock()
            .map_err(|_| "registry lock poisoned".to_string())?
            .get(&claimed.name)
            .and_then(crate::access::expected_policy),
        ..Default::default()
    };
    let log_mark = crate::logs::mark();
    for attempt in 1..=MAX_ATTEMPTS {
        crate::logs::rewind(log_mark);
        // The lane is taken per attempt (not while waiting between conflicts). A mutation does not
        // call another one (`runMutation` is only for actions), so there is no nesting here.
        let _lane = crate::mutate::job_lane().await;
        let mut lazy = crate::exec::LazyTx::new(pool);
        let mut session = Session::new(Mode::Mutation, 0, registry.clone());
        let source = script::build_checked(
            scenes,
            true,
            &claimed.name,
            &claimed.args,
            "mutation",
            0,
            None,
            None,
            &check,
        );
        let driven =
            crate::exec::drive_lazy(isolates, &mut lazy, &mut session, source, MUTATION_LIMIT)
                .await;
        if session.force_retry {
            lazy.rollback().await;
            mutate::conflict_sleep(attempt).await;
            continue;
        }
        // A tenant limit is not a job failure: the job goes back to the queue for later, without
        // spending an attempt (otherwise a storage cap would mark it failed within minutes).
        if session.limited.is_some() && (driven.is_ok() || !session.engine_fault) {
            lazy.rollback().await;
            // Back to the queue without committing anything: its lines belong to a run that never happened.
            crate::logs::rewind(log_mark);
            let limited = session.limited.take().expect("limited");
            return requeue_limited(pool, claimed, token, &limited).await;
        }
        if let Err(fail) = driven {
            lazy.rollback().await;
            return fail_owned(pool, claimed, token, fail.message()).await;
        }
        let scope = session.scope();
        lazy.get().await?;
        let snapshot = lazy.snapshot.clone();
        let validated =
            mutate::validate_timed(lazy.get().await?, &snapshot, &session.reads, &scope).await;
        match validated {
            Ok(locked) => {
                let tx = lazy.get().await?;
                // Marked done in the same transaction as the changes, only if this claim
                // still owns it (recover_stale may have handed it to someone else).
                let done = sqlx::query(
                    "UPDATE jobs SET status = 'done', locked_at = NULL, locked_by = NULL \
                     WHERE id = $1 AND status = 'running' AND locked_by = $2",
                )
                .bind(claimed.id)
                .bind(token)
                .execute(&mut **tx)
                .await
                .map_err(|err| err.to_string())?;
                if done.rows_affected() != 1 {
                    lazy.rollback().await;
                    // Another claim owns it: this run is rolled back and leaves no lines.
                    crate::logs::rewind(log_mark);
                    return Ok(JobTick::Failed);
                }
                // INSERT + COMMIT in one round trip. Nobody waits for a job's number: the
                // background step sets it, and it is requested right away. A failed COMMIT does not leave the job
                // claimed until recover_stale.
                let changed = !session.changes.is_empty();
                let committed = if changed {
                    let insert = match mutate::insert_pending_sql(&session.changes, None) {
                        Ok(sql) => sql,
                        Err(message) => return fail_owned(pool, claimed, token, &message).await,
                    };
                    let sql = format!("{insert}; COMMIT; BEGIN");
                    lazy.commit_with(&sql).await.map(|_| ())
                } else {
                    lazy.commit().await
                };
                crate::metrics::COMMIT_LOCK_HOLD.since(locked);
                if let Err(err) = committed {
                    return fail_owned(pool, claimed, token, &err.to_string()).await;
                }
                if changed {
                    kick.sequence_soon();
                }
                crate::quota::jobs_committed(&session.scheduled);
                return Ok(JobTick::Ran);
            }
            Err(StepErr::Conflict) | Err(StepErr::Retry) => {
                lazy.rollback().await;
                mutate::conflict_sleep(attempt).await;
            }
            Err(StepErr::Internal(message)) => {
                lazy.rollback().await;
                return fail_owned(pool, claimed, token, &message).await;
            }
        }
    }
    fail_owned(pool, claimed, token, "conflict").await
}

/// Puts the job back to pending after `retry_after` (between 1 s and 5 min), without adding an attempt.
async fn requeue_limited(
    pool: &PgPool,
    claimed: &ClaimedJob,
    token: &str,
    limited: &crate::quota::Limited,
) -> Result<JobTick, String> {
    let secs = (limited.retry_after_ms.div_ceil(1000)).clamp(1, 300) as f64;
    sqlx::query(
        "UPDATE jobs SET status = 'pending', locked_at = NULL, locked_by = NULL, \
         run_at = now() + make_interval(secs => $3) \
         WHERE id = $1 AND status = 'running' AND locked_by = $2",
    )
    .bind(claimed.id)
    .bind(token)
    .bind(secs)
    .execute(pool)
    .await
    .map_err(|err| err.to_string())?;
    Ok(JobTick::Ran)
}

/// Fails the job only if this claim still owns it.
async fn fail_owned(
    pool: &PgPool,
    claimed: &ClaimedJob,
    token: &str,
    message: &str,
) -> Result<JobTick, String> {
    let mut tx = pool.begin().await.map_err(|err| err.to_string())?;
    let owned = sqlx::query(
        "SELECT 1 FROM jobs WHERE id = $1 AND status = 'running' AND locked_by = $2 FOR UPDATE",
    )
    .bind(claimed.id)
    .bind(token)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|err| err.to_string())?;
    if owned.is_some() {
        fail_job(&mut tx, claimed, message).await?;
    }
    tx.commit().await.map_err(|err| err.to_string())?;
    Ok(JobTick::Failed)
}

/// What a job that names an `http:` route reports.
const ROUTE_JOB_ERROR: &str = "an http route cannot be scheduled";

/// What a job (or a cron run) says when its function is no longer registered, for example
/// after a deploy removed it. It is retried a bounded number of times, then stays `failed`.
pub const MISSING_JOB_FUNCTION: &str = "function not registered (removed by a deploy or a restart with other scenes)";

async fn fail_job(
    tx: &mut Transaction<'_, Postgres>,
    claimed: &ClaimedJob,
    message: &str,
) -> Result<(), String> {
    fail_job_with(tx, claimed, message, true).await
}

/// Fails the job at once (`failed`), with no retry slots: for what will not improve with another attempt.
async fn fail_job_final(
    tx: &mut Transaction<'_, Postgres>,
    claimed: &ClaimedJob,
    message: &str,
) -> Result<(), String> {
    fail_job_with(tx, claimed, message, false).await
}

async fn fail_job_with(
    tx: &mut Transaction<'_, Postgres>,
    claimed: &ClaimedJob,
    message: &str,
    retry: bool,
) -> Result<(), String> {
    let attempts = claimed.attempts + 1;
    let status = if !retry || attempts >= JOB_FAIL_AT {
        "failed"
    } else {
        "pending"
    };
    let wait = retry_wait_secs(attempts);
    // Neither the log nor `last_error` carries variable values (a `throw process.env.X`).
    let message = crate::envvars::logged(message);
    let message = message.as_str();
    crate::logs::note(crate::logs::Level::Error, &format!("Uncaught Error: {message}"));
    eprintln!(
        "job {} ({}) failed, attempt {attempts}: {message:?} → {status}",
        claimed.id, claimed.name
    );
    let cron: Option<bool> = sqlx::query_scalar(
        "UPDATE jobs SET status = $1, attempts = $2, last_error = $3, \
         run_at = now() + make_interval(secs => $5), locked_at = NULL, locked_by = NULL \
         WHERE id = $4 RETURNING coalesce(idempotency_key LIKE 'cron:%', false)",
    )
    .bind(status)
    .bind(attempts)
    .bind(message)
    .bind(claimed.id)
    .bind(wait as f64)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|err| err.to_string())?;
    // Counters for the alerts (`job_failed`, `cron_failed`). They are counted before the COMMIT: if
    // that COMMIT fails, the job comes back through `recover_stale` and may count again (overcounting, never missing one).
    use crate::metrics::{Counter, bump};
    bump(Counter::JobAttemptFailed, 1);
    if status == "failed" {
        bump(Counter::JobFailed, 1);
        if cron == Some(true) {
            bump(Counter::CronFailed, 1);
        }
    }
    Ok(())
}

/// Exponential backoff: 5 s, 10 s, 20 s… capped at 10 minutes.
pub fn retry_wait_secs(attempts: i32) -> i64 {
    let exp = attempts.clamp(1, 20) - 1;
    (JOB_RETRY_WAIT_SECS << exp).min(JOB_RETRY_MAX_SECS)
}

/// Deletes `done` and `failed` jobs older than the retention.
pub async fn cleanup(pool: &PgPool) -> Result<u64, String> {
    let days = crate::limits::env_usize("VITRAL_JOB_RETENTION_DAYS", JOB_RETENTION_DAYS) as f64;
    sqlx::query(
        "DELETE FROM jobs WHERE status IN ('done', 'failed') \
         AND run_at < now() - make_interval(days => $1::int)",
    )
    .bind(days as i32)
    .execute(pool)
    .await
    .map(|done| done.rows_affected())
    .map_err(|err| err.to_string())
}

fn worker_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| format!("w-{}-{}", std::process::id(), Uuid::new_v4()))
}

/// `last_error` of a job that was recovered while claimed and unfinished.
pub const STALE_ERROR: &str = "the job was left running (process crashed or hung)";

/// A `running` job with a `locked_at` more than `JOB_STALE_SECS` old counts as a failed
/// attempt: it goes back to `pending` or, if it already reached `JOB_FAIL_AT`, stays `failed`. Without counting it, a
/// job that crashes the process was retried forever. Two workers running it at once do not
/// count twice: the second `UPDATE` waits for the row and no longer sees it `running`.
///
/// A Node action (`node_once`) runs once: it may have done its external work before the crash,
/// so it is marked `failed` instead of being queued again.
async fn recover_stale(pool: &PgPool, node_once: &[String]) -> Result<(), String> {
    let sql = format!(
        "UPDATE jobs SET attempts = attempts + 1, \
             status = CASE WHEN attempts + 1 >= $1 OR name = ANY($3) THEN 'failed' ELSE 'pending' END, \
             last_error = $2, locked_at = NULL, locked_by = NULL \
         WHERE status = 'running' AND locked_at < now() - interval '{JOB_STALE_SECS} seconds' \
         RETURNING id, name, attempts, status, coalesce(idempotency_key LIKE 'cron:%', false)"
    );
    let recovered: Vec<(Uuid, String, i32, String, bool)> = sqlx::query_as(&sql)
        .bind(JOB_FAIL_AT)
        .bind(STALE_ERROR)
        .bind(node_once)
        .fetch_all(pool)
        .await
        .map_err(|err| err.to_string())?;
    use crate::metrics::{Counter, bump};
    for (id, name, attempts, status, cron) in recovered {
        eprintln!("job {id} ({name}) was left running, attempt {attempts} → {status}");
        bump(Counter::JobAttemptFailed, 1);
        if status == "failed" {
            bump(Counter::JobFailed, 1);
            if cron {
                bump(Counter::CronFailed, 1);
            }
        }
    }
    Ok(())
}

/// Names of the registered Node actions. A job that runs one is never retried (`finish_action`).
fn node_actions(registry: &Arc<std::sync::Mutex<Registry>>) -> Vec<String> {
    registry
        .lock()
        .map(|registry| {
            registry
                .funcs()
                .filter(|(_, func)| func.tier == Tier::Node)
                .map(|(name, _)| name.clone())
                .collect()
        })
        .unwrap_or_default()
}

#[allow(clippy::too_many_arguments)]
async fn finish_action(
    pool: &PgPool,
    isolates: &Pool,
    scenes: &crate::script::Scenes,
    registry: &Arc<std::sync::Mutex<Registry>>,
    kick: &Kick,
    claimed: &ClaimedJob,
    idempotency_key: &str,
    token: &str,
) -> Result<JobTick, String> {
    let owner = actions::Owner {
        job_id: claimed.id,
        token,
    };
    let is_node = node_actions(registry).contains(&claimed.name);
    match actions::dispatch(
        pool,
        isolates,
        scenes,
        registry,
        kick,
        &claimed.name,
        &claimed.args,
        claimed.attempts,
        idempotency_key,
        Some(owner),
        None,
    )
    .await
    .map_err(CallFail::into_message)
    {
        Ok(_) => {
            // If `recover_stale` already handed it to another run, this one does not mark it.
            sqlx::query(
                "UPDATE jobs SET status = 'done', locked_at = NULL, locked_by = NULL \
                 WHERE id = $1 AND status = 'running' AND locked_by = $2",
            )
            .bind(claimed.id)
            .bind(token)
            .execute(pool)
            .await
            .map_err(|err| err.to_string())?;
            Ok(JobTick::Ran)
        }
        Err(message) => {
            let mut tx = pool.begin().await.map_err(|err| err.to_string())?;
            let owned = sqlx::query(
                "SELECT 1 FROM jobs WHERE id = $1 AND status = 'running' AND locked_by = $2 \
                 FOR UPDATE",
            )
            .bind(claimed.id)
            .bind(token)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|err| err.to_string())?;
            if owned.is_none() {
                // Another run owns it: nothing is deleted and its state is not overwritten.
                let _ = tx.rollback().await;
                return Ok(JobTick::Failed);
            }
            // Same transaction: the final 429/5xx is forgotten only if the job goes back to pending.
            actions::forget_retriable(&mut tx, idempotency_key).await?;
            if is_node {
                // A Node action ran with no journal (`actions::dispatch`): another attempt would
                // repeat whatever it already did outside the engine.
                fail_job_final(&mut tx, claimed, &message).await?;
            } else {
                fail_job(&mut tx, claimed, &message).await?;
            }
            tx.commit().await.map_err(|err| err.to_string())?;
            Ok(JobTick::Failed)
        }
    }
}

pub fn spawn(
    pool: PgPool,
    isolates: Arc<Pool>,
    scenes: Arc<crate::script::Scenes>,
    registry: Arc<std::sync::Mutex<Registry>>,
    kick: Arc<Kick>,
    cancel: watch::Sender<bool>,
) {
    // Cron slots are enqueued in their own loop: worker 0 used to do it between one job and
    // the next, and a slow job (an action waiting on `fetch`) delayed every cron.
    {
        let (pool, cancel) = (pool.clone(), cancel.clone());
        tokio::spawn(crate::cpu::track(crate::cpu::Area::TaskCron, async move {
            let mut rx = cancel.subscribe();
            // None = has not cleaned up yet (subtracting from Instant can panic with little uptime).
            let mut last_cleanup: Option<std::time::Instant> = None;
            loop {
                if *cancel.borrow() {
                    break;
                }
                if let Err(err) = crate::crons::tick(&pool).await {
                    crate::metrics::bump(crate::metrics::Counter::CronTickErrors, 1);
                    eprintln!("crons: {err}");
                }
                if last_cleanup.is_none_or(|t| t.elapsed() >= JOB_CLEANUP_EVERY) {
                    last_cleanup = Some(std::time::Instant::now());
                    if let Err(err) = cleanup(&pool).await {
                        eprintln!("job cleanup: {err}");
                    }
                    if let Some(days) = crate::limits::effects_retention_days()
                        && let Err(err) = crate::actions::expire_effects(&pool, days).await
                    {
                        eprintln!("effects retention: {err}");
                    }
                }
                tokio::select! {
                    changed = rx.changed() => {
                        if changed.is_err() || *rx.borrow() {
                            break;
                        }
                    }
                    _ = tokio::time::sleep(JOB_POLL) => {}
                }
            }
        }));
    }
    // Several loops claim with SKIP LOCKED: a slow job does not hold back the rest. The cron ones only
    // take cron slots, so there is always someone to run them even if the general queue falls behind;
    // the general ones also take a due cron slot first.
    let (workers, cron_workers) = crate::limits::job_workers();
    let lanes = (0..cron_workers)
        .map(|_| Lane::Cron)
        .chain((0..workers).map(|_| Lane::Any));
    for (n, lane) in lanes.enumerate() {
        let (pool, isolates, scenes, registry, kick, cancel) = (
            pool.clone(),
            isolates.clone(),
            scenes.clone(),
            registry.clone(),
            kick.clone(),
            cancel.clone(),
        );
        tokio::spawn(crate::cpu::track(crate::cpu::Area::TaskJobs, async move {
            let mut rx = cancel.subscribe();
            loop {
                if *cancel.borrow() {
                    break;
                }
                let tick = crate::metrics::scope(
                    crate::metrics::Path::Job,
                    run_once_in(&pool, &isolates, &scenes, &registry, &kick, lane),
                )
                .await;
                if let Err(err) = &tick {
                    eprintln!("job worker {n}: {}", crate::envvars::logged(&err.to_string()));
                }
                if matches!(tick, Ok(JobTick::Empty) | Err(_)) {
                    tokio::select! {
                        changed = rx.changed() => {
                            if changed.is_err() || *rx.borrow() {
                                break;
                            }
                        }
                        _ = tokio::time::sleep(JOB_POLL) => {}
                    }
                }
            }
        }));
    }
}

const JOB_CLEANUP_EVERY: std::time::Duration = std::time::Duration::from_secs(3600);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::Func;

    fn action(tier: Tier) -> Func {
        Func {
            kind: Kind::Action,
            args: Default::default(),
            returns: None,
            internal: false,
            http: false,
            access: None,
            tier,
        }
    }

    #[test]
    fn only_node_actions_run_once() {
        let mut registry = Registry::default();
        registry.insert("strict".into(), action(Tier::Strict));
        registry.insert("node".into(), action(Tier::Node));
        let registry = Arc::new(std::sync::Mutex::new(registry));
        // `finish_action` makes a failure of these final, and `recover_stale` fails them instead
        // of queueing them again.
        assert_eq!(node_actions(&registry), vec!["node".to_string()]);
    }
}
