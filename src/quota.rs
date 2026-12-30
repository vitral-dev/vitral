//! Per-tenant (subaccount) limits: so a tenant that runs away (a bug, a loop, an import) does not
//! stall the other 50–200 in the deployment.
//!
//! - Rate, with a token bucket (`perSec` and `burst`): queries (including the snapshot of a new
//!   subscription), mutations, httpActions, scheduled jobs, and `ctx.fetch` from actions.
//! - Concurrent: live subscriptions and WebSocket connections that touch the tenant.
//! - Queue: the tenant's `pending` + `running` jobs.
//! - Size: one document and the tenant total (documents + files).
//!
//! On by default with generous caps (`Limits::default`); `VITRAL_LIMITS=off` turns them off.
//! Per-tenant caps live in `limits.json` (next to the scenes, or `VITRAL_LIMITS_FILE`), which is
//! reread if it changes. See `docs/operations/limits.md`.
//!
//! State lives in each process's memory (with several replicas, each one counts its own). What
//! has to be counted in the database (queue, storage) is refreshed in the background, so those two are soft
//! caps: they can be exceeded by whatever arrives between two refreshes.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::clock::{self, Clock};
use crate::tenants::Usage;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rate {
    Queries = 0,
    Mutations = 1,
    Actions = 2,
    Jobs = 3,
    Fetch = 4,
}
const RATES: usize = 5;

/// Which limit was exceeded (for errors and metrics).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Rate(Rate),
    Subscriptions,
    Connections,
    JobsQueued,
    StorageBytes,
}

pub const KINDS: usize = 9;
const KIND_NAMES: [&str; KINDS] = [
    "queries",
    "mutations",
    "actions",
    "jobs",
    "fetch",
    "subscriptions",
    "connections",
    "jobs_queued",
    "storage_bytes",
];

impl Kind {
    fn index(self) -> usize {
        match self {
            Self::Rate(r) => r as usize,
            Self::Subscriptions => 5,
            Self::Connections => 6,
            Self::JobsQueued => 7,
            Self::StorageBytes => 8,
        }
    }
    pub fn name(self) -> &'static str {
        KIND_NAMES[self.index()]
    }
    fn code(self) -> &'static str {
        match self {
            Self::Rate(_) => "TooManyRequests",
            Self::Subscriptions | Self::Connections => "TooManyConcurrent",
            Self::JobsQueued => "QueueFull",
            Self::StorageBytes => "StorageFull",
        }
    }
    fn what(self) -> &'static str {
        match self {
            Self::Rate(Rate::Queries) => "queries per second",
            Self::Rate(Rate::Mutations) => "mutations per second",
            Self::Rate(Rate::Actions) => "action calls per second",
            Self::Rate(Rate::Jobs) => "jobs scheduled per second",
            Self::Rate(Rate::Fetch) => "fetch per second",
            Self::Subscriptions => "concurrent subscriptions",
            Self::Connections => "concurrent connections",
            Self::JobsQueued => "queued jobs",
            Self::StorageBytes => "almacenamiento (bytes)",
        }
    }
}

/// A tenant's caps. 0 = no cap.
#[derive(Clone, Debug, PartialEq)]
pub struct Limits {
    /// (per second, burst) for each `Rate`.
    pub rate: [(f64, f64); RATES],
    pub subscriptions: u64,
    pub connections: u64,
    pub jobs_queued: u64,
    pub document_bytes: u64,
    pub storage_bytes: u64,
}

impl Default for Limits {
    /// Generous defaults: a typical tenant stays well below them; a runaway tenant hits them.
    fn default() -> Self {
        Self {
            rate: [
                (100.0, 200.0), // queries
                (50.0, 100.0),  // mutaciones
                (20.0, 40.0),   // httpActions
                (20.0, 100.0),  // jobs agendados
                (20.0, 40.0),   // fetch
            ],
            subscriptions: 1_000,
            connections: 500,
            jobs_queued: 10_000,
            // 1 MiB per document.
            document_bytes: 1024 * 1024,
            storage_bytes: 10 * 1024 * 1024 * 1024,
        }
    }
}

const RATE_KEYS: [&str; RATES] = ["queries", "mutations", "actions", "jobs", "fetch"];

