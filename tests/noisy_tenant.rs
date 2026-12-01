//! A noisy tenant does not take service away from the others.
//!
//! Without limits, its mutations are not rejected and the bucket does not count admissions: if
//! `{"enabled": false}` were ignored, either a 429 would show up or `rate_admitted` would
//! go up once the burst was exceeded.
//!
//! With limits on, the same quiet workload runs in alternating rounds
//! (one starts running and the next starts paused) with the flood active and stopped.
//! The pause is truly idle: all 16 tasks parked, nothing in flight, and the counters
//! still. Isolation is not asserted with the clock. On a shared runner with
//! 2–4 vCPUs the p99 of a round's 100 calls (nearly the sample maximum)
//! moves on its own: on `main` the median of those p99s went above 250 ms, with ratios
//! of ~2.6× and ~3× against the pause of the same run.
//! What is asserted are the quota counters:
//!
//! - every quiet call ends in `mutation_ok`: no 429, no
//!   `server busy`, and no `too many mutations in progress`;
//! - the quiet tenant's bucket admits exactly its calls and rejects none:
//!   the flood does not spend it;
//! - while a quiet call is in progress, the noisy tenant keeps getting 429s:
//!   the quiet tenant did not have to wait for the flood to drain before running;
//! - once the noisy tenant's bucket is empty, it admits no more than the window's refill,
//!   and `mutation_inflight` stays at one mutation per connection at most: the 429 comes back
//!   before an isolate is taken, so the flood does not leave a queue of work in flight.
//!
//! As a safety net, the median latency (not the p99) of each running round is
//! compared with the pause of the same round. The median of those ratios stays at or below
//! 4×: that leaves room for the quota that is admitted (~50 mut/s) sharing CPU with the quiet tenants,
//! but not for a pool or a global lock taken over by the flood.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::task::JoinHandle;
use vitral::harness::{self, TestServer, WsClient};
use vitral::quota::{self, Rate};

const NOISY: usize = 16;
const QUIET: usize = 5;
const QUIET_EACH: u64 = 20;
const CALLS: usize = QUIET * QUIET_EACH as usize;
/// An odd number of rounds: the median ratio is the middle one. With 7, three noisy
/// rounds do not move the result and four do.
const ROUNDS: usize = 7;
/// Maximum ratio of medians (running / paused within the same round). No absolute
/// millisecond floor: on a slow runner both go up. 4× leaves room for the
/// work the quota does admit and still catches a flood that takes over
/// the pool or a shared lock.
const MEDIAN_RATIO_MAX: f64 = 4.0;
const OFF_TENANT: &str = "noisy-off";
const ON_TENANT: &str = "noisy-on";
/// As on `origin/main`: a 429 does not spin idle on the test's 4 threads.
/// Success does not wait; if the limit did not isolate, the flood would keep going at full speed.
const REJECT_PAUSE: Duration = Duration::from_millis(1);

struct Counts {
    ok: Arc<AtomicU64>,
    limited: Arc<AtomicU64>,
    other: Arc<AtomicU64>,
}

impl Counts {
    fn new() -> Self {
        Self {
            ok: Arc::new(AtomicU64::new(0)),
            limited: Arc::new(AtomicU64::new(0)),
            other: Arc::new(AtomicU64::new(0)),
        }
    }

    fn snapshot(&self) -> (u64, u64, u64) {
        (
            self.ok.load(Ordering::Relaxed),
            self.limited.load(Ordering::Relaxed),
            self.other.load(Ordering::Relaxed),
        )
    }
}

struct Flood {
    ok: u64,
    limited: u64,
    other: u64,
    elapsed: Duration,
}

#[derive(Clone)]
struct Gate {
    stop: Arc<AtomicBool>,
    pause: Arc<AtomicBool>,
    parked: Arc<AtomicUsize>,
}

impl Gate {
    fn new() -> Self {
        Self {
            stop: Arc::new(AtomicBool::new(false)),
            pause: Arc::new(AtomicBool::new(false)),
            parked: Arc::new(AtomicUsize::new(0)),
        }
    }
}

/// Stops the in-flight sampler even if the round aborts halfway.
struct Stop(Arc<AtomicBool>);

