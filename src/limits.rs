#![allow(dead_code)]

use std::time::Duration;

/// Sequence lock: covers only the `INSERT INTO commits` and the `COMMIT` (see
/// `mutate::write_commit_locked`). Validation uses per-tenant locks (`mutate::lock_scope`).
pub const ADVISORY_LOCK_KEY: i64 = 5_8234_9477;

pub const QUERY_LIMIT: Duration = Duration::from_secs(5);
pub const MUTATION_LIMIT: Duration = Duration::from_secs(30);
pub const ACTION_LIMIT: Duration = Duration::from_secs(120);
/// Scene registration at startup (`subscribe::register_scenes`): runs the bundle once, and
/// each declaration is a round trip to the host runtime, which the watchdog clock counts. It is not
/// a per-request budget: with `QUERY_LIMIT`, a busy host (a deploy with two processes
/// starting, a loaded machine) left the engine unable to start. A scene top level that never finishes
/// still fails startup, with `registration: timed out`.
pub const REGISTER_LIMIT: Duration = Duration::from_secs(30);

pub const MAX_ATTEMPTS: u32 = 30;
pub const LIST_CAP: usize = 5000;

pub const SEARCH_LIMIT_DEFAULT: i64 = 20;
pub const VECTOR_LIMIT_DEFAULT: i64 = 10;
pub const INDEX_LIMIT_MAX: i64 = 100;

pub const JOB_POLL: Duration = Duration::from_secs(1);
pub const JOB_RETRY_WAIT_SECS: i64 = 5;
/// Cap on the exponential backoff between retries of a job.
pub const JOB_RETRY_MAX_SECS: i64 = 600;
/// Worker loops that claim jobs at once (`VITRAL_JOB_WORKERS`). A typical job spends most of its
/// time waiting on `fetch` (no CPU or connection). Job mutations go through `job_mutations()`
/// (a low-priority lane) so raising this value adds parallel network waits without taking locks
/// or CPU from client mutations.
pub const JOB_WORKERS: usize = 64;

/// Job mutations (the job's own and the `runMutation` calls from its actions) that run at once
/// (`VITRAL_JOB_MUTATIONS`). Client mutations do not go through here. This way raising `JOB_WORKERS`
/// does not take isolates, connections or CPU away from clients.
pub fn job_mutations() -> usize {
    env_usize("VITRAL_JOB_MUTATIONS", 16).max(1)
}
/// Workers that only run cron slots (`VITRAL_CRON_WORKERS`), separate from `JOB_WORKERS`.
pub const CRON_WORKERS: usize = 1;

/// Connections in the job workers' pool (`VITRAL_JOB_POOL_SIZE`), separate from
/// `DATABASE_POOL_SIZE`. A worker only holds a connection while claiming, while finishing, and during
/// an action's nested mutation; while it waits on `fetch` it holds none.
pub const JOB_POOL_SIZE: usize = 16;

/// Connections for client queries (`VITRAL_QUERY_POOL_SIZE`), separate from
/// `DATABASE_POOL_SIZE` (which is left for mutations).
pub const QUERY_POOL_SIZE: usize = 8;

/// How long a task waits for a pool connection before failing
/// (`VITRAL_DB_ACQUIRE_TIMEOUT_MS`). sqlx defaults to 30 s: with the pool exhausted, a mutation
/// hung for 30 s before returning an error. Better to fail fast and let the client retry.
pub fn acquire_timeout() -> Duration {
    Duration::from_millis(env_usize("VITRAL_DB_ACQUIRE_TIMEOUT_MS", 5_000).max(1) as u64)
}

/// (general workers, cron workers).
pub fn job_workers() -> (usize, usize) {
    (
        env_usize("VITRAL_JOB_WORKERS", JOB_WORKERS),
        env_usize("VITRAL_CRON_WORKERS", CRON_WORKERS),
    )
}
/// `done`/`failed` jobs are deleted after this many days.
pub const JOB_RETENTION_DAYS: usize = 7;