impl Limits {
    /// Applies the fields of a JSON object (`queriesPerSec`, `queriesBurst`, …, `subscriptions`,
    /// `connections`, `jobsQueued`, `documentBytes`, `storageBytes`).
    fn apply(&mut self, obj: &Map<String, Value>, at: &str) -> Result<(), String> {
        for (key, v) in obj {
            let num = v
                .as_f64()
                .filter(|x| x.is_finite() && *x >= 0.0)
                .ok_or_else(|| format!("{at}.{key} must be a number ≥ 0"))?;
            let count = || {
                v.as_u64()
                    .ok_or_else(|| format!("{at}.{key} must be an integer ≥ 0"))
            };
            if let Some(i) = RATE_KEYS.iter().position(|r| key == &format!("{r}PerSec")) {
                self.rate[i].0 = num;
                continue;
            }
            if let Some(i) = RATE_KEYS.iter().position(|r| key == &format!("{r}Burst")) {
                self.rate[i].1 = num;
                continue;
            }
            match key.as_str() {
                "subscriptions" => self.subscriptions = count()?,
                "connections" => self.connections = count()?,
                "jobsQueued" => self.jobs_queued = count()?,
                "documentBytes" => self.document_bytes = count()?,
                "storageBytes" => self.storage_bytes = count()?,
                other => return Err(format!("{at}: unknown field {other}")),
            }
        }
        for (i, (per_sec, burst)) in self.rate.iter_mut().enumerate() {
            // A burst smaller than one token would never let anything through.
            if *per_sec > 0.0 && *burst < 1.0 {
                return Err(format!("{at}.{}Burst must be ≥ 1", RATE_KEYS[i]));
            }
        }
        Ok(())
    }

    pub fn json(&self) -> Value {
        let mut m = Map::new();
        for (i, (per_sec, burst)) in self.rate.iter().enumerate() {
            m.insert(format!("{}PerSec", RATE_KEYS[i]), json!(per_sec));
            m.insert(format!("{}Burst", RATE_KEYS[i]), json!(burst));
        }
        m.insert("subscriptions".into(), json!(self.subscriptions));
        m.insert("connections".into(), json!(self.connections));
        m.insert("jobsQueued".into(), json!(self.jobs_queued));
        m.insert("documentBytes".into(), json!(self.document_bytes));
        m.insert("storageBytes".into(), json!(self.storage_bytes));
        Value::Object(m)
    }
}

#[derive(Debug, PartialEq)]
pub struct Config {
    pub enabled: bool,
    pub default: Arc<Limits>,
    pub tenants: HashMap<String, Arc<Limits>>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: true,
            default: Arc::new(Limits::default()),
            tenants: HashMap::new(),
        }
    }
}

/// `{"enabled": true, "default": {...}, "tenants": {"t1": {...}}}`. A tenant inherits from `default`
/// whatever it does not change.
pub fn parse(text: &str) -> Result<Config, String> {
    let value: Value =
        serde_json::from_str(text).map_err(|err| format!("limits.json: json invalid: {err}"))?;
    let obj = value.as_object().ok_or("limits.json: must be an object")?;
    let mut cfg = Config::default();
    let mut default = Limits::default();
    for (key, v) in obj {
        match key.as_str() {
            "enabled" => {
                cfg.enabled = v
                    .as_bool()
                    .ok_or("limits.json: enabled must be a boolean")?
            }
            "default" => default.apply(
                v.as_object()
                    .ok_or("limits.json: default must be an object")?,
                "default",
            )?,
            "tenants" => {}
            other => return Err(format!("limits.json: unknown field {other}")),
        }
    }
    if let Some(tenants) = obj.get("tenants") {
        let tenants = tenants
            .as_object()
            .ok_or("limits.json: tenants must be an object")?;
        for (tenant, over) in tenants {
            let mut l = default.clone();
            l.apply(
                over.as_object()
                    .ok_or_else(|| format!("limits.json: tenants.{tenant} must be an object"))?,
                &format!("tenants.{tenant}"),
            )?;
            cfg.tenants.insert(tenant.clone(), Arc::new(l));
        }
    }
    cfg.default = Arc::new(default);
    Ok(cfg)
}

static CONFIG: LazyLock<RwLock<Arc<Config>>> =
    LazyLock::new(|| RwLock::new(Arc::new(Config::default())));
/// Bumped with each new configuration: every tenant re-resolves its caps.
static VERSION: AtomicU64 = AtomicU64::new(1);
static ENABLED: AtomicBool = AtomicBool::new(true);

