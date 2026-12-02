use std::sync::Arc;

use serde_json::Value;
use sqlx::PgPool;

use crate::anno::Read;
use crate::db::{Mode, Session};
use crate::exec;
use crate::isolate::{CallFail, Pool};
use crate::limits::QUERY_LIMIT;
use crate::mutate;
use crate::registry::{self, Kind, Registry};
use crate::script;

pub struct QueryOut {
    pub commit: i64,
    pub result: Value,
    pub reads: Vec<Read>,
    /// The handler read `ctx.auth`: the result belongs to that identity only.
    pub identity_used: bool,
    /// `logLines` for the client (empty unless `VITRAL_CLIENT_LOG_LINES=1`; see `logs.rs`).
    pub logs: Vec<String>,
}

/// A query called by a client (HTTP API, WebSocket query, subscription and its re-runs): an
/// `internalQuery` is not registered for it (see `run_keyed`).
pub async fn run(
    pool: &PgPool,
    isolates: &Pool,
    scenes: &crate::script::Scenes,
    registry: &Arc<std::sync::Mutex<Registry>>,
    name: &str,
    args: &Value,
    identity: Option<&Value>,
) -> Result<QueryOut, CallFail> {
    run_keyed(pool, isolates, scenes, registry, name, args, identity, None, true).await
}

/// `run` with the caller's warm scene key (see `script::build_keyed`).
///
/// `client`: the call comes from outside. An internal function then fails like an unregistered
/// one. It is checked here, under the same registry lock as the kind and the args, because a
/// deploy can make a public query internal while a client is subscribed: the re-run after the
/// deploy must not deliver its result. Every caller today is a client; an engine-side caller of
/// an `internalQuery` would pass `false`.
#[allow(clippy::too_many_arguments)]
pub async fn run_keyed(
    pool: &PgPool,
    isolates: &Pool,
    scenes: &crate::script::Scenes,
    registry: &Arc<std::sync::Mutex<Registry>>,
    name: &str,
    args: &Value,
    identity: Option<&Value>,
    warm: Option<String>,
    client: bool,
) -> Result<QueryOut, CallFail> {
    let check = {
        let registry = registry
            .lock()
            .map_err(|_| CallFail::internal("registry lock poisoned"))?;
        let func = registry
            .get(name)
            .ok_or_else(|| CallFail::not_registered(name))?;
        if client && func.internal {
            return Err(CallFail::not_registered(name));
        }
        if func.kind != Kind::Query {
            return Err(CallFail::caller("is not a query"));
        }
        registry::validate_args(&func.args, args).map_err(CallFail::caller)?;
        script::Check {
            expected: crate::access::expected_policy(func),
            ..Default::default()
        }
    };
    let mut unnumbered = 0u32;
    let mut attempt = 0u32;
    while attempt < 5 {
        attempt += 1;
        match run_once(pool, isolates, scenes, registry, name, args, identity, warm.clone(), &check).await {
            // Both rereads are requested by `run_once` through their variant: a scene that throws
            // the same text is its own error and is not retried.
            Err(CallFail::Reread) if attempt < 5 => {
                mutate::conflict_sleep(attempt).await;
                continue;
            }
            // The snapshot saw an unnumbered commit from these tenants and could not be tagged:
            // another in-scope commit, which the snapshot did not see, got a lower number. Number
            // them and read again.
            Err(CallFail::Unnumbered) if unnumbered < UNNUMBERED_MAX => {
                unnumbered += 1;
                attempt -= 1;
                crate::metrics::bump(crate::metrics::Counter::QueryRereadUnnumbered, 1);
                crate::metrics::bump(crate::metrics::Counter::QueryPassNow, 1);
                if let Err(err) = crate::sequence::pass_now(pool).await {
                    return Err(CallFail::internal(err));
                }
                continue;
            }
            other => return other,
        }
    }
    Err(CallFail::Reread)
}

/// Rereads for that reason before giving up (each one runs a sequencing pass first).
const UNNUMBERED_MAX: u32 = 50;