/// The saved steps (`effects`) of a job that is no longer `pending` or `running` are deleted
/// after this many days (`VITRAL_EFFECTS_RETENTION_DAYS`), 2xx included. Without the variable, or at 0,
/// nothing is deleted (as before).
pub fn effects_retention_days() -> Option<u32> {
    std::env::var("VITRAL_EFFECTS_RETENTION_DAYS")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|days| *days > 0)
}

/// How long a mutation `idempotencyKey` lives (`VITRAL_MUTATION_KEY_TTL_HOURS`).
/// 24 h by default and as the maximum: `commits` is pruned at 24 h, and without that row the
/// commit number can no longer be recovered. Read on every call.
pub fn mutation_key_ttl_hours() -> i64 {
    let parsed = std::env::var("VITRAL_MUTATION_KEY_TTL_HOURS")
        .ok()
        .and_then(|value| value.trim().parse::<i64>().ok());
    match parsed {
        Some(hours) if hours > 0 => hours.min(24),
        _ => 24,
    }
}

/// With `VITRAL_EFFECTS_REDACT_SECRETS=1`, the copy of a `fetch` response kept in
/// `effects` has `[redacted]` in credential fields (`access_token`, `client_secret`…) and
/// no `set-cookie`. Off by default.
pub fn effects_redact_secrets() -> bool {
    matches!(
        std::env::var("VITRAL_EFFECTS_REDACT_SECRETS").ok().as_deref().map(str::trim),
        Some("1" | "true" | "on" | "yes")
    )
}
pub const FANOUT_POLL: Duration = Duration::from_secs(5);
/// Subscription groups the fan-out re-runs at once (`VITRAL_FANOUT_CONCURRENCY`). Fan-out uses
/// its own pool (it does not share connections with mutations). Concurrency never exceeds the
/// pool; setting `VITRAL_FANOUT_POOL_SIZE` to 4 also caps concurrency at 4. Count the extra
/// connections per process when sizing `max_connections`.
pub const FANOUT_CONCURRENCY: usize = 16;

/// Fan-out (concurrency, connections). The connections (`VITRAL_FANOUT_POOL_SIZE`) are a
/// pool separate from `DATABASE_POOL_SIZE`: re-runs never take connections from
/// mutations and queries. By default it equals the concurrency; concurrency never exceeds it.
pub fn fanout_limits() -> (usize, usize) {
    let concurrency = env_usize("VITRAL_FANOUT_CONCURRENCY", FANOUT_CONCURRENCY);
    let pool = env_usize("VITRAL_FANOUT_POOL_SIZE", concurrency).clamp(1, 256);
    (concurrency.min(pool), pool)
}

/// Cap on a `POST /files` and on the in-memory read for `GET /files`.
/// A larger body gets a 413. Downloads reuse the same number:
/// what cannot be uploaded is not loaded whole into memory when responding either.
pub const MAX_FILE_BYTES: u64 = 100 * 1024 * 1024;

/// A `pending` row older than this is deleted, and the sweep runs on the same interval.
pub const PENDING_FILE_SECS: i64 = 60 * 60;

/// Every `ctx.fetch` times out after 30 seconds.
pub const FETCH_LIMIT: Duration = Duration::from_secs(30);

/// Maximum body of a `ctx.fetch` response.
/// The text goes into the isolate and, if state is saved, into `effects`.
/// 1 MiB covers an API JSON payload and cuts off an unbounded download.
pub const MAX_FETCH_BODY_BYTES: u64 = 1024 * 1024;

/// Longest a single outbound connection may take to establish. The whole request, redirects and
/// body included, is still bounded by `FETCH_LIMIT`.
pub const FETCH_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum body of an outbound request. Generous (a file upload to a third-party API) but finite.
pub const MAX_FETCH_REQUEST_BYTES: u64 = 10 * 1024 * 1024;