pub fn install(cfg: Config) {
    ENABLED.store(cfg.enabled, Ordering::Relaxed);
    *CONFIG.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(cfg);
    VERSION.fetch_add(1, Ordering::AcqRel);
}

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

fn limits_for(tenant: &str) -> Arc<Limits> {
    let cfg = CONFIG.read().unwrap_or_else(|e| e.into_inner());
    cfg.tenants.get(tenant).unwrap_or(&cfg.default).clone()
}

/// Where `limits.json` lives: `VITRAL_LIMITS_FILE` or next to the scenes.
pub fn file_path(scenes_dir: &Path) -> PathBuf {
    std::env::var("VITRAL_LIMITS_FILE")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| scenes_dir.join("limits.json"))
}

/// Configuration at startup (and on reload). An invalid `limits.json` prevents startup. With no file,
/// the default caps apply; `VITRAL_LIMITS=off` turns them off.
pub fn load(path: &Path) -> Result<Config, String> {
    let off = std::env::var("VITRAL_LIMITS")
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "0" | "off" | "false" | "no"
            )
        })
        .unwrap_or(false);
    let mut cfg = match std::fs::read_to_string(path) {
        Ok(text) => parse(&text).map_err(|err| format!("{}: {err}", path.display()))?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Config::default(),
        Err(err) => return Err(format!("{}: {err}", path.display())),
    };
    if off {
        cfg.enabled = false;
    }
    Ok(cfg)
}

#[derive(Clone, Copy, Debug)]
struct Bucket {
    tokens: f64,
    at: Option<Instant>,
}

#[derive(Debug)]
struct Inner {
    version: u64,
    limits: Arc<Limits>,
    buckets: [Bucket; RATES],
}

/// A tenant's limit state (lives in `tenants::Usage`).
#[derive(Debug)]
pub struct TenantQuota {
    /// Refills the buckets and spaces out the warnings.
    clock: Arc<dyn Clock>,
    inner: Mutex<Inner>,
    subs: AtomicU64,
    conns: AtomicU64,
    /// Queued jobs as of the last refresh, plus those scheduled since then in this process.
    queued_base: AtomicI64,
    queued_new: AtomicI64,
    storage: AtomicU64,
    limited: [AtomicU64; KINDS],
    /// `take` calls granted by rate. It does not go up while limits are off: that branch
    /// returns before touching the bucket.
    admitted: [AtomicU64; RATES],
    /// Mutations that already passed the limiter and have not finished.
    mut_inflight: AtomicU64,
    /// Last warning in the log (seconds since startup), one per minute and tenant.
    last_log: AtomicU64,
}

impl Default for TenantQuota {
    fn default() -> Self {
        Self {
            clock: clock::system(),
            inner: Mutex::new(Inner {
                version: 0,
                limits: Arc::new(Limits::default()),
                buckets: [Bucket {
                    tokens: 0.0,
                    at: None,
                }; RATES],
            }),
            subs: AtomicU64::new(0),
            conns: AtomicU64::new(0),
            queued_base: AtomicI64::new(0),
            queued_new: AtomicI64::new(0),
            storage: AtomicU64::new(0),
            limited: [const { AtomicU64::new(0) }; KINDS],
            admitted: [const { AtomicU64::new(0) }; RATES],
            mut_inflight: AtomicU64::new(0),
            last_log: AtomicU64::new(0),
        }
    }
}

/// A mutation that already passed the limiter and is still running. On drop it leaves `mut_inflight`.
pub(crate) struct MutationInflight {
    usage: Arc<Usage>,
}

impl MutationInflight {
    pub(crate) fn enter(usage: &Arc<Usage>) -> Self {
        usage.quota.mut_inflight.fetch_add(1, Ordering::Relaxed);
        Self {
            usage: usage.clone(),
        }
    }
}

impl Drop for MutationInflight {
    fn drop(&mut self) {
        self.usage
            .quota
            .mut_inflight
            .fetch_sub(1, Ordering::Relaxed);
    }
}

/// `rate` takes granted to `tenant`. Zero if there is no counter (none is created)
/// or if limits are off.
pub fn rate_admitted(tenant: &str, rate: Rate) -> u64 {
    crate::tenants::tracked(tenant)
        .map_or(0, |usage| usage.quota.admitted[rate as usize].load(Ordering::Relaxed))
}

