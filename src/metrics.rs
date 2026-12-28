//! Engine metrics: where time goes (connection, isolate, commit lock) and how
//! long a commit takes to reach each subscriber.
//!
//! Fixed-bucket histograms with atomics: recording costs a few instructions and
//! never blocks. `GET /metrics` returns them as JSON (see `server.rs`).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// Upper bounds of the buckets, in microseconds. The last bucket is "more than that".
const BOUNDS_US: [u64; 16] = [
    100, 500, 1_000, 2_000, 5_000, 10_000, 25_000, 50_000, 100_000, 250_000, 500_000, 1_000_000,
    2_500_000, 5_000_000, 10_000_000, 30_000_000,
];

/// Buckets of a `Hist` (the bounds plus the "more than that" one).
pub const BUCKETS: usize = BOUNDS_US.len() + 1;

/// Quantile (in ms) of some per-bucket counts: the upper bound of the bucket it falls in. The last
/// bucket (more than 30 s) counts as 60 s. `None` with no samples.
pub fn quantile_of(counts: &[u64; BUCKETS], q: f64) -> Option<f64> {
    let total: u64 = counts.iter().sum();
    if total == 0 {
        return None;
    }
    let target = ((total as f64) * q).ceil().max(1.0) as u64;
    let mut seen = 0;
    for (i, c) in counts.iter().enumerate() {
        seen += c;
        if seen >= target {
            return Some(BOUNDS_US.get(i).copied().unwrap_or(60_000_000) as f64 / 1000.0);
        }
    }
    Some(60_000.0)
}

pub struct Hist {
    buckets: [AtomicU64; BOUNDS_US.len() + 1],
    count: AtomicU64,
    sum_us: AtomicU64,
    max_us: AtomicU64,
}

impl Hist {
    const fn new() -> Self {
        Self {
            buckets: [const { AtomicU64::new(0) }; BOUNDS_US.len() + 1],
            count: AtomicU64::new(0),
            sum_us: AtomicU64::new(0),
            max_us: AtomicU64::new(0),
        }
    }

    pub fn record(&self, elapsed: Duration) {
        let us = elapsed.as_micros().min(u64::MAX as u128) as u64;
        let slot = BOUNDS_US
            .iter()
            .position(|b| us <= *b)
            .unwrap_or(BOUNDS_US.len());
        self.buckets[slot].fetch_add(1, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
        self.sum_us.fetch_add(us, Ordering::Relaxed);
        self.max_us.fetch_max(us, Ordering::Relaxed);
    }

    pub fn since(&self, start: Instant) {
        self.record(start.elapsed());
    }

    /// Per-bucket counts (for quantiles over a window: `alerts.rs` subtracts two snapshots).
    pub fn counts(&self) -> [u64; BUCKETS] {
        std::array::from_fn(|i| self.buckets[i].load(Ordering::Relaxed))
    }

    fn reset(&self) {
        for b in &self.buckets {
            b.store(0, Ordering::Relaxed);
        }
        self.count.store(0, Ordering::Relaxed);
        self.sum_us.store(0, Ordering::Relaxed);
        self.max_us.store(0, Ordering::Relaxed);
    }

    /// Approximate quantile: the upper bound of the bucket it falls in (in ms).
    fn quantile_ms(&self, counts: &[u64], total: u64, q: f64) -> f64 {
        if total == 0 {
            return 0.0;
        }
        let target = ((total as f64) * q).ceil().max(1.0) as u64;
        let mut seen = 0;
        for (i, c) in counts.iter().enumerate() {
            seen += c;
            if seen >= target {
                let bound = BOUNDS_US
                    .get(i)
                    .copied()
                    .unwrap_or_else(|| self.max_us.load(Ordering::Relaxed));
                return bound as f64 / 1000.0;
            }
        }
        self.max_us.load(Ordering::Relaxed) as f64 / 1000.0
    }

    pub fn snapshot(&self) -> Value {
        let counts: Vec<u64> = self
            .buckets
            .iter()
            .map(|b| b.load(Ordering::Relaxed))
            .collect();
        let total: u64 = counts.iter().sum();
        let sum = self.sum_us.load(Ordering::Relaxed);
        json!({
            "count": total,
            "mean_ms": if total == 0 { 0.0 } else { sum as f64 / total as f64 / 1000.0 },
            "p50_ms": self.quantile_ms(&counts, total, 0.50),
            "p90_ms": self.quantile_ms(&counts, total, 0.90),
            "p99_ms": self.quantile_ms(&counts, total, 0.99),
            "max_ms": self.max_us.load(Ordering::Relaxed) as f64 / 1000.0,
            "sum_ms": sum as f64 / 1000.0,
            "bounds_us": BOUNDS_US,
            "buckets": counts,
        })
    }
}

/// Who does the work. Set with `scope` on the task and read when recording. It does not cross
/// `tokio::spawn`: only the job loop and the fanout tasks set it; everything else counts as client.
/// An isolate's database operations run on the task that drives it, so they inherit the path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Path {
    /// Client requests (WS, HTTP), and bringing a new subscription up to date.
    Client = 0,
    /// Fanout re-runs.
    Fanout = 1,
    /// Job and cron workers.
    Job = 2,
}