#[allow(clippy::too_many_arguments)]
async fn run_once(
    pool: &PgPool,
    isolates: &Pool,
    scenes: &crate::script::Scenes,
    registry: &Arc<std::sync::Mutex<Registry>>,
    name: &str,
    args: &Value,
    identity: Option<&Value>,
    warm: Option<String>,
    check: &script::Check,
) -> Result<QueryOut, CallFail> {
    // Isolate first, connection second: waiting for an isolate does not hold a connection.
    let source = script::build_checked(scenes, true, name, args, "query", 0, identity, warm, check);
    let running = crate::isolate::start_in(isolates, source, QUERY_LIMIT).await?;
    let acquire = std::time::Instant::now();
    let begun = pool
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await;
    crate::metrics::DB_ACQUIRE.since(acquire);
    if matches!(begun, Err(sqlx::Error::PoolTimedOut)) {
        crate::metrics::bump(crate::metrics::Counter::DbAcquireTimeout, 1);
    }
    let mut tx = begun.map_err(|err| CallFail::internal(err.to_string()))?;
    let mut session = Session::new(Mode::Query, 0, registry.clone());
    let driven = exec::drive_running(running, &mut tx, &mut session).await;
    if session.force_retry {
        let _ = tx.rollback().await;
        return Err(CallFail::Reread);
    }
    let result = match driven {
        Ok(result) => result,
        Err(err) => {
            let _ = tx.rollback().await;
            return Err(err.as_engine(session.engine_fault));
        }
    };
    // Tag = highest `num` visible in the snapshot. If the snapshot sees still-unnumbered commits
    // from the tenants read (or from any tenant, if the read cannot be attributed), their ack will
    // carry a higher number: number them and use the highest of those as the tag.
    let tenants: Option<Vec<String>> = match session.scope() {
        crate::anno::Scope::All => None,
        crate::anno::Scope::Tenants(tenants) => Some(tenants),
    };
    let tagged: Result<(i64, Vec<i64>), sqlx::Error> = sqlx::query_as(
        "SELECT (SELECT coalesce(max(num), 0)::bigint FROM commits), \
                ARRAY(SELECT id FROM commits WHERE num IS NULL \
                      AND ($1::text[] IS NULL OR wide OR tenants && $1::text[]))",
    )
    .bind(&tenants)
    .fetch_one(&mut *tx)
    .await;
    let (visible, unnumbered) = match tagged {
        Ok(tagged) => tagged,
        Err(err) => {
            let _ = tx.rollback().await;
            return Err(CallFail::internal(err.to_string()));
        }
    };
    tx.commit()
        .await
        .map_err(|err| CallFail::internal(err.to_string()))?;
    let commit = if unnumbered.is_empty() {
        visible
    } else {
        crate::metrics::bump(crate::metrics::Counter::QuerySawUnnumbered, 1);
        crate::metrics::bump(crate::metrics::Counter::QueryPassNow, 1);
        crate::sequence::pass_now(pool)
            .await
            .map_err(CallFail::internal)?;
        // The tag covers every `num` up to it: it is invalid if some in-scope commit the snapshot
        // did not see got a lower number (the subscription would continue from there and skip it).
        let settled: Result<(Option<i64>, bool), sqlx::Error> = sqlx::query_as(
            "WITH seen AS (SELECT max(num) AS tag, count(num) = cardinality($1::bigint[]) AS done \
                           FROM commits WHERE id = ANY($1::bigint[])) \
             SELECT tag, done AND NOT EXISTS (SELECT 1 FROM commits \
                     WHERE num > $2 AND num <= tag AND NOT id = ANY($1::bigint[]) \
                     AND ($3::text[] IS NULL OR wide OR tenants && $3::text[])) \
             FROM seen",
        )
        .bind(&unnumbered)
        .bind(visible)
        .bind(&tenants)
        .fetch_one(pool)
        .await;
        match settled {
            Ok((Some(tag), true)) => tag,
            Ok(_) => return Err(CallFail::Unnumbered),
            Err(err) => return Err(CallFail::internal(err.to_string())),
        }
    };
    Ok(QueryOut {
        commit,
        result,
        reads: session.reads,
        identity_used: session.identity_used,
        logs: Vec::new(),
    })
}

/// Only the gate of a public mutation or action, without its handler and with the current identity:
/// the check an idempotent replay runs before returning the stored result
/// (`Engine::prepare_idempotency`) and the one a client's action call runs before the action
/// (`Engine::action_logged`). It uses the same prelude and the same `members` read as a
/// normal call, in a read-only transaction that is always rolled back: it leaves no recorded
/// reads, no commit tag and no writes (the ctx is a query's even though the function is a
/// mutation). The arguments were already validated by `mutate::ensure_mutation`. A scene error
/// (the gate rejects) arrives as `Caller`, just like in a normal call.
pub async fn gate_check(
    pool: &PgPool,
    isolates: &Pool,
    scenes: &crate::script::Scenes,
    registry: &Arc<std::sync::Mutex<Registry>>,
    name: &str,
    args: &Value,
    identity: Option<&Value>,
) -> Result<(), CallFail> {
    let func = registry
        .lock()
        .map_err(|_| CallFail::internal("registry lock poisoned"))?
        .get(name)
        .cloned()
        .ok_or_else(|| CallFail::not_registered(name))?;
    gate_check_func(
        pool, isolates, scenes, registry, &func, name, args, identity,
    )
    .await
}

/// `gate_check` for a function the caller already read from the registry (`Engine::action_logged`
/// gates and runs the same entry).
pub async fn gate_check_func(
    pool: &PgPool,
    isolates: &Pool,
    scenes: &crate::script::Scenes,
    registry: &Arc<std::sync::Mutex<Registry>>,
    func: &registry::Func,
    name: &str,
    args: &Value,
    identity: Option<&Value>,
) -> Result<(), CallFail> {
    // A Node action has no handler in the scene to take its policy from.
    let policy = (func.tier == registry::Tier::Node)
        .then(|| crate::access::standalone_policy(func))
        .flatten();
    let check = script::Check {
        expected: crate::access::expected_policy(func),
        gate_only: true,
        policy,
    };
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        // Isolate before connection, as in `run_once`.
        let source = script::build_checked(scenes, true, name, args, "query", 0, identity, None, &check);
        let running = crate::isolate::start_in(isolates, source, QUERY_LIMIT).await?;
        let mut tx = pool
            .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .await
            .map_err(|err| CallFail::internal(err.to_string()))?;
        let mut session = Session::new(Mode::Query, 0, registry.clone());
        let driven = exec::drive_running(running, &mut tx, &mut session).await;
        let _ = tx.rollback().await;
        if session.force_retry && attempt < 5 {
            mutate::conflict_sleep(attempt).await;
            continue;
        }
        return match driven {
            Ok(_) => Ok(()),
            Err(err) => Err(err.as_engine(session.engine_fault)),
        };
    }
}