/// `rate` rejections for `tenant`. Zero if there is no counter (none is created).
pub fn rate_rejected(tenant: &str, rate: Rate) -> u64 {
    crate::tenants::tracked(tenant).map_or(0, |usage| {
        usage.quota.limited[Kind::Rate(rate).index()].load(Ordering::Relaxed)
    })
}

/// Admitted mutations of `tenant` that have not finished yet. Zero if there is no counter
/// (none is created).
pub fn mutation_inflight(tenant: &str) -> u64 {
    crate::tenants::tracked(tenant)
        .map_or(0, |usage| usage.quota.mut_inflight.load(Ordering::Relaxed))
}

impl TenantQuota {
    /// Current caps (resolved again if the configuration changed).
    fn limits(&self, inner: &mut Inner, tenant: &str) -> Arc<Limits> {
        let v = VERSION.load(Ordering::Acquire);
        if inner.version != v {
            inner.limits = limits_for(tenant);
            inner.version = v;
        }
        inner.limits.clone()
    }

    fn current_limits(&self, tenant: &str) -> Arc<Limits> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.limits(&mut inner, tenant)
    }

    pub fn json(&self) -> Value {
        let limited: Map<String, Value> = KIND_NAMES
            .iter()
            .zip(self.limited.iter())
            .filter(|(_, c)| c.load(Ordering::Relaxed) > 0)
            .map(|(n, c)| (n.to_string(), json!(c.load(Ordering::Relaxed))))
            .collect();
        json!({
            "subscriptions": self.subs.load(Ordering::Relaxed),
            "connections": self.conns.load(Ordering::Relaxed),
            "jobs_queued": self.queued(),
            "storage_bytes": self.storage.load(Ordering::Relaxed),
            "limited": limited,
        })
    }

    pub fn limited_total(&self) -> u64 {
        self.limited.iter().map(|c| c.load(Ordering::Relaxed)).sum()
    }

    fn queued(&self) -> i64 {
        self.queued_base.load(Ordering::Relaxed) + self.queued_new.load(Ordering::Relaxed)
    }
}

/// An exceeded limit. `message` is what the caller sees.
#[derive(Clone, Debug, PartialEq)]
pub struct Limited {
    pub kind: Kind,
    pub tenant: String,
    pub limit: f64,
    pub retry_after_ms: u64,
    pub message: String,
}

impl Limited {
    pub fn code(&self) -> &'static str {
        self.kind.code()
    }

    /// `errorData` for the HTTP API and the WebSocket.
    pub fn data(&self) -> Value {
        json!({
            "code": self.code(),
            "limit": self.kind.name(),
            "tenantId": self.tenant,
            "max": self.limit,
            "retryAfterMs": self.retry_after_ms,
        })
    }

    /// Seconds for `Retry-After` (at least 1).
    pub fn retry_after_secs(&self) -> u64 {
        self.retry_after_ms.div_ceil(1000).max(1)
    }
}

static START: LazyLock<Instant> = LazyLock::new(Instant::now);

fn reject(q: &TenantQuota, tenant: &str, kind: Kind, limit: f64, retry_after_ms: u64) -> Limited {
    q.limited[kind.index()].fetch_add(1, Ordering::Relaxed);
    crate::metrics::bump(crate::metrics::Counter::LimitRejected, 1);
    let now = q.clock.now().saturating_duration_since(*START).as_secs() + 60;
    let last = q.last_log.load(Ordering::Relaxed);
    if now >= last + 60
        && q.last_log
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        eprintln!(
            "limit: tenant {tenant:?} exceeded {} ({limit}); rejecting (warning once per minute)",
            kind.what()
        );
    }
    let max = if limit.fract() == 0.0 {
        format!("{limit:.0}")
    } else {
        format!("{limit}")
    };
    let message = if retry_after_ms > 0 {
        format!(
            "tenant limit: {} ({max}); retry in {retry_after_ms} ms",
            kind.what()
        )
    } else {
        format!("tenant limit: {} ({max})", kind.what())
    };
    Limited {
        kind,
        tenant: tenant.to_string(),
        limit,
        retry_after_ms,
        message,
    }
}

/// Bucket refill and tokens available now.
fn refill(b: &mut Bucket, per_sec: f64, burst: f64, now: Instant) -> f64 {
    match b.at {
        None => b.tokens = burst,
        Some(at) => {
            b.tokens =
                (b.tokens + now.saturating_duration_since(at).as_secs_f64() * per_sec).min(burst)
        }
    }
    b.at = Some(now);
    b.tokens
}