const PATHS: [(&str, Path); 3] = [
    ("client", Path::Client),
    ("fanout", Path::Fanout),
    ("job", Path::Job),
];

tokio::task_local! {
    static PATH: Path;
}

/// Runs `fut` tagged as `path`.
pub async fn scope<F: std::future::Future>(path: Path, fut: F) -> F::Output {
    PATH.scope(path, fut).await
}

pub fn path() -> Path {
    PATH.try_with(|p| *p).unwrap_or(Path::Client)
}

pub struct ByPath([Hist; 3]);

impl ByPath {
    const fn new() -> Self {
        Self([Hist::new(), Hist::new(), Hist::new()])
    }
    pub fn get(&self, path: Path) -> &Hist {
        &self.0[path as usize]
    }
    /// Records on the current task's path.
    pub fn since(&self, start: Instant) {
        self.get(path()).since(start);
    }
    fn snapshot(&self) -> Value {
        Value::Object(
            PATHS
                .iter()
                .map(|(n, p)| (n.to_string(), self.get(*p).snapshot()))
                .collect(),
        )
    }
    fn reset(&self) {
        self.0.iter().for_each(Hist::reset);
    }
}

/// What each one covers (quantiles are the bucket's upper bound, so they can exceed `max_ms`):
///
/// Wait for a pool connection plus the `BEGIN` (`begin`), even if it fails.
pub static DB_ACQUIRE: ByPath = ByPath::new();
/// From requesting an isolate until its thread starts running (queue + cold isolate).
pub static ISOLATE_WAIT: ByPath = ByPath::new();
/// Wait for the commit's scope and tenant locks (`anno::Scope`): the whole round trip
/// (with no waiting, one RTT to the database).
pub static COMMIT_LOCK_WAIT: ByPath = ByPath::new();
/// From holding the lock until the transaction commits (the lock is released there); on a
/// conflict, until validation detects it (the rollback follows right away).
pub static COMMIT_LOCK_HOLD: ByPath = ByPath::new();
/// With the sequencer (#38): from a mutation committing to it having its `num` (`Kick::settle`).
pub static SETTLE_WAIT: ByPath = ByPath::new();
/// Duration of a sequence step (`sequence::pass`): lock, number UPDATE, NOTIFY, COMMIT.
pub static SEQ_PASS: ByPath = ByPath::new();
/// Breakdown of a sequence step. `acquire`: take a connection from the pool. On the server,
/// using `clock_timestamp()` marks against the start of the query: `lock_wait` (BEGIN + wait for
/// the lock), `update` (assign numbers), `notify`. `commit` and `hold` mix clocks (client minus
/// server), so they also include the inbound trip: `commit` = inbound + COMMIT + return after
/// NOTIFY; `hold` = inbound + from the lock to the response (an upper bound on the lock, which is
/// released at COMMIT). `turn_wait`: time the process waits for its turn (`Kick::pass`) before its step.
pub static SEQ_ACQUIRE: Hist = Hist::new();
pub static SEQ_LOCK_WAIT: Hist = Hist::new();
pub static SEQ_UPDATE: Hist = Hist::new();
pub static SEQ_NOTIFY: Hist = Hist::new();
pub static SEQ_COMMIT: Hist = Hist::new();
pub static SEQ_HOLD: Hist = Hist::new();
pub static SETTLE_TURN: Hist = Hist::new();
const SEQ_PARTS: [(&str, &Hist); 7] = [
    ("acquire", &SEQ_ACQUIRE),
    ("lock_wait", &SEQ_LOCK_WAIT),
    ("update", &SEQ_UPDATE),
    ("notify", &SEQ_NOTIFY),
    ("commit", &SEQ_COMMIT),
    ("hold", &SEQ_HOLD),
    ("turn_wait", &SETTLE_TURN),
];
/// How long a mutation holds the connection: from opening the transaction to commit or rollback.
pub static TX_HOLD: ByPath = ByPath::new();
/// Inside the isolate thread: running the script (scene + handler, ops included).
pub static ISOLATE_EXEC: ByPath = ByPath::new();
/// Inside the isolate thread: cleaning globalThis after each run.
pub static ISOLATE_RESET: Hist = Hist::new();
/// A job mutation's wait for its lane (`mutate::job_lane`).
pub static JOB_LANE_WAIT: Hist = Hist::new();
/// Creating a new isolate (runtime + prelude).
pub static ISOLATE_NEW: Hist = Hist::new();
/// A whole mutation, including retries and the waits between them (clients and jobs).
pub static MUTATION_TOTAL: ByPath = ByPath::new();
/// Commit -> delivery to the subscriber: one sample per delivery, from the first commit that made it
/// dirty and had not been delivered yet (the oldest of the coalesced ones, the worst case).
pub static DELIVERY: Hist = Hist::new();
/// One fanout round.
pub static DRAIN: Hist = Hist::new();
/// External-writes reconcile lag: from an external commit being written to the derived tables of
/// its documents being up to date (the reconcile batch that covers it has committed).
pub static EXT_RECONCILE_LAG: Hist = Hist::new();