/// Redirects an outbound request follows before failing (the same number browsers use).
pub const MAX_FETCH_REDIRECTS: usize = 20;

/// Maximum size of a response's headers, names and values together.
pub const MAX_FETCH_HEADER_BYTES: usize = 64 * 1024;

/// Maximum body of `POST /api/*`. Anything larger gets a 413, before running.
/// Same number as `ctx.fetch`: the arguments JSON goes into the isolate.
pub const MAX_API_BODY_BYTES: u64 = 1024 * 1024;

/// A `running` job with a `locked_at` more than 300 seconds old counts a failed attempt and goes back
/// to `pending` (or stays `failed` at `JOB_FAIL_AT`): see `jobs::recover_stale`.
pub const JOB_STALE_SECS: i64 = 300;

/// The fourth failure (the original attempt plus three retries) leaves the job `failed`.
pub const JOB_FAIL_AT: i32 = 4;

/// Maximum heap of an isolate. Near the cap the execution is cut off and the isolate is recreated,
/// instead of V8 taking down the process.
pub const ISOLATE_HEAP_MAX_BYTES: usize = 128 * 1024 * 1024;

/// Extra isolate threads (beyond the pool) that may exist at once. Beyond that, the
/// execution is rejected with "server busy" instead of opening threads without bound.
pub const MAX_EXTRA_ISOLATES: usize = 32;

/// How long a call waits for a warm isolate from the pool before opening a cold extra thread
/// (`VITRAL_ISOLATE_WAIT_MS`). Without a wait, a burst opens extra threads until `MAX_EXTRA_ISOLATES`
/// is full and further calls are rejected with "server busy".
pub fn isolate_wait() -> Duration {
    Duration::from_millis(env_usize("VITRAL_ISOLATE_WAIT_MS", 2_000) as u64)
}

/// How long, in total, an execution may wait for an isolate once no more extras can be
/// opened (`VITRAL_ISOLATE_QUEUE_MS`). Backpressure instead of an immediate "server busy".
pub fn isolate_queue() -> Duration {
    Duration::from_millis(env_usize("VITRAL_ISOLATE_QUEUE_MS", 2_500) as u64)
}

/// Job mutations that can always run, even with clients waiting or high CPU
/// (`VITRAL_JOB_MIN`, default 1). A small guaranteed share so the queue does not grow without bound.
pub fn job_min() -> usize {
    env_usize("VITRAL_JOB_MIN", 1)
}

/// Above this CPU (fraction of the cores, `VITRAL_JOB_CPU_HIGH`, in %) jobs drop to one mutation at a time.
pub fn job_cpu_high() -> f64 {
    env_usize("VITRAL_JOB_CPU_HIGH", 80) as f64 / 100.0
}

/// Above this CPU (`VITRAL_JOB_CPU_LOW`, in %) jobs use a quarter of the lane.
pub fn job_cpu_low() -> f64 {
    env_usize("VITRAL_JOB_CPU_LOW", 60) as f64 / 100.0
}

/// Warm scenes per isolate (`VITRAL_WARM_SCENES`), one per tenant. Beyond that, the least
/// recently used one is discarded.
pub fn warm_scenes() -> usize {
    env_usize("VITRAL_WARM_SCENES", 64).max(1)
}

/// Fan-out isolates (`VITRAL_FANOUT_ISOLATES`), separate from `VITRAL_ISOLATES`. Equal to the
/// fan-out concurrency: each group re-run at the same time takes one.
pub fn fanout_isolates() -> usize {
    env_usize("VITRAL_FANOUT_ISOLATES", fanout_limits().0)
}

/// Isolates reserved for action bodies (`VITRAL_ACTION_ISOLATES`), separate from
/// `VITRAL_ISOLATES`. Equal to the job workers (general and cron) by default: each worker runs one action at a time.
/// httpActions share this group; when it is full, the next one opens an extra thread as before.
pub const ACTION_ISOLATES: usize = JOB_WORKERS + CRON_WORKERS;