fn wait_ms(missing: f64, per_sec: f64) -> u64 {
    ((missing / per_sec) * 1000.0).ceil().max(1.0) as u64
}

/// Tokens for rate `rate`: `Err((cap, wait in ms))` if there are not enough.
fn try_take(u: &Usage, tenant: &str, rate: Rate, n: f64) -> Result<(), (f64, u64)> {
    let q = &u.quota;
    let mut inner = q.inner.lock().unwrap_or_else(|e| e.into_inner());
    let limits = q.limits(&mut inner, tenant);
    let (per_sec, burst) = limits.rate[rate as usize];
    if per_sec <= 0.0 {
        return Ok(());
    }
    let b = &mut inner.buckets[rate as usize];
    let have = refill(b, per_sec, burst, q.clock.now());
    if have >= n {
        b.tokens -= n;
        return Ok(());
    }
    Err((per_sec, wait_ms(n - have, per_sec)))
}

/// Takes `n` tokens from rate `rate`, or says how long to wait.
pub fn take(u: &Usage, tenant: &str, rate: Rate, n: f64) -> Result<(), Limited> {
    if !enabled() {
        return Ok(());
    }
    try_take(u, tenant, rate, n)
        .map_err(|(max, wait)| reject(&u.quota, tenant, Kind::Rate(rate), max, wait))?;
    u.quota.admitted[rate as usize].fetch_add(1, Ordering::Relaxed);
    Ok(())
}

/// For a job: does one more fit, counting `pending` jobs already scheduled in this transaction? It does not consume:
/// tokens are taken when the transaction commits (`jobs_committed`); a retry after a
/// conflict does not count twice.
pub fn job_check(u: &Usage, tenant: &str, pending: u64) -> Result<(), Limited> {
    if !enabled() {
        return Ok(());
    }
    let q = &u.quota;
    let mut inner = q.inner.lock().unwrap_or_else(|e| e.into_inner());
    let limits = q.limits(&mut inner, tenant);
    let need = pending as f64 + 1.0;
    let (per_sec, burst) = limits.rate[Rate::Jobs as usize];
    if per_sec > 0.0 {
        let have = refill(
            &mut inner.buckets[Rate::Jobs as usize],
            per_sec,
            burst,
            q.clock.now(),
        );
        if have < need {
            drop(inner);
            // More than fits in a burst will never pass: there is no wait to promise.
            let wait = if need > burst {
                0
            } else {
                wait_ms(need - have, per_sec)
            };
            return Err(reject(q, tenant, Kind::Rate(Rate::Jobs), per_sec, wait));
        }
    }
    drop(inner);
    if limits.jobs_queued > 0 && q.queued() + pending as i64 + 1 > limits.jobs_queued as i64 {
        return Err(reject(
            q,
            tenant,
            Kind::JobsQueued,
            limits.jobs_queued as f64,
            5_000,
        ));
    }
    Ok(())
}

/// Jobs that got in (the transaction committed): consumes the tokens and adds to the queue.
pub fn jobs_committed(tenants: &[String]) {
    if tenants.is_empty() || !enabled() {
        return;
    }
    for tenant in tenants {
        let u = crate::tenants::usage(tenant);
        let q = &u.quota;
        q.queued_new.fetch_add(1, Ordering::Relaxed);
        let mut inner = q.inner.lock().unwrap_or_else(|e| e.into_inner());
        let limits = q.limits(&mut inner, tenant);
        let (per_sec, burst) = limits.rate[Rate::Jobs as usize];
        if per_sec > 0.0 {
            let b = &mut inner.buckets[Rate::Jobs as usize];
            refill(b, per_sec, burst, q.clock.now());
            // It can go negative (two transactions saw the same token): the debt is paid off
            // by waiting.
            b.tokens = (b.tokens - 1.0).max(-burst);
        }
    }
}

/// `fetch` from a job action: waits for its token (up to `max_wait`) instead of failing, because a
/// failure would retry the whole job. A (synchronous) httpAction passes a zero `max_wait`.
pub async fn fetch_permit(tenant: &str, max_wait: Duration) -> Result<(), Limited> {
    permit(tenant, Rate::Fetch, max_wait).await
}