const N_COUNTERS: usize = 60;
static COUNTERS: [AtomicU64; N_COUNTERS] = [const { AtomicU64::new(0) }; N_COUNTERS];
pub enum Counter {
    /// Extra isolates created because the pool was full.
    IsolateOverflow = 0,
    /// Mutation retries due to conflicts.
    MutationRetry = 1,
    /// Fanout rounds.
    Drains = 2,
    /// Commits read by the fanout.
    DrainCommits = 3,
    /// Groups re-run by the fanout.
    DrainGroups = 4,
    /// Fanout deliveries to subscribers.
    Deliveries = 5,
    /// Validations with a per-tenant lock.
    ScopeTenant = 6,
    /// Validations that could not be attributed to tenants (exclusive scope lock).
    ScopeAll = 7,
    /// "server busy" errors for clients and jobs: pool full after waiting and extras at the cap.
    BusyIsolate = 8,
    /// Errors from timing out while waiting for a database pool connection.
    DbAcquireTimeout = 9,
    /// Mutations that ran out of conflict retries.
    ConflictExhausted = 10,
    /// Fanout re-runs that did not get an isolate for their group within 30 s.
    BusyFanout = 11,
    /// Calls that reused the isolate's warm scene.
    WarmHit = 12,
    /// Calls that evaluated the scene (new isolate, new code, or discarded scene).
    WarmMiss = 13,
    /// Warm scenes discarded because the call touched globalThis.
    WarmDropped = 14,
    /// Fanout re-runs (one per group run).
    FanoutReruns = 15,
    /// Subscriptions served by another one's re-run (same arguments, no `ctx.auth`).
    FanoutShared = 16,
    /// Shared groups that read ctx.auth or failed and are re-run one by one.
    FanoutSplit = 17,
    /// Query snapshots that saw relevant commits that were not numbered yet.
    QuerySawUnnumbered = 18,
    /// Sequence steps run from a query's path (`sequence::pass_now`).
    QueryPassNow = 19,
    /// Queries read again because the label could not be pinned (`CallFail::Unnumbered`).
    QueryRereadUnnumbered = 20,
    /// Committed sequence steps (all paths).
    SeqPasses = 21,
    /// Commits numbered by those steps.
    SeqPassRows = 22,
    /// Client calls (query, mutation, new subscription, httpAction).
    ClientCalls = 23,
    /// Those above that failed because of the engine (not the caller): "internal error", "server busy".
    ClientErrors = 24,
    /// Failed job attempts (the job goes back to `pending` or stays in `failed`).
    JobAttemptFailed = 25,
    /// Jobs that ran out of attempts and ended up in `failed`.
    JobFailed = 26,
    /// Of those, cron runs.
    CronFailed = 27,
    /// Cron loop rounds that failed (could not enqueue runs).
    CronTickErrors = 28,
    /// Calls rejected by a tenant limit (`quota.rs`).
    LimitRejected = 29,
    /// Job `fetch` calls that waited for their token instead of failing.
    LimitWaited = 30,
    /// Times `process.env` changed and was installed without a restart (`envvars.rs`).
    EnvReloads = 31,
    /// `console.*` lines queued for `function_logs` (`logs.rs`).
    LogLines = 32,
    /// Lines that did not fit within the per-call cap.
    LogLinesCut = 33,
    /// Lines dropped because the queue was full (the whole call).
    LogsDropped = 34,
    /// Lines that were already queued but the database did not take (the batch INSERT failed).
    LogsWriteFailed = 35,
    /// Client mutation answered from `mutation_keys` without running the handler.
    MutationReplayed = 36,
    /// Idempotent replay rejected because the caller no longer passes the declared `access` gate.
    MutationReplayDeniedGate = 37,
    /// Idempotent replay rejected because the mutation is `{ custom }` (`access::REPLAY_CUSTOM`).
    MutationReplayDeniedCustom = 38,
    /// Documents the external-writes reconciler brought up to date (`extreconcile.rs`).
    ExtReconciledDocs = 39,
    /// Of those, documents whose vector was invalid (the vector row was removed, the rest synced).
    ExtReconcileInvalidDocs = 40,
    /// Reconcile batches committed (one transaction, up to 100 documents).
    ExtReconcileBatches = 41,
    /// Table-level rebuilds (a coarse or global external change, or a gap in the commit history).
    ExtReconcileResyncs = 42,
    /// Reconcile passes that failed and will be retried.
    ExtReconcileErrors = 43,
    /// Times the reconciler found it had been away longer than the commit history it can read and
    /// rebuilt every table that declares an index, a search or a vector.
    ExtReconcileGaps = 44,
    /// Documents set aside after repeated failures that did not classify them as invalid
    /// (`ext_reconcile_skipped`). Their derived entries are left as they were.
    ExtReconcileQuarantined = 45,
    /// Table-wide and global changes of external commits that the drain saw (one per table of a
    /// commit; `extwide.rs`), whether or not they were held back.
    ExtWideCommits = 46,
    /// Of those, the ones merged into a delayed wake (`VITRAL_EXT_GLOBAL_MIN_SECS`).
    ExtWideDelayed = 47,
    /// External commits (`origin` `ext`, `ext-hint`, `ext-notify`) the drain saw.
    ExtCommits = 48,
    /// Watchdog rounds (`extwatchdog.rs`).
    ExtWatchdogChecks = 49,
    /// Reinstalls this process ran after finding the capture broken (not one that another process
    /// had already made, nor one whose check after the install failed).
    ExtWatchdogRepairs = 50,
    /// Failures to reinstall the capture or to announce after a repair, and rounds from the third
    /// in a row in which a check could not run. One per failure, so a round can add more than one.
    ExtWatchdogFailures = 51,
    /// Checks that could not run (a timeout, no connection), each counted when it happens.
    ExtWatchdogCheckErrors = 52,
    /// Times another process was found to have installed a different capture configuration.
    ExtWatchdogDisagreements = 53,
    /// A gauge, not a count: roles that can create objects in the engine's schema as of the last
    /// round (see `docs/operations/external-writes.md`). `reset()` leaves it alone.
    ExtSchemaCreateExposed = 54,
    /// A gauge too: problems with who owns the capture objects and who may use them, as of the last
    /// watchdog round (`ownership_problems` in `extwrites.rs`). `reset()` leaves it alone.
    ExtOwnerProblems = 55,
    /// A gauge: table-wide external flushes that slept for the limit on the exclusive scope
    /// lock (`VITRAL_EXT_WIDE_LOCK_MIN_MS`), as the database counts them since the install, read
    /// at each watchdog round. `reset()` leaves it alone.
    ExtWideThrottled = 56,
    /// A gauge: sessions other than the engine's that held the exclusive scope lock in a
    /// transaction older than 30 seconds at the last watchdog round, and the ones that held the
    /// shared lock that long while a request for the exclusive one was waiting. `reset()` leaves it
    /// alone.
    ExtWideLockLongHolds = 57,
    /// A gauge: roles that can connect and reach every table through `pg_write_all_data` or
    /// `pg_maintain`, as of the last watchdog round. Start-up only warns about them, so they are
    /// counted apart from `ext_owner_problems`: a deployment that accepts them keeps that one at 0
    /// when nothing else is wrong. `reset()` leaves it alone.
    ExtOwnerWarnings = 58,
    /// Failed sign-ins of native auth, any method: one per `sign_in_failure` audit row
    /// (`auth_audit.rs`). An attempt cut off by a rate limit is not one. A bare count: no user,
    /// method, or address.
    AuthSignInFailures = 59,
}
/// Every variant has a name: a new one without a name does not compile.
const _: () = assert!(Counter::AuthSignInFailures as usize == N_COUNTERS - 1);