impl Drop for Stop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Noisy-tenant mutations until `stop`. While paused, each task registers in `parked`
/// and does not call the engine again.
async fn flood(url: String, tenant: &'static str, gate: Gate, counts: Arc<Counts>) -> Duration {
    let mut clients = Vec::with_capacity(NOISY);
    for _ in 0..NOISY {
        clients.push(WsClient::connect(&url).await.unwrap());
    }
    let started = Instant::now();
    let mut joins = Vec::with_capacity(clients.len());
    for (c, client) in clients.into_iter().enumerate() {
        let (counts, gate) = (counts.clone(), gate.clone());
        joins.push(tokio::spawn(async move {
            let mut i = 0u64;
            while !gate.stop.load(Ordering::Acquire) {
                if gate.pause.load(Ordering::Acquire) {
                    gate.parked.fetch_add(1, Ordering::Release);
                    while gate.pause.load(Ordering::Acquire) && !gate.stop.load(Ordering::Acquire) {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    gate.parked.fetch_sub(1, Ordering::AcqRel);
                    continue;
                }
                i += 1;
                let r = client
                    .mutate(
                        &format!("n{c}-{i}"),
                        "addTask",
                        json!({"tenantId": tenant, "title": "noise"}),
                    )
                    .await
                    .unwrap();
                if r["type"] == "mutation_ok" {
                    counts.ok.fetch_add(1, Ordering::Relaxed);
                } else if r["code"] == "TooManyRequests" {
                    counts.limited.fetch_add(1, Ordering::Relaxed);
                    tokio::time::sleep(REJECT_PAUSE).await;
                } else {
                    counts.other.fetch_add(1, Ordering::Relaxed);
                    tokio::time::sleep(REJECT_PAUSE).await;
                }
            }
        }));
    }
    for join in joins {
        join.await.unwrap();
    }
    started.elapsed()
}

fn finish(counts: &Counts, elapsed: Duration) -> Flood {
    let (ok, limited, other) = counts.snapshot();
    Flood {
        ok,
        limited,
        other,
        elapsed,
    }
}

/// More successes than the burst, with no 429 and without the bucket counting an admission.
/// With limits on, the very first mutation already increments `rate_admitted`
/// (even if the refill is enough to avoid a 429).
async fn limits_off_must_fail_if_enabled(
    counts: &Counts,
    burst: f64,
    stop: &AtomicBool,
    running: &mut JoinHandle<Duration>,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let mut failure: Option<String> = None;
    loop {
        let admitted = quota::rate_admitted(OFF_TENANT, Rate::Mutations);
        let limited = counts.limited.load(Ordering::Relaxed);
        if admitted > 0 {
            failure = Some(format!(
                "the bucket admitted {admitted} mutations: limits were not off"
            ));
            break;
        }
        if limited > 0 {
            failure = Some(format!(
                "without limits the noisy tenant received {limited} 429 responses"
            ));
            break;
        }
        if (counts.ok.load(Ordering::Relaxed) as f64) > burst {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            failure = Some(format!(
                "without limits the burst of {burst} was not exceeded (ok {})",
                counts.ok.load(Ordering::Relaxed)
            ));
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    stop.store(true, Ordering::Release);
    let elapsed = running.await.unwrap();
    let done = finish(counts, elapsed);
    if let Some(reason) = failure {
        panic!(
            "{reason}; at stop: {} ok / {} 429 / {} other",
            done.ok, done.limited, done.other
        );
    }
    assert!(
        (done.ok as f64) > burst,
        "without limits there were only {} ok, the burst of {burst} was not exceeded",
        done.ok
    );
    assert_eq!(done.limited, 0, "without limits the noisy tenant received a 429");
    assert_eq!(done.other, 0, "without limits the noisy tenant received another error");
    assert_eq!(
        quota::rate_admitted(OFF_TENANT, Rate::Mutations),
        0,
        "the bucket counted admissions with limits off"
    );
    eprintln!(
        "without limits: {} ok in {:?} and the bucket admitted none",
        done.ok, done.elapsed
    );
}

struct Round {
    /// Quota 429s (`TooManyRequests`).
    rejected: u64,
    /// Ran out of isolates or connection slots: queued behind others.
    queued: u64,
    errors: u64,
    /// Calls during which the noisy tenant received at least one new 429.
    overlapped: u64,
    /// Peak of the noisy tenant's `mutation_inflight` while the quiet tenants were running.
    peak_noisy_inflight: u64,
    lats_ms: Vec<f64>,
    elapsed: Duration,
}

fn queued_message(response: &Value) -> bool {
    matches!(
        response["message"].as_str(),
        Some("server busy" | "too many mutations in progress")
    )
}

/// The same N calls on the same clients. The tenant is new in every
/// round so its own bucket starts at zero.
async fn quiet_round(clients: &[WsClient], round: usize, paused: bool) -> Round {
    let tag = if paused { "p" } else { "r" };
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Stop(stop.clone());
    let stop_task = stop.clone();
    let sampler = tokio::spawn(async move {
        let mut peak = quota::mutation_inflight(ON_TENANT);
        while !stop_task.load(Ordering::Acquire) {
            peak = peak.max(quota::mutation_inflight(ON_TENANT));
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        peak.max(quota::mutation_inflight(ON_TENANT))
    });
    let started = Instant::now();
    let mut futs = Vec::with_capacity(clients.len());
    for (q, client) in clients.iter().enumerate() {
        futs.push(async move {
            let tenant = format!("quiet-{tag}-{round}-{q}");
            let mut lats = Vec::with_capacity(QUIET_EACH as usize);
            let mut rejected = 0u64;
            let mut queued = 0u64;
            let mut errors = 0u64;
            let mut overlapped = 0u64;
            for i in 0..QUIET_EACH {
                let id = format!("c-{tag}-{round}-{q}-{i}");
                let before = quota::rate_rejected(ON_TENANT, Rate::Mutations);
                let t0 = Instant::now();
                let response = client
                    .mutate(
                        &id,
                        "addTask",
                        json!({"tenantId": tenant, "title": "quiet"}),
                    )
                    .await
                    .unwrap();
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                if quota::rate_rejected(ON_TENANT, Rate::Mutations) > before {
                    overlapped += 1;
                }
                // `mutation_ok` is neither a rejection nor queueing: the quiet call finished.
                if response["type"] != "mutation_ok" {
                    if response["code"] == "TooManyRequests" {
                        rejected += 1;
                    } else if queued_message(&response) {
                        queued += 1;
                    } else {
                        errors += 1;
                    }
                }
                lats.push(ms);
            }
            (rejected, queued, errors, overlapped, lats)
        });
    }
    let parts = futures_util::future::join_all(futs).await;
    drop(flag);
    let peak_noisy_inflight = sampler.await.unwrap();
    let mut rejected = 0u64;
    let mut queued = 0u64;
    let mut errors = 0u64;
    let mut overlapped = 0u64;
    let mut lats_ms = Vec::new();
    for (rej, que, err, over, lats) in parts {
        rejected += rej;
        queued += que;
        errors += err;
        overlapped += over;
        lats_ms.extend(lats);
    }
    Round {
        rejected,
        queued,
        errors,
        overlapped,
        peak_noisy_inflight,
        lats_ms,
        elapsed: started.elapsed(),
    }
}

fn percentile(samples: &[f64], p: f64) -> f64 {
    assert!(!samples.is_empty(), "no samples");
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    let rank = (sorted.len() as f64 * p).ceil() as usize;
    sorted[rank.saturating_sub(1).min(sorted.len() - 1)]
}

fn ratio(numer: f64, denom: f64) -> f64 {
    if denom <= f64::EPSILON {
        if numer <= f64::EPSILON {
            1.0
        } else {
            f64::INFINITY
        }
    } else {
        numer / denom
    }
}

/// Median of the round-by-round ratios. With an odd number of rounds it is the middle one.
fn median_ratio(running: &[f64], paused: &[f64]) -> f64 {
    let ratios: Vec<f64> = running
        .iter()
        .zip(paused)
        .map(|(a, b)| ratio(*a, *b))
        .collect();
    percentile(&ratios, 0.50)
}

struct RoundStats {
    p99: f64,
    median: f64,
    elapsed_ms: f64,
}

fn stats_of(round: &Round) -> RoundStats {
    RoundStats {
        p99: percentile(&round.lats_ms, 0.99),
        median: percentile(&round.lats_ms, 0.50),
        elapsed_ms: round.elapsed.as_secs_f64() * 1000.0,
    }
}

/// The quiet tenant's bucket is its own: it admits its calls and rejects none,
/// and leaves nothing in flight when done.
fn assert_quiet_buckets(round: usize, paused: bool) {
    let tag = if paused { "p" } else { "r" };
    let phase = if paused { "paused" } else { "running" };
    for q in 0..QUIET {
        let tenant = format!("quiet-{tag}-{round}-{q}");
        assert_eq!(
            quota::rate_rejected(&tenant, Rate::Mutations),
            0,
            "round {round} {phase}: {tenant} received a 429"
        );
        assert_eq!(
            quota::rate_admitted(&tenant, Rate::Mutations),
            QUIET_EACH,
            "round {round} {phase}: {tenant} admitted {} instead of its {QUIET_EACH} \
             (the flood must not spend its bucket)",
            quota::rate_admitted(&tenant, Rate::Mutations)
        );
        assert_eq!(
            quota::mutation_inflight(&tenant),
            0,
            "round {round} {phase}: {tenant} left mutations in flight"
        );
    }
}

fn assert_quiet_completed(round: &Round, n: usize, phase: &str) {
    assert_eq!(
        round.lats_ms.len(),
        CALLS,
        "quiet calls are missing in round {n} {phase}"
    );
    assert_eq!(
        round.rejected, 0,
        "the quiet tenants get 429s in round {n} {phase}"
    );
    assert_eq!(
        round.queued, 0,
        "the quiet tenants get queued behind the flood in round {n} {phase} \
         (server busy or too many mutations in progress)"
    );
    assert_eq!(
        round.errors, 0,
        "the quiet tenants get another error in round {n} {phase}"
    );
}

/// The next 429 leaves the bucket below one token. It has to land
/// within the wait: an earlier one, read after a gap in which the
/// process did not run, no longer proves the bucket is still empty (the refill uses the clock, and
/// that recovered burst would count as if another one fit). Returns the
/// admissions when the 429 is seen and the window clock, which starts before it.
async fn wait_drained(baseline_rejected: u64) -> (u64, Instant) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let seen = quota::rate_rejected(ON_TENANT, Rate::Mutations).max(baseline_rejected);
        let t0 = Instant::now();
        tokio::time::sleep(Duration::from_millis(5)).await;
        let rejected = quota::rate_rejected(ON_TENANT, Rate::Mutations);
        let admitted = quota::rate_admitted(ON_TENANT, Rate::Mutations);
        if rejected > seen {
            return (admitted, t0);
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the noisy tenant did not receive a 429"
        );
    }
}

async fn wait_parked(gate: &Gate) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let parked = gate.parked.load(Ordering::Acquire);
        let inflight = quota::mutation_inflight(ON_TENANT);
        if parked == NOISY && inflight == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
            if gate.parked.load(Ordering::Acquire) == NOISY
                && quota::mutation_inflight(ON_TENANT) == 0
            {
                return;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the flood did not go idle (parked {parked}/{NOISY}, in flight {inflight})"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Every task leaves the pause before measuring: the bucket drains in
/// milliseconds and the order in which tokio wakes them must not decide the test.
async fn resume(gate: &Gate, round: usize) {
    gate.pause.store(false, Ordering::Release);
    let deadline = Instant::now() + Duration::from_secs(30);
    while gate.parked.load(Ordering::Acquire) != 0 {
        assert!(
            Instant::now() < deadline,
            "the flood did not leave the pause in round {round}"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

fn bucket_cap(burst: f64, per_sec: f64, elapsed: Duration) -> u64 {
    (burst + per_sec * elapsed.as_secs_f64()).ceil() as u64
}

/// Cap once the bucket is empty: only the window's refill, plus the remainder
/// (< 1 token) and clock rounding. A second burst does not fit.
fn refill_cap(per_sec: f64, elapsed: Duration) -> u64 {
    (per_sec * elapsed.as_secs_f64()).ceil() as u64 + 2
}

/// Flood running: the quiet tenants complete, the noisy tenant stays limited.
async fn running_phase(quiet: &[WsClient], round: usize, gate: &Gate, per_sec: f64) -> RoundStats {
    resume(gate, round).await;
    let baseline = quota::rate_rejected(ON_TENANT, Rate::Mutations);
    let (admitted0, t0) = wait_drained(baseline).await;
    assert_eq!(
        gate.parked.load(Ordering::Acquire),
        0,
        "the flood was still paused when round {round} was measured"
    );
    let rejected_at_start = quota::rate_rejected(ON_TENANT, Rate::Mutations);
    let running_round = quiet_round(quiet, round, false).await;
    let admitted1 = quota::rate_admitted(ON_TENANT, Rate::Mutations);
    let rejected_after = quota::rate_rejected(ON_TENANT, Rate::Mutations);
    let grew = admitted1.saturating_sub(admitted0);
    let window = t0.elapsed();
    let cap = refill_cap(per_sec, window);
    let rejected_delta = rejected_after.saturating_sub(rejected_at_start);
    assert_quiet_completed(&running_round, round, "running");
    // The 429 that drained the bucket already happened. More during the round, and at least
    // one overlapping a quiet call: the quiet tenant ran while the
    // engine kept rejecting the noisy tenant, not after the queue drained.
    assert!(
        rejected_delta >= NOISY as u64,
        "during round {round} the noisy tenant only received {rejected_delta} 429s (the limited flood is required, not a one-off rejection)"
    );
    assert!(
        running_round.overlapped > 0,
        "round {round}: no quiet call overlapped a 429 for the noisy tenant"
    );
    assert!(
        running_round.peak_noisy_inflight <= NOISY as u64,
        "round {round}: in flight {} > {NOISY} (a 429 does not take a mutation slot)",
        running_round.peak_noisy_inflight
    );
    assert!(
        grew <= cap,
        "round {round}: the noisy tenant was admitted {grew} > {cap} times in {window:?} \
         (bucket empty at {admitted0}, then {admitted1}; a second burst does not fit)"
    );
    assert_eq!(
        gate.parked.load(Ordering::Acquire),
        0,
        "the flood stopped during running round {round}"
    );
    assert_quiet_buckets(round, false);
    stats_of(&running_round)
}

/// Flood paused: truly idle, and the quiet tenants still complete.
async fn paused_phase(quiet: &[WsClient], round: usize, gate: &Gate) -> RoundStats {
    gate.pause.store(true, Ordering::Release);
    wait_parked(gate).await;
    let admitted = quota::rate_admitted(ON_TENANT, Rate::Mutations);
    let rejected = quota::rate_rejected(ON_TENANT, Rate::Mutations);
    let paused_round = quiet_round(quiet, round, true).await;
    assert_quiet_completed(&paused_round, round, "paused");
    assert_eq!(
        paused_round.overlapped, 0,
        "round {round}: while paused, a quiet call saw a new 429 for the noisy tenant"
    );
    assert_eq!(
        paused_round.peak_noisy_inflight, 0,
        "round {round}: while paused, the noisy tenant had {} mutations in flight",
        paused_round.peak_noisy_inflight
    );
    assert_eq!(
        quota::rate_admitted(ON_TENANT, Rate::Mutations),
        admitted,
        "the flood was admitted during the pause of round {round}"
    );
    assert_eq!(
        quota::rate_rejected(ON_TENANT, Rate::Mutations),
        rejected,
        "the flood was rejected during the pause of round {round}"
    );
    assert_eq!(
        gate.parked.load(Ordering::Acquire),
        NOISY,
        "a flood task was not parked in round {round}"
    );
    assert_eq!(quota::mutation_inflight(ON_TENANT), 0);
    assert_quiet_buckets(round, true);
    stats_of(&paused_round)
}

// A single test in this binary: the limits configuration is process-wide.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn noisy_tenant_does_not_affect_quiet_tenants() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let (per_sec, burst) = quota::Limits::default().rate[Rate::Mutations as usize];
    assert_eq!(
        (per_sec, burst),
        (50.0, 100.0),
        "the default mutation limit changed"
    );

    quota::install(quota::parse(r#"{"enabled": false}"#).unwrap());
    let off_counts = Arc::new(Counts::new());
    let off_gate = Gate::new();
    let mut off_running = tokio::spawn(flood(
        server.url.clone(),
        OFF_TENANT,
        off_gate.clone(),
        off_counts.clone(),
    ));
    limits_off_must_fail_if_enabled(&off_counts, burst, &off_gate.stop, &mut off_running).await;

    quota::install(quota::parse("{}").unwrap());
    let counts = Arc::new(Counts::new());
    let gate = Gate::new();
    let running = tokio::spawn(flood(
        server.url.clone(),
        ON_TENANT,
        gate.clone(),
        counts.clone(),
    ));
    let mut quiet = Vec::with_capacity(QUIET);
    for _ in 0..QUIET {
        quiet.push(WsClient::connect(&server.url).await.unwrap());
    }

    let mut run_stats = Vec::with_capacity(ROUNDS);
    let mut pause_stats = Vec::with_capacity(ROUNDS);
    for round in 0..ROUNDS {
        assert!(
            !running.is_finished(),
            "the flood finished before round {round}"
        );
        // Alternate which condition goes first so the order (warm cache,
        // bucket refilling during the pause) does not always favor the same one.
        if round % 2 == 0 {
            run_stats.push(running_phase(&quiet, round, &gate, per_sec).await);
            pause_stats.push(paused_phase(&quiet, round, &gate).await);
        } else {
            pause_stats.push(paused_phase(&quiet, round, &gate).await);
            run_stats.push(running_phase(&quiet, round, &gate, per_sec).await);
        }
    }

    let run_p99: Vec<f64> = run_stats.iter().map(|s| s.p99).collect();
    let pause_p99: Vec<f64> = pause_stats.iter().map(|s| s.p99).collect();
    let run_med: Vec<f64> = run_stats.iter().map(|s| s.median).collect();
    let pause_med: Vec<f64> = pause_stats.iter().map(|s| s.median).collect();
    let run_ms: Vec<f64> = run_stats.iter().map(|s| s.elapsed_ms).collect();
    let pause_ms: Vec<f64> = pause_stats.iter().map(|s| s.elapsed_ms).collect();
    let med_ratio = median_ratio(&run_med, &pause_med);
    // Each round's median summarizes its 100 calls; the median of the
    // round-by-round ratios ignores the tails. There is no millisecond floor:
    // it is compared with the pause of this same run.
    assert!(
        med_ratio <= MEDIAN_RATIO_MAX,
        "median latency ratio {med_ratio:.2} > {MEDIAN_RATIO_MAX:.0} \
         (medians {run_med:?} ms vs {pause_med:?} ms; p99 {run_p99:?} vs {pause_p99:?})"
    );

    gate.stop.store(true, Ordering::Release);
    gate.pause.store(false, Ordering::Release);
    let on = finish(&counts, running.await.unwrap());
    eprintln!(
        "with limits: noisy {} ok / {} 429 / {} other in {:?}; median latency ratio {med_ratio:.2} (p99 {run_p99:?} vs {pause_p99:?}; times {run_ms:?} vs {pause_ms:?})",
        on.ok, on.limited, on.other, on.elapsed
    );
    assert!(on.limited > 0, "the noisy tenant gets 429s");
    assert_eq!(on.other, 0, "the noisy tenant only gets 429s");
    // The bucket starts full once. The total time (pauses included) bounds
    // the refill; a pause does not grant another burst on top of `per_sec` × time.
    // `NOISY` is one take per connection at stop, and 2 is clock rounding.
    let max = bucket_cap(burst, per_sec, on.elapsed) + NOISY as u64 + 2;
    assert!(
        on.ok <= max,
        "the noisy tenant got through {} > {max} in {:?}",
        on.ok,
        on.elapsed
    );
    let admitted = quota::rate_admitted(ON_TENANT, Rate::Mutations);
    assert_eq!(
        admitted, on.ok,
        "the limiter's admissions do not match the ok count"
    );
    assert!(admitted <= max, "the limiter admitted {admitted} > {max}");
    assert!(
        quota::rate_rejected(ON_TENANT, Rate::Mutations) > 0,
        "the limiter did not reject the noisy tenant"
    );
    server.shutdown().await;
}