/// `ACTION_ISOLATES`, but following `VITRAL_JOB_WORKERS` and `VITRAL_CRON_WORKERS` if they change.
pub fn action_isolates_default() -> usize {
    let (workers, cron) = job_workers();
    workers + cron
}

/// An `httpAction` runs with this limit (WebSocket actions keep ACTION_LIMIT).
pub const HTTP_ACTION_LIMIT: Duration = Duration::from_secs(30);

/// Concurrent executions of the same HTTP route. Beyond that it responds 429.
pub const HTTP_ROUTE_CONCURRENCY: usize = 8;

/// Messages queued toward a WebSocket. A client that does not read and exceeds the cap is disconnected.
pub const WS_MAX_QUEUE: usize = 1024;
/// A WebSocket send that takes longer than this marks the client as dead.
pub const WS_SEND_TIMEOUT: Duration = Duration::from_secs(10);
/// Live subscriptions per connection.
pub const WS_MAX_SUBSCRIPTIONS: usize = 256;
/// In-flight mutations per connection.
pub const WS_MAX_INFLIGHT: usize = 16;
/// `authenticate` calls per connection within `WS_AUTH_WINDOW`.
pub const WS_MAX_AUTH: usize = 10;
pub const WS_AUTH_WINDOW: Duration = Duration::from_secs(60);
/// Seconds a freshly opened socket has to pass an `authenticate`
/// (`VITRAL_WS_AUTH_TIMEOUT_SECS`). Otherwise it is closed with 1008 `not authenticated`.
pub const WS_AUTH_TIMEOUT_SECS: u64 = 10;
/// `api_keys.last_used_at` is written at most once per this window and key.
pub const KEY_TOUCH_SECS: i64 = 60;

/// A socket with a server key does not validate it on every message: it caches the result and checks
/// again when a `NOTIFY keys_revoked` arrives or, as a safety net, after this interval.
pub const WS_KEY_RECHECK_SECS: u64 = 30;

/// `vitral import` caps (against a zip bomb): entries, total uncompressed bytes,
/// and bytes of meta.json.
pub const IMPORT_MAX_ENTRIES: usize = 10_000;
pub const IMPORT_MAX_BYTES: usize = 1024 * 1024 * 1024;
pub const IMPORT_META_MAX_BYTES: u64 = 64 * 1024;

/// Reads a number from an environment variable; if it is missing or invalid, uses `default`.
pub fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|v| *v > 0)
        .unwrap_or(default)
}

#[cfg(test)]
mod fanout_tests {
    use super::*;

    #[test]
    fn fanout_defaults_and_overrides() {
        // SAFETY: no other test touches these two variables.
        unsafe {
            std::env::remove_var("VITRAL_FANOUT_CONCURRENCY");
            std::env::remove_var("VITRAL_FANOUT_POOL_SIZE");
        }
        assert_eq!(fanout_limits(), (16, 16));
        unsafe { std::env::set_var("VITRAL_FANOUT_POOL_SIZE", "2") };
        assert_eq!(
            fanout_limits(),
            (2, 2),
            "concurrency never exceeds the fan-out pool"
        );
        unsafe {
            std::env::set_var("VITRAL_FANOUT_CONCURRENCY", "8");
            std::env::set_var("VITRAL_FANOUT_POOL_SIZE", "10");
        }
        assert_eq!(fanout_limits(), (8, 10));
        unsafe {
            std::env::set_var("VITRAL_FANOUT_CONCURRENCY", "0");
            std::env::remove_var("VITRAL_FANOUT_POOL_SIZE");
        }
        assert_eq!(
            fanout_limits(),
            (16, 16),
            "0 is not valid: the default is used"
        );
        unsafe { std::env::remove_var("VITRAL_FANOUT_CONCURRENCY") };
    }
}