/// The counters that a watchdog round rewrites instead of counting.
const GAUGES: [usize; 5] = [
    Counter::ExtSchemaCreateExposed as usize,
    Counter::ExtOwnerProblems as usize,
    Counter::ExtWideThrottled as usize,
    Counter::ExtWideLockLongHolds as usize,
    Counter::ExtOwnerWarnings as usize,
];
const COUNTER_NAMES: [&str; N_COUNTERS] = [
    "isolate_overflow",
    "mutation_retries",
    "drains",
    "drain_commits",
    "drain_groups",
    "deliveries",
    "scope_tenant",
    "scope_all",
    "err_busy_isolate",
    "err_db_acquire_timeout",
    "err_conflict_exhausted",
    "err_busy_fanout",
    "warm_hit",
    "warm_miss",
    "warm_dropped",
    "fanout_reruns",
    "fanout_shared",
    "fanout_split",
    "query_saw_unnumbered",
    "query_pass_now",
    "query_reread_unnumbered",
    "seq_passes",
    "seq_pass_rows",
    "client_calls",
    "client_errors",
    "job_attempts_failed",
    "jobs_failed",
    "crons_failed",
    "cron_tick_errors",
    "limit_rejected",
    "limit_waited",
    "env_reloads",
    "log_lines",
    "log_lines_cut",
    "logs_dropped",
    "logs_write_failed",
    "mutation_replayed",
    "mutation_replay_denied_gate",
    "mutation_replay_denied_custom",
    "ext_reconciled_docs",
    "ext_reconcile_invalid_docs",
    "ext_reconcile_batches",
    "ext_reconcile_resyncs",
    "ext_reconcile_errors",
    "ext_reconcile_gaps",
    "ext_reconcile_quarantined",
    "ext_wide_commits",
    "ext_wide_delayed",
    "ext_commits",
    "ext_watchdog_checks",
    "ext_watchdog_repairs",
    "ext_watchdog_failures",
    "ext_watchdog_check_errors",
    "ext_watchdog_disagreements",
    "ext_schema_create_exposed",
    "ext_owner_problems",
    "ext_wide_throttled",
    "ext_wide_lock_long_holds",
    "ext_owner_warnings",
    "auth_sign_in_failures",
];