/// One `rate` token, waiting up to `max_wait` (zero: no wait).
pub async fn permit(tenant: &str, rate: Rate, max_wait: Duration) -> Result<(), Limited> {
    if !enabled() {
        return Ok(());
    }
    let u = crate::tenants::usage(tenant);
    let clock = &u.quota.clock;
    let deadline = clock.now() + max_wait;
    loop {
        match try_take(&u, tenant, rate, 1.0) {
            Ok(()) => return Ok(()),
            Err((max, wait_ms)) => {
                let wait = Duration::from_millis(wait_ms);
                if clock.now() + wait > deadline {
                    return Err(reject(&u.quota, tenant, Kind::Rate(rate), max, wait_ms));
                }
                crate::metrics::bump(crate::metrics::Counter::LimitWaited, 1);
                clock.sleep(wait).await;
            }
        }
    }
}

/// A taken slot (subscription or connection). Released on drop.
pub struct Slot {
    usage: Arc<Usage>,
    kind: Kind,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let c = match self.kind {
            Kind::Subscriptions => &self.usage.quota.subs,
            _ => &self.usage.quota.conns,
        };
        c.fetch_sub(1, Ordering::Relaxed);
    }
}

fn slot(u: &Arc<Usage>, tenant: &str, kind: Kind) -> Result<Slot, Limited> {
    let q = &u.quota;
    let counter = match kind {
        Kind::Subscriptions => &q.subs,
        _ => &q.conns,
    };
    let now = counter.fetch_add(1, Ordering::Relaxed) + 1;
    let slot = Slot {
        usage: u.clone(),
        kind,
    };
    if !enabled() {
        return Ok(slot);
    }
    let limits = q.current_limits(tenant);
    let max = match kind {
        Kind::Subscriptions => limits.subscriptions,
        _ => limits.connections,
    };
    if max > 0 && now > max {
        drop(slot);
        return Err(reject(q, tenant, kind, max as f64, 1_000));
    }
    Ok(slot)
}

pub fn subscription_slot(u: &Arc<Usage>, tenant: &str) -> Result<Slot, Limited> {
    slot(u, tenant, Kind::Subscriptions)
}

pub fn connection_slot(u: &Arc<Usage>, tenant: &str) -> Result<Slot, Limited> {
    slot(u, tenant, Kind::Connections)
}

/// A new or patched document: size cap (not a 429: with the same data it always fails).
pub fn document_check(tenant: &str, doc: &Value) -> Result<(), String> {
    if !enabled() {
        return Ok(());
    }
    let max = crate::tenants::usage(tenant)
        .quota
        .current_limits(tenant)
        .document_bytes;
    if max == 0 {
        return Ok(());
    }
    let size = json_size(doc);
    if size > max {
        return Err(format!(
            "document too large: {size} bytes (tenant cap {max})"
        ));
    }
    Ok(())
}