pub fn bump(counter: Counter, n: u64) {
    COUNTERS[counter as usize].fetch_add(n, Ordering::Relaxed);
}

/// Sets a counter that is a gauge (see [`GAUGES`]).
pub fn set(counter: Counter, n: u64) {
    COUNTERS[counter as usize].store(n, Ordering::Relaxed);
}

pub fn counter(counter: Counter) -> u64 {
    COUNTERS[counter as usize].load(Ordering::Relaxed)
}

/// When each commit from this process was committed, to measure commit -> delivery.
/// Only recent ones: past `COMMIT_TIMES_MAX` the oldest are dropped (at ~200 commits/s, about
/// 16 minutes; a delivery later than that is not counted).
static COMMIT_TIMES: LazyLock<Mutex<BTreeMap<i64, Instant>>> = LazyLock::new(Default::default);
const COMMIT_TIMES_MAX: usize = 200_000;

pub fn committed(num: i64) {
    if num <= 0 {
        return;
    }
    let mut map = COMMIT_TIMES.lock().unwrap_or_else(|e| e.into_inner());
    map.insert(num, Instant::now());
    while map.len() > COMMIT_TIMES_MAX {
        map.pop_first();
    }
}

/// Records the delivery of a change that came in with commit `num`. A commit from another process
/// (or one already forgotten) does not count.
pub fn delivered(num: i64) {
    let at = COMMIT_TIMES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&num)
        .copied();
    if let Some(at) = at {
        DELIVERY.since(at);
        bump(Counter::Deliveries, 1);
    }
}

/// Tenants in `/metrics` (the ones with the most busy time).
const TENANTS_IN_SNAPSHOT: usize = 20;

/// Everything as JSON. `extra` is added as is (e.g. pending jobs).
pub fn snapshot(extra: Value) -> Value {
    let counters: serde_json::Map<String, Value> = COUNTER_NAMES
        .iter()
        .zip(COUNTERS.iter())
        .map(|(n, c)| (n.to_string(), json!(c.load(Ordering::Relaxed))))
        .collect();
    json!({
        "db_acquire": DB_ACQUIRE.snapshot(),
        "isolate_wait": ISOLATE_WAIT.snapshot(),
        "commit_lock_wait": COMMIT_LOCK_WAIT.snapshot(),
        "commit_lock_hold": COMMIT_LOCK_HOLD.snapshot(),
        "settle_wait": SETTLE_WAIT.snapshot(),
        "seq_pass": SEQ_PASS.snapshot(),
        "seq": SEQ_PARTS.iter().map(|(n, h)| (n.to_string(), h.snapshot())).collect::<serde_json::Map<_, _>>(),
        "tx_hold": TX_HOLD.snapshot(),
        "isolate_exec": ISOLATE_EXEC.snapshot(),
        "isolate_reset": ISOLATE_RESET.snapshot(),
        "isolate_new": ISOLATE_NEW.snapshot(),
        "job_lane_wait": JOB_LANE_WAIT.snapshot(),
        "pressure": serde_json::json!({
            "cpu": crate::pressure::cpu(),
            "waiting": crate::pressure::WAITING.load(std::sync::atomic::Ordering::Relaxed),
        }),
        "mutation_total": MUTATION_TOTAL.snapshot(),
        "delivery": DELIVERY.snapshot(),
        "drain": DRAIN.snapshot(),
        "ext_reconcile_lag": EXT_RECONCILE_LAG.snapshot(),
        "counters": counters,
        "cpu": crate::cpu::snapshot(),
        "tenants": crate::tenants::snapshot(TENANTS_IN_SNAPSHOT),
        "alerts": crate::alerts::status(),
        "limits": crate::quota::status(),
        "extra": extra,
    })
}

/// Reset every histogram to zero.
pub fn reset() {
    for h in [
        &DB_ACQUIRE,
        &ISOLATE_WAIT,
        &COMMIT_LOCK_WAIT,
        &COMMIT_LOCK_HOLD,
        &SETTLE_WAIT,
        &SEQ_PASS,
        &TX_HOLD,
        &ISOLATE_EXEC,
        &MUTATION_TOTAL,
    ] {
        h.reset();
    }
    DELIVERY.reset();
    ISOLATE_RESET.reset();
    ISOLATE_NEW.reset();
    JOB_LANE_WAIT.reset();
    DRAIN.reset();
    EXT_RECONCILE_LAG.reset();
    for (_, h) in SEQ_PARTS {
        h.reset();
    }
    crate::cpu::reset();
    crate::tenants::reset();
    COMMIT_TIMES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    // The gauges are only rewritten by the next watchdog round: zeroing one would resolve
    // `ext_schema_exposed` (or `ext_owner_problems`) for a whole interval while the cause is still there.
    for (i, c) in COUNTERS.iter().enumerate() {
        if !GAUGES.contains(&i) {
            c.store(0, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hist_quantiles() {
        let h = Hist::new();
        for _ in 0..98 {
            h.record(Duration::from_micros(800));
        }
        h.record(Duration::from_millis(40));
        h.record(Duration::from_secs(3));
        let s = h.snapshot();
        assert_eq!(s["count"], 100);
        assert_eq!(s["p50_ms"], 1.0);
        assert_eq!(s["p99_ms"], 50.0);
        assert_eq!(s["max_ms"], 3000.0);
    }

    #[tokio::test]
    async fn path_scope() {
        assert_eq!(path(), Path::Client);
        scope(Path::Job, async { assert_eq!(path(), Path::Job) }).await;
    }
}