/// Bytes of a serialized JSON value, without building the text.
pub fn json_size(value: &Value) -> u64 {
    struct Count(u64);
    impl std::io::Write for Count {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 += buf.len() as u64;
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut c = Count(0);
    let _ = serde_json::to_writer(&mut c, value);
    c.0
}

/// Has it already filled its storage? Without counting a rejection (to decide whether to look further).
pub fn storage_full(tenant: &str) -> bool {
    if !enabled() {
        return false;
    }
    let u = crate::tenants::usage(tenant);
    let max = u.quota.current_limits(tenant).storage_bytes;
    max > 0 && u.quota.storage.load(Ordering::Relaxed) >= max
}

/// Inserts and file reservations from a tenant that already filled its storage (as of the last refresh).
pub fn storage_check(tenant: &str) -> Result<(), Limited> {
    if !enabled() {
        return Ok(());
    }
    let u = crate::tenants::usage(tenant);
    let max = u.quota.current_limits(tenant).storage_bytes;
    if max > 0 && u.quota.storage.load(Ordering::Relaxed) >= max {
        return Err(reject(
            &u.quota,
            tenant,
            Kind::StorageBytes,
            max as f64,
            3_600_000,
        ));
    }
    Ok(())
}

/// Sums per counter: several tenants sharing one (`(otros)`) are added up, not overwritten.
fn by_counter(values: &HashMap<String, i64>) -> Vec<(Arc<Usage>, i64)> {
    let mut sums: HashMap<usize, (Arc<Usage>, i64)> = HashMap::new();
    for (tenant, n) in values {
        let u = crate::tenants::usage(tenant);
        sums.entry(Arc::as_ptr(&u) as usize)
            .or_insert_with(|| (u.clone(), 0))
            .1 += *n;
    }
    sums.into_values().collect()
}

/// Queue refresh: `counts` = `pending`/`running` jobs per tenant (the rest, zero).
pub fn set_queued(counts: &HashMap<String, i64>) {
    for (_, u) in crate::tenants::all() {
        u.quota.queued_new.store(0, Ordering::Relaxed);
        u.quota.queued_base.store(0, Ordering::Relaxed);
    }
    for (u, n) in by_counter(counts) {
        u.quota.queued_base.store(n, Ordering::Relaxed);
    }
}

pub fn set_storage(bytes: &HashMap<String, i64>) {
    for (_, u) in crate::tenants::all() {
        u.quota.storage.store(0, Ordering::Relaxed);
    }
    for (u, n) in by_counter(bytes) {
        u.quota.storage.store(n.max(0) as u64, Ordering::Relaxed);
    }
}

const QUEUE_SQL: &str = "SELECT coalesce(args->>'tenantId', ''), count(*)::bigint FROM jobs \
     WHERE status IN ('pending', 'running') GROUP BY 1";
const STORAGE_SQL: &str = "SELECT tenant_id, sum(b)::bigint FROM ( \
       SELECT tenant_id, pg_column_size(data)::bigint AS b FROM documents \
       UNION ALL SELECT tenant_id, coalesce(byte_size, 0) FROM files WHERE status <> 'deleted') u \
     GROUP BY 1";

fn rows_to_map(rows: Vec<(String, i64)>) -> HashMap<String, i64> {
    rows.into_iter()
        .map(|(t, n)| {
            (
                if t.is_empty() {
                    crate::tenants::NONE.to_string()
                } else {
                    t
                },
                n,
            )
        })
        .collect()
}

/// Background refreshes (queue every `VITRAL_LIMITS_QUEUE_SECS`, 10 s; storage every
/// `VITRAL_LIMITS_STORAGE_SECS`, 3600 s) and reload of `limits.json` when it changes.
pub fn spawn(pool: &sqlx::PgPool, file: PathBuf, mut cancel: tokio::sync::watch::Receiver<bool>) {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .min_connections(0)
        .acquire_timeout(Duration::from_secs(5))
        // The storage count walks the documents: with a timeout, so it does not hang the connection.
        .connect_lazy_with(
            (*pool.connect_options())
                .clone()
                .options([("statement_timeout", "120000")]),
        );
    let queue_every =
        Duration::from_secs(crate::limits::env_usize("VITRAL_LIMITS_QUEUE_SECS", 10) as u64);
    let storage_every =
        Duration::from_secs(crate::limits::env_usize("VITRAL_LIMITS_STORAGE_SECS", 3600) as u64);
    tokio::spawn(async move {
        let mtime = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
        let mut seen = mtime(&file);
        let mut last_storage: Option<Instant> = None;
        loop {
            if enabled() {
                match sqlx::query_as::<_, (String, i64)>(QUEUE_SQL)
                    .fetch_all(&pool)
                    .await
                {
                    Ok(rows) => set_queued(&rows_to_map(rows)),
                    Err(err) => eprintln!("limits: job queue: {err}"),
                }
                let storage_on = {
                    let cfg = CONFIG.read().unwrap_or_else(|e| e.into_inner());
                    cfg.default.storage_bytes > 0
                        || cfg.tenants.values().any(|l| l.storage_bytes > 0)
                };
                if storage_on && last_storage.is_none_or(|t| t.elapsed() >= storage_every) {
                    last_storage = Some(Instant::now());
                    match sqlx::query_as::<_, (String, i64)>(STORAGE_SQL)
                        .fetch_all(&pool)
                        .await
                    {
                        Ok(rows) => set_storage(&rows_to_map(rows)),
                        Err(err) => eprintln!("limits: storage: {err}"),
                    }
                }
            }
            let now = mtime(&file);
            if now != seen {
                seen = now;
                match load(&file) {
                    Ok(cfg) => {
                        eprintln!("limits: {} reloaded", file.display());
                        install(cfg);
                    }
                    Err(err) => eprintln!("limits: {err}; keeping the previous limits"),
                }
            }
            tokio::select! {
                changed = cancel.changed() => {
                    if changed.is_err() || *cancel.borrow() {
                        break;
                    }
                }
                _ = tokio::time::sleep(queue_every) => {}
            }
        }
    });
}

/// For `/metrics` → `limits`.
pub fn status() -> Value {
    let cfg = CONFIG.read().unwrap_or_else(|e| e.into_inner()).clone();
    json!({
        "enabled": cfg.enabled,
        "default": cfg.default.json(),
        "overrides": cfg.tenants.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_inherits_and_validates() {
        let cfg = parse(
            r#"{"default": {"mutationsPerSec": 10, "mutationsBurst": 5},
                           "tenants": {"big": {"mutationsPerSec": 100}}}"#,
        )
        .unwrap();
        assert_eq!(cfg.default.rate[Rate::Mutations as usize], (10.0, 5.0));
        assert_eq!(
            cfg.tenants["big"].rate[Rate::Mutations as usize],
            (100.0, 5.0)
        );
        assert_eq!(cfg.tenants["big"].subscriptions, 1_000);
        assert!(parse(r#"{"default": {"mutationsPerSecond": 1}}"#).is_err());
        assert!(parse(r#"{"default": {"subscriptions": 1.5}}"#).is_err());
        assert!(parse(r#"{"default": {"queriesBurst": 0.5}}"#).is_err());
        assert!(parse(r#"{"nope": 1}"#).is_err());
        assert!(!parse(r#"{"enabled": false}"#).unwrap().enabled);
    }

    #[test]
    fn bucket_burst_and_wait() {
        let mut b = Bucket {
            tokens: 0.0,
            at: None,
        };
        let t0 = Instant::now();
        assert_eq!(refill(&mut b, 10.0, 5.0, t0), 5.0);
        b.tokens = 0.0;
        assert!((refill(&mut b, 10.0, 5.0, t0 + Duration::from_millis(250)) - 2.5).abs() < 1e-9);
        assert_eq!(
            refill(&mut b, 10.0, 5.0, t0 + Duration::from_secs(10)),
            5.0,
            "burst cap"
        );
        assert_eq!(wait_ms(1.0, 10.0), 100);
        assert_eq!(wait_ms(0.001, 1000.0), 1);
    }

    #[test]
    fn json_size_matches_serialized_len() {
        let v = json!({"a": "xyz", "n": [1, 2]});
        assert_eq!(
            json_size(&v),
            serde_json::to_string(&v).unwrap().len() as u64
        );
    }

    #[test]
    fn message_and_data() {
        let q = TenantQuota::default();
        let l = reject(&q, "t1", Kind::Rate(Rate::Mutations), 50.0, 120);
        assert_eq!(
            l.message,
            "tenant limit: mutations per second (50); retry in 120 ms"
        );
        assert_eq!(l.data()["code"], "TooManyRequests");
        assert_eq!(l.data()["limit"], "mutations");
        assert_eq!(l.retry_after_secs(), 1);
        assert_eq!(q.limited_total(), 1);
    }

    fn usage_on(clock: &Arc<clock::ManualClock>) -> Usage {
        let mut u = Usage::default();
        u.quota.clock = clock.clone();
        u
    }

    #[test]
    fn a_spent_burst_comes_back_with_the_clock() {
        let clock = Arc::new(clock::ManualClock::new());
        let u = usage_on(&clock);
        let (per_sec, burst) = Limits::default().rate[Rate::Mutations as usize];
        let take_one = || take(&u, "t1", Rate::Mutations, 1.0);
        for _ in 0..burst as u32 {
            take_one().unwrap();
        }
        let wait = take_one().unwrap_err().retry_after_ms;
        assert_eq!(wait, wait_ms(1.0, per_sec));
        clock.advance(Duration::from_millis(wait - 1));
        assert!(take_one().is_err(), "a millisecond early");
        clock.advance(Duration::from_millis(1));
        take_one().unwrap();
        assert!(take_one().is_err(), "one token came back, not two");
    }

    #[test]
    fn the_warning_is_logged_once_a_minute() {
        // The start comes before the clock, as in the engine.
        LazyLock::force(&START);
        let clock = Arc::new(clock::ManualClock::new());
        let q = usage_on(&clock).quota;
        // `last_log` changes with each warning.
        let logged = || {
            let before = q.last_log.load(Ordering::Relaxed);
            reject(&q, "t1", Kind::Rate(Rate::Mutations), 50.0, 120);
            q.last_log.load(Ordering::Relaxed) != before
        };
        assert!(logged(), "the first rejection");
        assert!(!logged());
        clock.advance(Duration::from_secs(59));
        assert!(!logged());
        clock.advance(Duration::from_secs(1));
        assert!(logged());
        assert!(!logged());
    }
}
