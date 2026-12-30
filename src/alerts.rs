//! Alerts: rules evaluated inside the engine against the metrics it already measures (`metrics.rs`,
//! `tenants.rs`, the job queue, Postgres, and disk) and notifications by webhook, email, and log.
//!
//! Off by default: `VITRAL_ALERTS=1` turns them on. Every `VITRAL_ALERTS_INTERVAL_SECS`
//! (15) a snapshot is taken and compared with the previous one: quantiles come from the subtraction of the
//! buckets (the window, not the total since startup). A rule fires when its condition
//! holds for `forSecs` in a row and clears when it stops holding for `clearSecs`.
//! A notification is sent on fire, on clear, and, while it stays firing, every `VITRAL_ALERT_REPEAT_SECS`.
//! See `docs/operations/alerts.md`.
//!
//! No Prometheus or Alertmanager: the engine is one binary and one database, and the rules live with it.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::clock::Clock;
use crate::metrics::{self, BUCKETS, Counter};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Warning,
    Critical,
}

impl Severity {
    fn name(self) -> &'static str {
        match self {
            Self::Warning => "warning",
            Self::Critical => "critical",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Dir {
    Above,
    Below,
}

#[derive(Clone, Debug)]
pub struct Rule {
    pub id: &'static str,
    pub severity: Severity,
    pub threshold: f64,
    /// The condition has to hold for this long in a row before notifying.
    pub for_secs: f64,
    /// And stop holding for this long before it is considered resolved.
    pub clear_secs: f64,
    pub enabled: bool,
    /// Minimum samples in the window to judge (calls, mutations, steps...). With fewer, it does not
    /// hold: a p99 of three mutations says nothing.
    pub min_samples: f64,
    dir: Dir,
    unit: &'static str,
    title: &'static str,
}

const fn rule(
    id: &'static str,
    severity: Severity,
    threshold: f64,
    for_secs: f64,
    clear_secs: f64,
    min_samples: f64,
    dir: Dir,
    unit: &'static str,
    title: &'static str,
) -> Rule {
    Rule {
        id,
        severity,
        threshold,
        for_secs,
        clear_secs,
        enabled: true,
        min_samples,
        dir,
        unit,
        title,
    }
}

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

/// Default alert rules and thresholds.
pub fn default_rules() -> Vec<Rule> {
    use Dir::*;
    use Severity::*;
    vec![
        rule(
            "error_rate",
            Critical,
            0.01,
            120.0,
            120.0,
            50.0,
            Above,
            "ratio",
            "engine errors / client calls",
        ),
        rule(
            "ack_p99",
            Critical,
            300.0,
            120.0,
            120.0,
            20.0,
            Above,
            "ms",
            "mutation ack p99",
        ),
        rule(
            "delivery_p99",
            Warning,
            1000.0,
            120.0,
            60.0,
            20.0,
            Above,
            "ms",
            "commit → subscriber delivery p99",
        ),
        rule(
            "engine_cpu",
            Warning,
            0.70,
            300.0,
            60.0,
            0.0,
            Above,
            "ratio",
            "engine CPU (fraction of cores)",
        ),
        rule(
            "db_busy",
            Warning,
            0.70,
            300.0,
            60.0,
            0.0,
            Above,
            "ratio",
            "active Postgres sessions / database cores",
        ),
        rule(
            "job_backlog_growing",
            Warning,
            20.0,
            0.0,
            300.0,
            100.0,
            Above,
            "jobs/min",
            "growth of expired jobs (last 5 min)",
        ),
        rule(
            "job_lag",
            Critical,
            60_000.0,
            120.0,
            60.0,
            0.0,
            Above,
            "ms",
            "oldest expired job that has not run",
        ),
        rule(
            "job_failed",
            Warning,
            0.0,
            0.0,
            900.0,
            0.0,
            Above,
            "jobs",
            "jobs that exhausted their retries",
        ),
        rule(
            "cron_failed",
            Critical,
            0.0,
            0.0,
            900.0,
            0.0,
            Above,
            "turns",
            "cron turns that exhausted their retries",
        ),
        rule(
            "cron_stalled",
            Critical,
            300.0,
            0.0,
            0.0,
            0.0,
            Above,
            "s",
            "most delayed cron (next_run in the past)",
        ),
        rule(
            "seq_lock_wait_p99",
            Warning,
            50.0,
            120.0,
            60.0,
            20.0,
            Above,
            "ms",
            "numbering lock wait p99",
        ),
        rule(
            "seq_turn_wait_p99",
            Warning,
            250.0,
            120.0,
            60.0,
            20.0,
            Above,
            "ms",
            "numbering turn wait p99",
        ),
        rule(
            "db_size",
            Warning,
            50.0 * GIB,
            0.0,
            0.0,
            0.0,
            Above,
            "bytes",
            "database size",
        ),
        rule(
            "disk_free",
            Critical,
            0.10,
            0.0,
            0.0,
            0.0,
            Below,
            "ratio",
            "free disk on FILE_ROOT",
        ),
        rule(
            "backup_stale",
            Critical,
            26.0 * 3600.0,
            0.0,
            0.0,
            0.0,
            Above,
            "s",
            "age of the last backup (VITRAL_ALERT_BACKUP_FILE)",
        ),
        rule(
            "tenant_hot_spot",
            Warning,
            0.5,
            300.0,
            120.0,
            5.0,
            Above,
            "ratio",
            "share of call time used by one tenant",
        ),
        rule(
            "tenant_limited",
            Warning,
            0.0,
            60.0,
            600.0,
            0.0,
            Above,
            "rejections",
            "rejections for the tenant limit in the window (docs/operations/limits.md)",
        ),
        rule(
            "ext_wide_flood",
            Warning,
            30.0,
            120.0,
            300.0,
            0.0,
            Above,
            "changes/min",
            "table-wide changes made directly in Postgres per minute (docs/operations/external-writes.md)",
        ),
        rule(
            "ext_capture_broken",
            Critical,
            0.0,
            0.0,
            900.0,
            0.0,
            Above,
            "events",
            "the capture of writes made directly in Postgres was broken or could not be checked (docs/operations/external-writes.md)",
        ),
        rule(
            "ext_schema_exposed",
            Critical,
            0.0,
            0.0,
            60.0,
            0.0,
            Above,
            "roles",
            "roles that can CREATE in the engine's schema (docs/operations/external-writes.md)",
        ),
        rule(
            "ext_owner_problems",
            Critical,
            0.0,
            0.0,
            60.0,
            0.0,
            Above,
            "problems",
            "capture objects owned by another role, or callable or writable by one (docs/operations/external-writes.md)",
        ),
        rule(
            "auth_sign_in_failures",
            Warning,
            50.0,
            0.0,
            300.0,
            0.0,
            Above,
            "failures",
            "failed sign-ins (last 5 min) (docs/operations/auth-area.md)",
        ),
    ]
}

/// What is measured on each round. Counters are cumulative; evaluation subtracts the previous one.
#[derive(Clone, Debug, Default)]
pub struct Sample {
    /// Monotonic seconds.
    pub at: f64,
    pub calls: u64,
    pub errors: u64,
    pub ack: Option<[u64; BUCKETS]>,
    pub delivery: Option<[u64; BUCKETS]>,
    pub lock_wait: Option<[u64; BUCKETS]>,
    pub turn_wait: Option<[u64; BUCKETS]>,
    pub cpu_ns: Option<u64>,
    pub cores: f64,
    /// Active database sessions (not counting this snapshot's own) and database cores.
    pub db_active: Option<f64>,
    pub db_cores: f64,
    /// `None` in the database, disk, or backup fields = could not be measured (the state does not change).
    /// `oldest_due_ms` and `cron_overdue_secs` are 0 if the database answered and nothing is overdue.
    pub jobs_due: Option<i64>,
    pub oldest_due_ms: Option<f64>,
    pub jobs_failed: u64,
    pub crons_failed: u64,
    /// External table-wide and global changes the drain saw (`ext_wide_commits`).
    pub ext_wide: u64,
    /// Watchdog repairs plus failures (`ext_watchdog_repairs`, `ext_watchdog_failures`), and the
    /// roles that can CREATE in the schema now (`ext_schema_create_exposed`).
    pub ext_broken: u64,
    pub ext_exposed: u64,
    /// Problems with who owns the capture objects and who may use them (`ext_owner_problems`).
    pub ext_owner: u64,
    /// Failed sign-ins of native auth (`auth_sign_in_failures`). A count and nothing else: no user,
    /// email, or address gets here, so none can reach a notification.
    pub sign_in_failures: u64,
    pub cron_overdue_secs: Option<f64>,
    pub db_bytes: Option<f64>,
    pub disk_free: Option<f64>,
    pub backup_age_secs: Option<f64>,
    /// tenant → (calls, busy µs), cumulative.
    pub tenants: HashMap<String, (u64, u64)>,
    /// tenant → rejections by limit, cumulative.
    pub tenants_limited: HashMap<String, u64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    pub status: &'static str,
    pub rule: &'static str,
    pub severity: Severity,
    pub tenant: Option<String>,
    pub value: f64,
    pub threshold: f64,
    pub unit: &'static str,
    pub title: &'static str,
    /// Seconds since it fired.
    pub firing_for: f64,
    pub repeat: bool,
}

impl Event {
    pub fn summary(&self) -> String {
        let who = self
            .tenant
            .as_ref()
            .map(|t| format!(" [tenant {t}]"))
            .unwrap_or_default();
        let (v, t) = (
            fmt_value(self.value, self.unit),
            fmt_value(self.threshold, self.unit),
        );
        match self.status {
            "resolved" => format!(
                "RESOLVED {}{who}: {} = {v} (threshold {t})",
                self.rule, self.title
            ),
            _ => format!(
                "{} {}{who}: {} = {v} (threshold {t})",
                self.severity.name().to_uppercase(),
                self.rule,
                self.title
            ),
        }
    }

    pub fn json(&self, deployment: &str, now: chrono::DateTime<chrono::Utc>) -> Value {
        let since = now - chrono::Duration::milliseconds((self.firing_for * 1000.0) as i64);
        json!({
            "status": self.status,
            "rule": self.rule,
            "severity": self.severity.name(),
            "deployment": deployment,
            "tenant": self.tenant,
            "value": finite(self.value),
            "threshold": finite(self.threshold),
            "unit": self.unit,
            "title": self.title,
            "summary": self.summary(),
            "firingSince": since.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            "at": now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            "repeat": self.repeat,
        })
    }
}

fn finite(v: f64) -> Value {
    serde_json::Number::from_f64(v).map_or(Value::Null, Value::Number)
}

fn fmt_value(v: f64, unit: &str) -> String {
    match unit {
        "ratio" => format!("{:.1} %", v * 100.0),
        "ms" => format!("{v:.0} ms"),
        "s" => format!("{v:.0} s"),
        "bytes" => format!("{:.2} GiB", v / GIB),
        other => format!("{v:.1} {other}"),
    }
}

#[derive(Debug)]
struct State {
    pending_since: Option<f64>,
    firing_since: Option<f64>,
    ok_since: Option<f64>,
    last_sent: f64,
    value: f64,
}

/// Evaluates successive snapshots. No I/O: tests feed it made-up snapshots.
pub struct Evaluator {
    rules: Vec<Rule>,
    repeat_secs: f64,
    prev: Option<Sample>,
    due: VecDeque<(f64, i64)>,
    /// (when, failed sign-ins since the snapshot before) for the last `SIGN_IN_WINDOW_SECS`.
    sign_in_failures: VecDeque<(f64, u64)>,
    db_ewma: Option<f64>,
    states: HashMap<(&'static str, String), State>,
}

const BACKLOG_WINDOW_SECS: f64 = 300.0;
const SIGN_IN_WINDOW_SECS: f64 = 300.0;

fn delta(now: &Option<[u64; BUCKETS]>, prev: &Option<[u64; BUCKETS]>) -> Option<[u64; BUCKETS]> {
    let (now, prev) = (now.as_ref()?, prev.as_ref()?);
    Some(std::array::from_fn(|i| now[i].saturating_sub(prev[i])))
}

fn went_back(now: &Option<[u64; BUCKETS]>, prev: &Option<[u64; BUCKETS]>) -> bool {
    match (now, prev) {
        (Some(n), Some(p)) => n.iter().zip(p).any(|(a, b)| a < b),
        _ => false,
    }
}

/// (p99 in ms, samples) for the window.
fn p99(d: Option<[u64; BUCKETS]>) -> (Option<f64>, f64) {
    match d {
        Some(d) => (metrics::quantile_of(&d, 0.99), d.iter().sum::<u64>() as f64),
        None => (None, 0.0),
    }
}

impl Evaluator {
    pub fn new(rules: Vec<Rule>, repeat_secs: f64) -> Self {
        Self {
            rules,
            repeat_secs,
            prev: None,
            due: VecDeque::new(),
            sign_in_failures: VecDeque::new(),
            db_ewma: None,
            states: HashMap::new(),
        }
    }

    pub fn rules(&self) -> &[Rule] {
        &self.rules
    }

    /// Alerts firing now: (rule, tenant, value, seconds firing).
    pub fn firing(&self, at: f64) -> Vec<(&'static str, String, f64, f64)> {
        let mut out: Vec<_> = self
            .states
            .iter()
            .filter_map(|((rule, label), st)| {
                st.firing_since
                    .map(|since| (*rule, label.clone(), st.value, at - since))
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(b.0).then(a.1.cmp(&b.1)));
        out
    }

    /// Observations (rule, tenant, value, samples) for the window between `prev` and `now`.
    fn observe(
        &mut self,
        prev: &Sample,
        now: &Sample,
    ) -> Vec<(&'static str, String, Option<f64>, f64, bool)> {
        let dt = now.at - prev.at;
        let mut obs = Vec::new();
        let g = String::new;
        let dcalls = now.calls.saturating_sub(prev.calls) as f64;
        let derr = now.errors.saturating_sub(prev.errors) as f64;
        obs.push((
            "error_rate",
            g(),
            (dcalls > 0.0).then_some(derr / dcalls),
            dcalls,
            true,
        ));
        let (v, n) = p99(delta(&now.ack, &prev.ack));
        obs.push(("ack_p99", g(), v, n, true));
        let (v, n) = p99(delta(&now.delivery, &prev.delivery));
        obs.push(("delivery_p99", g(), v, n, true));
        let (v, n) = p99(delta(&now.lock_wait, &prev.lock_wait));
        obs.push(("seq_lock_wait_p99", g(), v, n, true));
        let (v, n) = p99(delta(&now.turn_wait, &prev.turn_wait));
        obs.push(("seq_turn_wait_p99", g(), v, n, true));
        let cpu = match (now.cpu_ns, prev.cpu_ns) {
            (Some(a), Some(b)) if a >= b && now.cores > 0.0 => {
                Some((a - b) as f64 / 1e9 / dt / now.cores)
            }
            _ => None,
        };
        obs.push(("engine_cpu", g(), cpu, 0.0, cpu.is_some()));
        if let Some(active) = now.db_active
            && now.db_cores > 0.0
        {
            let x = active / now.db_cores;
            // ~1 min moving average: one snapshot of active sessions every 15 s is noisy.
            let alpha = 1.0 - (-dt / 60.0).exp();
            self.db_ewma = Some(match self.db_ewma {
                Some(prev) => prev + alpha * (x - prev),
                None => x,
            });
        }
        obs.push(("db_busy", g(), self.db_ewma, 0.0, now.db_active.is_some()));
        // Queue growth: slope of overdue jobs over the last 5 min (with at least 4 points of history).
        if let Some(due) = now.jobs_due {
            self.due.push_back((now.at, due));
            while self
                .due
                .front()
                .is_some_and(|(t, _)| now.at - t > BACKLOG_WINDOW_SECS)
            {
                self.due.pop_front();
            }
            let slope = self.due.front().and_then(|(t0, d0)| {
                let span = now.at - t0;
                (span >= BACKLOG_WINDOW_SECS * 0.8).then(|| (due - d0) as f64 / (span / 60.0))
            });
            obs.push(("job_backlog_growing", g(), slope, due as f64, true));
        } else {
            obs.push(("job_backlog_growing", g(), None, 0.0, false));
        }
        obs.push((
            "job_lag",
            g(),
            now.oldest_due_ms,
            0.0,
            now.jobs_due.is_some(),
        ));
        obs.push((
            "job_failed",
            g(),
            Some(now.jobs_failed.saturating_sub(prev.jobs_failed) as f64),
            0.0,
            true,
        ));
        obs.push((
            "cron_failed",
            g(),
            Some(now.crons_failed.saturating_sub(prev.crons_failed) as f64),
            0.0,
            true,
        ));
        if dt > 0.0 {
            let d = now.ext_wide.saturating_sub(prev.ext_wide) as f64;
            obs.push(("ext_wide_flood", g(), Some(d / dt * 60.0), 0.0, true));
        }
        obs.push((
            "ext_capture_broken",
            g(),
            Some(now.ext_broken.saturating_sub(prev.ext_broken) as f64),
            0.0,
            true,
        ));
        obs.push(("ext_schema_exposed", g(), Some(now.ext_exposed as f64), 0.0, true));
        obs.push(("ext_owner_problems", g(), Some(now.ext_owner as f64), 0.0, true));
        // Failed sign-ins of the last 5 min: the sum of the windows that ended in it.
        let failed = now.sign_in_failures.saturating_sub(prev.sign_in_failures);
        self.sign_in_failures.push_back((now.at, failed));
        while self
            .sign_in_failures
            .front()
            .is_some_and(|(t, _)| now.at - t >= SIGN_IN_WINDOW_SECS)
        {
            self.sign_in_failures.pop_front();
        }
        let failed: u64 = self.sign_in_failures.iter().map(|(_, n)| n).sum();
        obs.push(("auth_sign_in_failures", g(), Some(failed as f64), 0.0, true));
        obs.push((
            "cron_stalled",
            g(),
            now.cron_overdue_secs,
            0.0,
            now.cron_overdue_secs.is_some(),
        ));
        obs.push(("db_size", g(), now.db_bytes, 0.0, now.db_bytes.is_some()));
        obs.push((
            "disk_free",
            g(),
            now.disk_free,
            0.0,
            now.disk_free.is_some(),
        ));
        obs.push((
            "backup_stale",
            g(),
            now.backup_age_secs,
            0.0,
            now.backup_age_secs.is_some(),
        ));
        // Tenant that takes most of the call time (with at least one other active).
        let mut busy_total = 0.0;
        let mut per: Vec<(&String, f64, f64)> = Vec::new();
        for (tenant, (calls, busy)) in &now.tenants {
            let (pc, pb) = prev.tenants.get(tenant).copied().unwrap_or((0, 0));
            let (dc, db) = (
                calls.saturating_sub(pc) as f64,
                busy.saturating_sub(pb) as f64,
            );
            busy_total += db;
            if dc > 0.0 && tenant != crate::tenants::NONE && tenant != crate::tenants::OTHERS {
                per.push((tenant, dc, db));
            }
        }
        // Tenants rejected by their limits (`quota.rs`) in this window.
        for (tenant, n) in &now.tenants_limited {
            let d = n.saturating_sub(prev.tenants_limited.get(tenant).copied().unwrap_or(0));
            if d > 0 {
                obs.push(("tenant_limited", tenant.clone(), Some(d as f64), 0.0, true));
            }
        }
        if per.len() >= 2 && busy_total > 0.0 {
            for (tenant, dc, db) in per {
                obs.push((
                    "tenant_hot_spot",
                    tenant.clone(),
                    Some(db / busy_total),
                    dc / dt,
                    true,
                ));
            }
        }
        obs
    }

    pub fn eval(&mut self, now: Sample) -> Vec<Event> {
        let Some(prev) = self.prev.take() else {
            self.prev = Some(now);
            return Vec::new();
        };
        let reset = now.calls < prev.calls
            || now.sign_in_failures < prev.sign_in_failures
            || went_back(&now.ack, &prev.ack)
            || went_back(&now.delivery, &prev.delivery)
            || went_back(&now.lock_wait, &prev.lock_wait)
            || went_back(&now.turn_wait, &prev.turn_wait);
        if reset || now.at <= prev.at {
            // `POST /metrics` reset everything to zero: this window is not judged, and whatever was
            // accumulating `forSecs` starts over (anything already firing stays as is).
            self.states.retain(|_, st| st.firing_since.is_some());
            self.prev = Some(now);
            return Vec::new();
        }
        let obs = self.observe(&prev, &now);
        let at = now.at;
        self.prev = Some(now);
        let mut seen: Vec<(&'static str, String)> = Vec::new();
        let mut events = Vec::new();
        let rules = self.rules.clone();
        for (id, label, value, samples, known) in obs {
            let Some(rule) = rules.iter().find(|r| r.id == id && r.enabled) else {
                continue;
            };
            if !known {
                // The snapshot could not measure this (database down, statvfs failed): it neither fires nor resolves.
                seen.push((id, label));
                continue;
            }
            let breach = value.is_some_and(|v| {
                samples >= rule.min_samples
                    && match rule.dir {
                        Dir::Above => v > rule.threshold,
                        Dir::Below => v < rule.threshold,
                    }
            });
            seen.push((id, label.clone()));
            self.step(rule, label, breach, value.unwrap_or(0.0), at, &mut events);
        }
        // Anything not observed this time (a tenant that went quiet) counts as not holding, with value 0.
        let stale: Vec<(&'static str, String)> = self
            .states
            .keys()
            .filter(|k| !seen.contains(k))
            .cloned()
            .collect();
        for (id, label) in stale {
            match rules.iter().find(|r| r.id == id) {
                Some(rule) => self.step(rule, label, false, 0.0, at, &mut events),
                None => {
                    self.states.remove(&(id, label));
                }
            }
        }
        events
    }

    fn step(
        &mut self,
        rule: &Rule,
        label: String,
        breach: bool,
        value: f64,
        at: f64,
        events: &mut Vec<Event>,
    ) {
        let key = (rule.id, label.clone());
        let event = |status, st: &State, repeat| Event {
            status,
            rule: rule.id,
            severity: rule.severity,
            tenant: (!label.is_empty()).then(|| label.clone()),
            value,
            threshold: rule.threshold,
            unit: rule.unit,
            title: rule.title,
            firing_for: st.firing_since.map_or(0.0, |s| at - s),
            repeat,
        };
        if breach {
            let st = self.states.entry(key).or_insert(State {
                pending_since: None,
                firing_since: None,
                ok_since: None,
                last_sent: at,
                value,
            });
            st.value = value;
            st.ok_since = None;
            let since = *st.pending_since.get_or_insert(at);
            if st.firing_since.is_none() {
                if at - since >= rule.for_secs {
                    st.firing_since = Some(at);
                    st.last_sent = at;
                    events.push(event("firing", st, false));
                }
            } else if at - st.last_sent >= self.repeat_secs {
                st.last_sent = at;
                events.push(event("firing", st, true));
            }
            return;
        }
        let Some(st) = self.states.get_mut(&key) else {
            return;
        };
        st.pending_since = None;
        if st.firing_since.is_none() {
            self.states.remove(&key);
            return;
        }
        let ok = *st.ok_since.get_or_insert(at);
        if at - ok >= rule.clear_secs {
            let ev = event("resolved", st, false);
            self.states.remove(&key);
            events.push(ev);
        }
    }
}

/// What the alerts do. The process reads it with [`from_env`]; a test may give the engine its own.
pub struct Config {
    pub interval: Duration,
    pub repeat_secs: f64,
    pub rules: Vec<Rule>,
    pub notify: Notify,
    pub deployment: Option<String>,
    pub db_cores: Option<f64>,
    pub backup_file: Option<PathBuf>,
    /// VITRAL_ALERTS_SHARED: measure the shared resources (database, disk, backup). Defaults to the
    /// process with the worker, so a deployment with separate API and worker does not notify twice.
    pub shared: Option<bool>,
}

pub struct Notify {
    pub log: bool,
    pub webhook: Option<String>,
    pub webhook_secret: Option<String>,
    pub email_to: Vec<String>,
    pub email_from: String,
    pub email_url: Option<String>,
    pub email_token: Option<String>,
}

fn env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Besides the English values, the Spanish `si` / `sí` are accepted as "on" (documented).
fn on(name: &str, default: bool) -> bool {
    match env(name).as_deref().map(str::to_ascii_lowercase).as_deref() {
        None => default,
        Some("1" | "true" | "on" | "yes" | "si" | "sí") => true,
        Some(_) => false,
    }
}

fn http_url(name: &str) -> Result<Option<String>, String> {
    match env(name) {
        None => Ok(None),
        Some(url) if url.starts_with("https://") || url.starts_with("http://") => Ok(Some(url)),
        Some(_) => Err(format!("{name}: must be an http(s) URL")),
    }
}

/// With a secret or token, the URL must use https (except loopback, e.g. a relay on the same machine).
fn need_tls(name: &str, url: Option<&str>) -> Result<(), String> {
    let Some(url) = url else { return Ok(()) };
    if url.starts_with("https://") {
        return Ok(());
    }
    let parsed = reqwest::Url::parse(url).map_err(|err| format!("{name}: {err}"))?;
    let host = parsed.host_str().unwrap_or("");
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let loopback = host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    if loopback {
        Ok(())
    } else {
        Err(format!("{name}: with a secret or token it must be https://"))
    }
}

/// Applies `{"rule": {"threshold", "forSecs", "clearSecs", "minSamples", "enabled"}}`.
pub fn apply_overrides(rules: &mut [Rule], text: &str) -> Result<(), String> {
    let value: Value = serde_json::from_str(text)
        .map_err(|err| format!("VITRAL_ALERT_RULES: invalid JSON: {err}"))?;
    let map = value
        .as_object()
        .ok_or("VITRAL_ALERT_RULES: must be an object")?;
    for (id, over) in map {
        let rule = rules
            .iter_mut()
            .find(|r| r.id == id)
            .ok_or_else(|| format!("VITRAL_ALERT_RULES: unknown rule: {id}"))?;
        let over = over
            .as_object()
            .ok_or_else(|| format!("VITRAL_ALERT_RULES: {id} must be an object"))?;
        for (field, v) in over {
            let num = || {
                v.as_f64()
                    .filter(|x| x.is_finite() && *x >= 0.0)
                    .ok_or_else(|| {
                        format!("VITRAL_ALERT_RULES: {id}.{field} must be a number ≥ 0")
                    })
            };
            match field.as_str() {
                "threshold" => rule.threshold = num()?,
                "forSecs" => rule.for_secs = num()?,
                "clearSecs" => rule.clear_secs = num()?,
                "minSamples" => rule.min_samples = num()?,
                "enabled" => {
                    rule.enabled = v.as_bool().ok_or_else(|| {
                        format!("VITRAL_ALERT_RULES: {id}.enabled must be a boolean")
                    })?
                }
                other => {
                    return Err(format!(
                        "VITRAL_ALERT_RULES: {id}: unknown field {other}"
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Configuration from the environment. `Ok(None)` if alerts are off.
pub fn from_env() -> Result<Option<Config>, String> {
    if !on("VITRAL_ALERTS", false) {
        return Ok(None);
    }
    let mut rules = default_rules();
    if let Some(text) = env("VITRAL_ALERT_RULES") {
        let text = if text.starts_with('{') {
            text
        } else {
            std::fs::read_to_string(&text)
                .map_err(|err| format!("VITRAL_ALERT_RULES {text}: {err}"))?
        };
        apply_overrides(&mut rules, &text)?;
    }
    let backup_file = env("VITRAL_ALERT_BACKUP_FILE").map(PathBuf::from);
    let email_to: Vec<String> = env("VITRAL_ALERT_EMAIL_TO")
        .map(|v| {
            v.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let email_url = http_url("VITRAL_ALERT_EMAIL_URL")?;
    let webhook = http_url("VITRAL_ALERT_WEBHOOK_URL")?;
    let webhook_secret = env("VITRAL_ALERT_WEBHOOK_SECRET");
    let email_token = env("VITRAL_ALERT_EMAIL_TOKEN");
    if webhook_secret.is_some() {
        need_tls("VITRAL_ALERT_WEBHOOK_URL", webhook.as_deref())?;
    }
    if email_token.is_some() {
        need_tls("VITRAL_ALERT_EMAIL_URL", email_url.as_deref())?;
    }
    if email_url.is_some() && email_to.is_empty() {
        return Err("VITRAL_ALERT_EMAIL_URL without VITRAL_ALERT_EMAIL_TO".into());
    }
    let email_from = email_sender(&email_to, env("VITRAL_ALERT_EMAIL_FROM"))?;
    Ok(Some(Config {
        interval: Duration::from_secs(
            crate::limits::env_usize("VITRAL_ALERTS_INTERVAL_SECS", 15) as u64,
        ),
        repeat_secs: crate::limits::env_usize("VITRAL_ALERT_REPEAT_SECS", 3600) as f64,
        rules,
        notify: Notify {
            log: on("VITRAL_ALERT_LOG", true),
            webhook,
            webhook_secret,
            email_to,
            email_from,
            email_url,
            email_token,
        },
        deployment: env("VITRAL_ALERT_DEPLOYMENT"),
        db_cores: env("VITRAL_DB_CORES")
            .and_then(|v| v.parse().ok())
            .filter(|v: &f64| *v > 0.0),
        backup_file,
        shared: env("VITRAL_ALERTS_SHARED").map(|_| on("VITRAL_ALERTS_SHARED", false)),
    }))
}

/// The email sender. There is no default: it belongs to whoever operates the deployment, on a
/// domain it may send from. With no recipients there is nothing to do.
fn email_sender(to: &[String], from: Option<String>) -> Result<String, String> {
    match from {
        Some(from) => Ok(from),
        None if to.is_empty() => Ok(String::new()),
        None => Err("VITRAL_ALERT_EMAIL_TO without VITRAL_ALERT_EMAIL_FROM".into()),
    }
}

/// HMAC-SHA256 (RFC 2104) to sign the webhook.
pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let ipad: Vec<u8> = k.iter().map(|b| b ^ 0x36).collect();
    let opad: Vec<u8> = k.iter().map(|b| b ^ 0x5c).collect();
    let inner = Sha256::new()
        .chain_update(&ipad)
        .chain_update(msg)
        .finalize();
    Sha256::new()
        .chain_update(&opad)
        .chain_update(inner)
        .finalize()
        .into()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The email ready to send (shape of the Resend API: `from`, `to`, `subject`, `text`, `html`).
pub fn email_payload(n: &Notify, deployment: &str, alerts: &[Value]) -> Value {
    let firing = alerts.iter().filter(|a| a["status"] == "firing").count();
    let first = alerts
        .first()
        .and_then(|a| a["summary"].as_str())
        .unwrap_or("");
    let subject = if alerts.len() == 1 {
        format!("[Vitral {deployment}] {first}")
    } else {
        format!(
            "[Vitral {deployment}] {firing} firing, {} resolved: {first}…",
            alerts.len() - firing
        )
    };
    let lines: Vec<String> = alerts
        .iter()
        .map(|a| {
            format!(
                "{} — since {}",
                a["summary"].as_str().unwrap_or(""),
                a["firingSince"].as_str().unwrap_or("")
            )
        })
        .collect();
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    let html = format!(
        "<p>Deployment <b>{}</b></p><ul>{}</ul><p>Details in <code>/metrics</code> → <code>alerts</code>.</p>",
        esc(deployment),
        lines
            .iter()
            .map(|l| format!("<li>{}</li>", esc(l)))
            .collect::<String>()
    );
    json!({
        "from": n.email_from,
        "to": n.email_to,
        "subject": subject,
        "text": format!("Deployment {deployment}\n\n{}\n\nDetails in /metrics → alerts.\n", lines.join("\n")),
        "html": html,
    })
}

#[derive(Default)]
struct Status {
    enabled: bool,
    interval_secs: u64,
    notifiers: Vec<&'static str>,
    firing: Vec<Value>,
    last_eval: Option<String>,
    sent: u64,
    send_errors: u64,
    last_error: Option<String>,
}

static STATUS: LazyLock<Mutex<Status>> = LazyLock::new(Default::default);

/// Status for `/metrics` → `alerts`.
pub fn status() -> Value {
    let st = STATUS.lock().unwrap_or_else(|e| e.into_inner());
    if !st.enabled {
        return json!({ "enabled": false });
    }
    json!({
        "enabled": true,
        "interval_secs": st.interval_secs,
        "notifiers": st.notifiers,
        "firing": st.firing,
        "last_eval": st.last_eval,
        "sent": st.sent,
        "send_errors": st.send_errors,
        "last_error": st.last_error,
    })
}

struct Sender {
    notify: Notify,
    deployment: String,
    client: reqwest::Client,
}

impl Sender {
    async fn deliver(&self, events: &[Event]) {
        let now = chrono::Utc::now();
        let alerts: Vec<Value> = events
            .iter()
            .map(|e| e.json(&self.deployment, now))
            .collect();
        if self.notify.log {
            for a in &alerts {
                eprintln!("alert: {a}");
            }
        }
        let mut errors = Vec::new();
        let mut delivered = self.notify.log;
        if let Some(url) = &self.notify.webhook {
            let body = json!({ "type": "vitral.alerts", "deployment": self.deployment, "alerts": alerts }).to_string();
            let mut req = self
                .client
                .post(url)
                .header("content-type", "application/json")
                .body(body.clone());
            if let Some(secret) = &self.notify.webhook_secret {
                req = req.header(
                    "x-vitral-signature",
                    format!(
                        "sha256={}",
                        hex(&hmac_sha256(secret.as_bytes(), body.as_bytes()))
                    ),
                );
            }
            match send(req).await {
                Ok(()) => delivered = true,
                Err(err) => errors.push(format!("webhook: {err}")),
            }
        }
        if !self.notify.email_to.is_empty() {
            let mail = email_payload(&self.notify, &self.deployment, &alerts);
            match &self.notify.email_url {
                Some(url) => {
                    let mut req = self
                        .client
                        .post(url)
                        .header("content-type", "application/json")
                        .body(mail.to_string());
                    if let Some(token) = &self.notify.email_token {
                        req = req.bearer_auth(token);
                    }
                    match send(req).await {
                        Ok(()) => delivered = true,
                        Err(err) => errors.push(format!("email: {err}")),
                    }
                }
                // No email API: the email is left ready in the log for whoever collects it.
                None => {
                    eprintln!("email alert: {mail}");
                    delivered = true;
                }
            }
        }
        let mut st = STATUS.lock().unwrap_or_else(|e| e.into_inner());
        // `sent`: events that got through on at least one channel. `send_errors`: failed deliveries per channel.
        if delivered {
            st.sent += events.len() as u64;
        }
        if errors.is_empty() {
            st.last_error = None;
        } else {
            st.send_errors += errors.len() as u64;
            eprintln!("alerts: could not notify: {}", errors.join("; "));
            st.last_error = Some(errors.join("; "));
        }
    }
}

/// One attempt and one retry; a 4xx is not retried.
async fn send(req: reqwest::RequestBuilder) -> Result<(), String> {
    let mut last = String::new();
    for attempt in 0..2 {
        let Some(req) = req.try_clone() else {
            return Err("request is not cloneable".into());
        };
        match req.timeout(Duration::from_secs(10)).send().await {
            Ok(resp) if resp.status().is_success() => return Ok(()),
            Ok(resp) if resp.status().is_client_error() => {
                return Err(format!("HTTP {}", resp.status()));
            }
            Ok(resp) => last = format!("HTTP {}", resp.status()),
            Err(err) => last = err.without_url().to_string(),
        }
        if attempt == 0 {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
    Err(last)
}

/// Backup age; if the file is missing (or has a future date) it counts as very old, but finite.
const MISSING_BACKUP_AGE: f64 = 1e9;

fn backup_age(p: &std::path::Path) -> f64 {
    std::fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .map_or(MISSING_BACKUP_AGE, |d| d.as_secs_f64())
}

fn disk_free(path: &std::path::Path) -> Option<f64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: `c` is a valid C string and `buf` is our own memory the size of statvfs.
    let mut buf: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut buf) } != 0 || buf.f_blocks == 0 {
        return None;
    }
    Some(buf.f_bavail as f64 / buf.f_blocks as f64)
}

/// What comes from the database in a single round trip (job queue, crons, size, active sessions).
/// The overdue queue is scanned once (count and min together, via `jobs_due`).
const DB_SAMPLE_SQL: &str = "WITH due AS (SELECT count(*)::bigint AS n, \
    (extract(epoch FROM now() - min(run_at)) * 1000)::float8 AS lag \
  FROM jobs WHERE status = 'pending' AND run_at <= now()) \
SELECT due.n, due.lag, \
  (SELECT extract(epoch FROM now() - min(next_run))::float8 FROM crons), \
  pg_database_size(current_database())::float8, \
  (SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND state = 'active' AND pid <> pg_backend_pid())::float8 \
FROM due";

type DbRow = (i64, Option<f64>, Option<f64>, f64, f64);

pub struct Probe {
    pool: sqlx::PgPool,
    file_root: PathBuf,
    backup_file: Option<PathBuf>,
    db_cores: f64,
    cores: f64,
    clock: Arc<dyn Clock>,
    start: Instant,
    worker: bool,
    /// Measures database, disk, and backup (shared by every process): only one should do it.
    shared: bool,
}

impl Probe {
    pub async fn sample(&self) -> Sample {
        let db: Option<DbRow> = tokio::time::timeout(
            Duration::from_secs(5),
            sqlx::query_as::<_, DbRow>(DB_SAMPLE_SQL).fetch_one(&self.pool),
        )
        .await
        .ok()
        .and_then(|r| {
            r.map_err(|err| eprintln!("alerts: database snapshot: {err}"))
                .ok()
        });
        let totals = crate::tenants::totals();
        let tenants_limited = totals
            .iter()
            .filter(|(_, _, _, l)| *l > 0)
            .map(|(t, _, _, l)| (t.clone(), *l))
            .collect();
        // statvfs and metadata can hang on a slow mount: run them off the runtime and with a deadline.
        let (root, backup) = (self.file_root.clone(), self.backup_file.clone());
        let (disk, backup_age) = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::task::spawn_blocking(move || (disk_free(&root), backup.map(|p| backup_age(&p)))),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or((None, None));
        let db = if self.shared { db } else { None };
        let tenants = totals.into_iter().map(|(t, c, b, _)| (t, (c, b))).collect();
        let counts = |h: &metrics::Hist| Some(h.counts());
        Sample {
            at: self.clock.now().saturating_duration_since(self.start).as_secs_f64(),
            calls: metrics::counter(Counter::ClientCalls),
            errors: metrics::counter(Counter::ClientErrors),
            ack: counts(metrics::MUTATION_TOTAL.get(metrics::Path::Client)),
            delivery: counts(&metrics::DELIVERY),
            lock_wait: counts(&metrics::SEQ_LOCK_WAIT),
            turn_wait: counts(&metrics::SETTLE_TURN),
            cpu_ns: crate::cpu::process_ns(),
            cores: self.cores,
            db_active: db.map(|r| r.4),
            db_cores: self.db_cores,
            jobs_due: db.map(|r| r.0),
            oldest_due_ms: db.map(|r| r.1.unwrap_or(0.0)),
            jobs_failed: metrics::counter(Counter::JobFailed),
            crons_failed: metrics::counter(Counter::CronFailed),
            ext_wide: metrics::counter(Counter::ExtWideCommits),
            ext_broken: metrics::counter(Counter::ExtWatchdogRepairs)
                + metrics::counter(Counter::ExtWatchdogFailures),
            ext_exposed: metrics::counter(Counter::ExtSchemaCreateExposed),
            ext_owner: metrics::counter(Counter::ExtOwnerProblems),
            sign_in_failures: metrics::counter(Counter::AuthSignInFailures),
            // With no worker in this process the crons are not its own: another process runs them.
            cron_overdue_secs: if self.worker {
                db.map(|r| r.2.unwrap_or(0.0))
            } else {
                None
            },
            db_bytes: db.map(|r| r.3),
            disk_free: if self.shared { disk } else { None },
            backup_age_secs: if self.shared { backup_age } else { None },
            tenants,
            tenants_limited,
        }
    }
}

/// Starts the alert loop (if `from_env` returned a configuration). `clock` times the rounds and the
/// snapshots.
pub fn spawn(
    cfg: Config,
    pool: &sqlx::PgPool,
    file_root: PathBuf,
    worker: bool,
    clock: Arc<dyn Clock>,
    mut cancel: tokio::sync::watch::Receiver<bool>,
) {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get()) as f64;
    // A connection of its own: the snapshot never waits behind clients or takes one from them.
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .min_connections(0)
        .acquire_timeout(Duration::from_secs(5))
        .connect_lazy_with(
            (*pool.connect_options())
                .clone()
                .options([("statement_timeout", "4000")]),
        );
    let mut notifiers = vec![];
    if cfg.notify.log {
        notifiers.push("log");
    }
    if cfg.notify.webhook.is_some() {
        notifiers.push("webhook");
    }
    if !cfg.notify.email_to.is_empty() {
        notifiers.push(if cfg.notify.email_url.is_some() {
            "email"
        } else {
            "email-log"
        });
    }
    {
        let mut st = STATUS.lock().unwrap_or_else(|e| e.into_inner());
        *st = Status {
            enabled: true,
            interval_secs: cfg.interval.as_secs(),
            notifiers,
            ..Default::default()
        };
    }
    tokio::spawn(async move {
        let deployment = match cfg.deployment.clone() {
            Some(d) => d,
            None => sqlx::query_scalar::<_, String>("SELECT current_database()")
                .fetch_one(&pool)
                .await
                .unwrap_or_else(|_| "vitral".into()),
        };
        let probe = Probe {
            pool,
            file_root,
            backup_file: cfg.backup_file.clone(),
            db_cores: cfg.db_cores.unwrap_or(cores),
            cores,
            start: clock.now(),
            clock: clock.clone(),
            worker,
            shared: cfg.shared.unwrap_or(worker),
        };
        let sender = Sender {
            notify: cfg.notify,
            deployment,
            // No redirects: a 3xx does not carry the body or the signature to another host.
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap_or_default(),
        };
        let mut ev = Evaluator::new(cfg.rules, cfg.repeat_secs);
        // The first snapshot, at startup, is the baseline of the first window.
        let Some(first) = or_cancel(&mut cancel, probe.sample()).await else {
            return;
        };
        ev.eval(first);
        loop {
            if or_cancel(&mut cancel, clock.sleep(cfg.interval))
                .await
                .is_none()
            {
                break;
            }
            let Some(sample) = or_cancel(&mut cancel, probe.sample()).await else {
                break;
            };
            let at = sample.at;
            let events = ev.eval(sample);
            {
                let now = chrono::Utc::now();
                let mut st = STATUS.lock().unwrap_or_else(|e| e.into_inner());
                st.last_eval = Some(now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
                st.firing = ev
                    .firing(at)
                    .into_iter()
                    .map(|(rule, tenant, value, secs)| {
                        json!({"rule": rule, "tenant": (!tenant.is_empty()).then_some(tenant), "value": value, "firing_secs": secs})
                    })
                    .collect();
            }
            if !events.is_empty()
                && or_cancel(&mut cancel, sender.deliver(&events))
                    .await
                    .is_none()
            {
                break;
            }
        }
    });
}

/// Runs `fut` unless shutdown arrives first (then `None`).
async fn or_cancel<F: std::future::Future>(
    cancel: &mut tokio::sync::watch::Receiver<bool>,
    fut: F,
) -> Option<F::Output> {
    if *cancel.borrow() {
        return None;
    }
    let stop = async {
        loop {
            if cancel.changed().await.is_err() || *cancel.borrow() {
                return;
            }
        }
    };
    tokio::select! {
        out = fut => Some(out),
        () = stop => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hist_with(n: u64, bucket: usize) -> [u64; BUCKETS] {
        let mut h = [0; BUCKETS];
        h[bucket] = n;
        h
    }

    fn add(a: [u64; BUCKETS], b: [u64; BUCKETS]) -> [u64; BUCKETS] {
        std::array::from_fn(|i| a[i] + b[i])
    }

    fn base(at: f64) -> Sample {
        Sample {
            at,
            cores: 4.0,
            db_cores: 4.0,
            ack: Some([0; BUCKETS]),
            delivery: Some([0; BUCKETS]),
            lock_wait: Some([0; BUCKETS]),
            turn_wait: Some([0; BUCKETS]),
            ..Default::default()
        }
    }

    fn firing<'a>(ev: &'a [Event], rule: &str) -> Option<&'a Event> {
        ev.iter().find(|e| e.rule == rule && e.status == "firing")
    }

    /// `(seconds, failed sign-ins so far)` in, `(seconds, status, value)` of every event out.
    fn sign_in_events(e: &mut Evaluator, samples: &[(f64, u64)]) -> Vec<(f64, &'static str, f64)> {
        let mut out = Vec::new();
        for (at, failures) in samples {
            for ev in e.eval(Sample { sign_in_failures: *failures, ..base(*at) }) {
                assert_eq!(ev.rule, "auth_sign_in_failures");
                assert_eq!((ev.tenant.as_deref(), ev.unit, ev.threshold), (None, "failures", 50.0));
                out.push((*at, ev.status, ev.value));
            }
        }
        out
    }

    #[test]
    fn sign_in_failures_fire_over_five_minutes_and_resolve() {
        let mut e = Evaluator::new(default_rules(), 3600.0);
        // What the counter held at startup is not a spike. 50 in 5 minutes is the limit, not over it.
        assert!(sign_in_events(&mut e, &[(0.0, 900), (15.0, 930), (30.0, 950), (290.0, 950)]).is_empty());
        // The first 30 leave the window at 315 s: 20 + 25 stays under.
        assert!(sign_in_events(&mut e, &[(320.0, 975)]).is_empty());
        // 25 + 30 is over. It is told once, however long it goes on.
        assert_eq!(
            sign_in_events(&mut e, &[(335.0, 1005), (350.0, 1100), (600.0, 1101)]),
            [(335.0, "firing", 55.0)]
        );
        // The burst of 95 left the window at 650 s; 300 s of calm later it resolves.
        assert_eq!(
            sign_in_events(&mut e, &[(650.0, 1101), (900.0, 1101), (949.0, 1101), (950.0, 1101)]),
            [(950.0, "resolved", 0.0)]
        );
    }

    #[test]
    fn sign_in_failures_repeat_only_after_the_repeat_time() {
        let mut e = Evaluator::new(default_rules(), 600.0);
        let samples: Vec<(f64, u64)> = (0..=80).map(|i| (f64::from(i) * 15.0, u64::from(i as u32) * 60)).collect();
        let sent: Vec<f64> = sign_in_events(&mut e, &samples).iter().map(|(at, ..)| *at).collect();
        assert_eq!(sent, [15.0, 615.0]);
    }

    #[test]
    fn sign_in_failures_survive_a_metrics_reset() {
        let mut e = Evaluator::new(default_rules(), 3600.0);
        // The counter goes back to 0: that window is not judged, and the next ones are.
        assert!(sign_in_events(&mut e, &[(0.0, 500), (15.0, 3), (30.0, 40)]).is_empty());
        assert_eq!(sign_in_events(&mut e, &[(45.0, 60)]), [(45.0, "firing", 57.0)]);
    }

    #[test]
    fn ack_p99_fires_only_if_sustained_and_resolves() {
        let mut e = Evaluator::new(default_rules(), 3600.0);
        let mut ack = [0; BUCKETS];
        let mut t = 0.0;
        assert!(
            e.eval(Sample {
                ack: Some(ack),
                ..base(t)
            })
            .is_empty()
        );
        // 500 ms (the 500_000 µs bucket = index 10) in every 15 s window.
        let mut fired_at = None;
        for _ in 0..12 {
            t += 15.0;
            ack = add(ack, hist_with(100, 10));
            let ev = e.eval(Sample {
                ack: Some(ack),
                ..base(t)
            });
            if let Some(f) = firing(&ev, "ack_p99") {
                assert_eq!(f.value, 500.0);
                assert_eq!(f.threshold, 300.0);
                fired_at.get_or_insert(t);
            }
        }
        // First bad window at t=15; 120 s later, t=135.
        assert_eq!(fired_at, Some(135.0));
        // Back to 50 ms: it resolves after clearSecs (120 s).
        let mut resolved_at = None;
        for _ in 0..12 {
            t += 15.0;
            ack = add(ack, hist_with(100, 7));
            let ev = e.eval(Sample {
                ack: Some(ack),
                ..base(t)
            });
            if ev
                .iter()
                .any(|x| x.rule == "ack_p99" && x.status == "resolved")
            {
                resolved_at.get_or_insert(t);
            }
        }
        assert_eq!(resolved_at, Some(195.0 + 120.0));
    }

    #[test]
    fn short_spike_does_not_fire_and_few_samples_do_not_count() {
        let mut e = Evaluator::new(default_rules(), 3600.0);
        let mut ack = [0; BUCKETS];
        e.eval(Sample {
            ack: Some(ack),
            ..base(0.0)
        });
        ack = add(ack, hist_with(100, 12));
        assert!(
            e.eval(Sample {
                ack: Some(ack),
                ..base(15.0)
            })
            .is_empty()
        );
        ack = add(ack, hist_with(100, 5));
        assert!(
            e.eval(Sample {
                ack: Some(ack),
                ..base(30.0)
            })
            .is_empty()
        );
        // 5 slow mutations: fewer than minSamples (20).
        for i in 3..20 {
            ack = add(ack, hist_with(5, 12));
            assert!(
                e.eval(Sample {
                    ack: Some(ack),
                    ..base(i as f64 * 15.0)
                })
                .is_empty()
            );
        }
    }

    #[test]
    fn error_rate_cpu_and_disk() {
        let mut rules = default_rules();
        apply_overrides(
            &mut rules,
            r#"{"error_rate": {"forSecs": 0}, "engine_cpu": {"forSecs": 0}}"#,
        )
        .unwrap();
        let mut e = Evaluator::new(rules, 3600.0);
        e.eval(Sample {
            calls: 0,
            cpu_ns: Some(0),
            disk_free: Some(0.5),
            ..base(0.0)
        });
        let ev = e.eval(Sample {
            calls: 1000,
            errors: 20,
            // 3.2 of 4 cores over 10 s = 80 %.
            cpu_ns: Some(32_000_000_000),
            disk_free: Some(0.05),
            ..base(10.0)
        });
        assert!((firing(&ev, "error_rate").unwrap().value - 0.02).abs() < 1e-9);
        assert!((firing(&ev, "engine_cpu").unwrap().value - 0.8).abs() < 1e-9);
        assert_eq!(
            firing(&ev, "disk_free").unwrap().severity,
            Severity::Critical
        );
    }

    #[test]
    fn growing_queue_fires_and_stable_one_does_not() {
        let mut e = Evaluator::new(default_rules(), 3600.0);
        let mut any = false;
        for i in 0..30 {
            let ev = e.eval(Sample {
                jobs_due: Some(1000),
                ..base(i as f64 * 15.0)
            });
            any |= firing(&ev, "job_backlog_growing").is_some();
        }
        assert!(!any, "a stable queue does not fire");
        let mut e = Evaluator::new(default_rules(), 3600.0);
        let mut fired = None;
        for i in 0..30 {
            // +50 jobs per 15 s round = 200/min.
            let ev = e.eval(Sample {
                jobs_due: Some(200 + 50 * i),
                ..base(i as f64 * 15.0)
            });
            if let Some(f) = firing(&ev, "job_backlog_growing") {
                fired.get_or_insert(f.value);
            }
        }
        assert!((fired.unwrap() - 200.0).abs() < 1.0, "{fired:?}");
    }

    #[test]
    fn failed_jobs_and_crons_fire_immediately_and_wait_to_resolve() {
        let mut e = Evaluator::new(default_rules(), 3600.0);
        e.eval(base(0.0));
        let ev = e.eval(Sample {
            jobs_failed: 2,
            crons_failed: 1,
            ..base(15.0)
        });
        assert_eq!(firing(&ev, "job_failed").unwrap().value, 2.0);
        assert!(firing(&ev, "cron_failed").is_some());
        // clearSecs = 900 from the first clean window (t=30): it stays firing without notifying again.
        for i in 2..62 {
            let ev = e.eval(Sample {
                jobs_failed: 2,
                crons_failed: 1,
                ..base(i as f64 * 15.0)
            });
            assert!(ev.is_empty(), "{i}: {ev:?}");
        }
        let ev = e.eval(Sample {
            jobs_failed: 2,
            crons_failed: 1,
            ..base(62.0 * 15.0)
        });
        assert_eq!(
            ev.iter().filter(|x| x.status == "resolved").count(),
            2,
            "{ev:?}"
        );
    }

    #[test]
    fn hot_tenant_with_label() {
        let mut rules = default_rules();
        apply_overrides(&mut rules, r#"{"tenant_hot_spot": {"forSecs": 0}}"#).unwrap();
        let mut e = Evaluator::new(rules, 3600.0);
        let t = |a: (u64, u64), b: (u64, u64)| {
            HashMap::from([("a".to_string(), a), ("b".to_string(), b)])
        };
        e.eval(Sample {
            tenants: t((0, 0), (0, 0)),
            ..base(0.0)
        });
        let ev = e.eval(Sample {
            tenants: t((1500, 9_000_000), (150, 1_000_000)),
            ..base(10.0)
        });
        let f = firing(&ev, "tenant_hot_spot").unwrap();
        assert_eq!(f.tenant.as_deref(), Some("a"));
        assert!((f.value - 0.9).abs() < 1e-9);
        assert_eq!(ev.len(), 1, "b is not hot: {ev:?}");
        // a goes quiet from t=20: it resolves after clearSecs (120 s), at t=140.
        let mut resolved = None;
        for i in 2..20 {
            let ev = e.eval(Sample {
                tenants: t((1500, 9_000_000), (150 + i * 100, 1_000_000 + i * 100_000)),
                ..base(i as f64 * 10.0)
            });
            if ev
                .iter()
                .any(|x| x.status == "resolved" && x.tenant.as_deref() == Some("a"))
            {
                resolved.get_or_insert(i as f64 * 10.0);
            }
        }
        assert_eq!(resolved, Some(140.0));
    }

    #[test]
    fn table_wide_flood_fires_on_the_rate_and_clears() {
        let mut e = Evaluator::new(default_rules(), 3600.0);
        e.eval(Sample { ext_wide: 0, ..base(0.0) });
        let mut fired = None;
        // 10 changes per 15 s window = 40 a minute, over the 30 threshold; for 120 s.
        for i in 1..12 {
            let ev = e.eval(Sample { ext_wide: i * 10, ..base(i as f64 * 15.0) });
            if let Some(f) = firing(&ev, "ext_wide_flood") {
                fired.get_or_insert((i, f.value));
            }
        }
        assert_eq!(fired, Some((9, 40.0)));
        // 5 per window = 20 a minute: under the threshold, resolved after the clear time.
        let mut resolved = None;
        for i in 12..40 {
            let ev = e.eval(Sample { ext_wide: 110 + (i - 11) * 5, ..base(i as f64 * 15.0) });
            if ev.iter().any(|x| x.rule == "ext_wide_flood" && x.status == "resolved") {
                resolved.get_or_insert(i);
            }
        }
        assert!(resolved.is_some());
    }

    #[test]
    fn a_repair_or_a_failure_of_the_capture_fires_at_once_and_stays_a_while() {
        let mut e = Evaluator::new(default_rules(), 3600.0);
        e.eval(base(0.0));
        assert!(firing(&e.eval(Sample { ext_broken: 0, ..base(15.0) }), "ext_capture_broken").is_none());
        let ev = e.eval(Sample { ext_broken: 1, ..base(30.0) });
        let f = firing(&ev, "ext_capture_broken").expect("fires on the first event");
        assert_eq!(f.severity, Severity::Critical);
        assert_eq!(f.value, 1.0);
        // Nothing new for a while: still firing until the clear time (900 s) has passed.
        assert!(e.eval(Sample { ext_broken: 1, ..base(45.0) }).is_empty());
        assert_eq!(e.firing(800.0).len(), 1);
        let mut resolved = false;
        for i in 4..80 {
            let ev = e.eval(Sample { ext_broken: 1, ..base(i as f64 * 15.0) });
            resolved |= ev.iter().any(|x| x.rule == "ext_capture_broken" && x.status == "resolved");
        }
        assert!(resolved);
    }

    #[test]
    fn a_role_that_can_create_in_the_schema_fires_while_there_is_one() {
        let mut e = Evaluator::new(default_rules(), 3600.0);
        e.eval(base(0.0));
        let ev = e.eval(Sample { ext_exposed: 2, ..base(15.0) });
        let f = firing(&ev, "ext_schema_exposed").expect("fires");
        assert_eq!((f.severity, f.value), (Severity::Critical, 2.0));
        let mut resolved = None;
        for i in 2..10 {
            let ev = e.eval(Sample { ext_exposed: 0, ..base(i as f64 * 15.0) });
            if ev.iter().any(|x| x.rule == "ext_schema_exposed" && x.status == "resolved") {
                resolved.get_or_insert(i);
            }
        }
        assert_eq!(resolved, Some(6), "60 s after the last holder is gone");
    }

    #[test]
    fn capture_objects_with_a_wrong_owner_or_grant_fire_while_there_is_one() {
        let mut e = Evaluator::new(default_rules(), 3600.0);
        e.eval(base(0.0));
        assert!(firing(&e.eval(Sample { ext_owner: 0, ..base(15.0) }), "ext_owner_problems").is_none());
        let ev = e.eval(Sample { ext_owner: 3, ..base(30.0) });
        let f = firing(&ev, "ext_owner_problems").expect("fires");
        assert_eq!((f.severity, f.value), (Severity::Critical, 3.0));
        let mut resolved = None;
        for i in 3..12 {
            let ev = e.eval(Sample { ext_owner: 0, ..base(i as f64 * 15.0) });
            if ev.iter().any(|x| x.rule == "ext_owner_problems" && x.status == "resolved") {
                resolved.get_or_insert(i);
            }
        }
        assert_eq!(resolved, Some(7), "60 s after the last problem is gone");
    }

    #[test]
    fn sustained_limited_tenant_fires_with_label() {
        let mut e = Evaluator::new(default_rules(), 3600.0);
        let lim = |n: u64| HashMap::from([("noisy".to_string(), n)]);
        e.eval(Sample { tenants_limited: lim(0), ..base(0.0) });
        let mut fired = None;
        for i in 1..8 {
            let ev = e.eval(Sample { tenants_limited: lim(i * 40), ..base(i as f64 * 15.0) });
            if let Some(f) = firing(&ev, "tenant_limited") {
                fired.get_or_insert((i, f.tenant.clone(), f.value));
            }
        }
        // First window with rejections at t=15; forSecs 60 → t=75 (i=5).
        assert_eq!(fired, Some((5, Some("noisy".to_string()), 40.0)));
    }

    #[test]
    fn repeat_and_metrics_reset() {
        let mut rules = default_rules();
        apply_overrides(
            &mut rules,
            r#"{"db_size": {"threshold": 100}, "error_rate": {"forSecs": 0}}"#,
        )
        .unwrap();
        let mut e = Evaluator::new(rules.clone(), 60.0);
        let at = |t: f64, db: f64| Sample {
            calls: 100,
            db_bytes: Some(db),
            ..base(t)
        };
        e.eval(at(0.0, 200.0));
        let ev = e.eval(at(15.0, 200.0));
        assert!(firing(&ev, "db_size").is_some_and(|f| !f.repeat));
        let mut repeats = 0;
        for i in 2..10 {
            let ev = e.eval(at(i as f64 * 15.0, 200.0));
            repeats += ev.iter().filter(|x| x.repeat).count();
        }
        assert_eq!(repeats, 2, "every 60 s: at t=75 and t=135");
        // A counter that goes down (POST /metrics) skips the window: it does not even resolve db_size.
        let ev = e.eval(Sample {
            calls: 0,
            db_bytes: Some(0.0),
            ..base(150.0)
        });
        assert!(ev.is_empty(), "{ev:?}");
        // The next window is judged.
        let ev = e.eval(Sample {
            calls: 10,
            db_bytes: Some(0.0),
            ..base(165.0)
        });
        assert!(
            ev.iter()
                .any(|x| x.rule == "db_size" && x.status == "resolved"),
            "{ev:?}"
        );

        // Errors in the reset window do not count; in the next one they do.
        let mut e2 = Evaluator::new(rules, 60.0);
        e2.eval(Sample {
            calls: 100,
            ..base(0.0)
        });
        assert!(
            e2.eval(Sample {
                calls: 50,
                errors: 50,
                ..base(15.0)
            })
            .is_empty()
        );
        let ev = e2.eval(Sample {
            calls: 150,
            errors: 60,
            ..base(30.0)
        });
        assert!((firing(&ev, "error_rate").unwrap().value - 0.1).abs() < 1e-9);
    }

    #[test]
    fn no_measurement_neither_resolves_nor_fires() {
        let mut rules = default_rules();
        apply_overrides(&mut rules, r#"{"db_size": {"threshold": 100}}"#).unwrap();
        let mut e = Evaluator::new(rules, 3600.0);
        e.eval(Sample {
            db_bytes: Some(200.0),
            jobs_due: Some(5),
            oldest_due_ms: Some(0.0),
            disk_free: Some(0.05),
            ..base(0.0)
        });
        let ev = e.eval(Sample {
            db_bytes: Some(200.0),
            jobs_due: Some(5),
            oldest_due_ms: Some(0.0),
            disk_free: Some(0.05),
            ..base(15.0)
        });
        assert!(firing(&ev, "db_size").is_some() && firing(&ev, "disk_free").is_some());
        // The database and statvfs do not answer: nothing changes (they used to resolve with clearSecs 0).
        for i in 2..10 {
            let ev = e.eval(base(i as f64 * 15.0));
            assert!(ev.is_empty(), "{i}: {ev:?}");
        }
        assert_eq!(e.firing(150.0).len(), 2);
        // They come back healthy: now they do resolve.
        let ev = e.eval(Sample {
            db_bytes: Some(1.0),
            jobs_due: Some(0),
            oldest_due_ms: Some(0.0),
            disk_free: Some(0.5),
            ..base(165.0)
        });
        assert_eq!(
            ev.iter().filter(|x| x.status == "resolved").count(),
            2,
            "{ev:?}"
        );
        // A missing backup is very old but finite: the JSON carries it as a number.
        let big = Event {
            status: "firing",
            rule: "backup_stale",
            severity: Severity::Critical,
            tenant: None,
            value: MISSING_BACKUP_AGE,
            threshold: 93_600.0,
            unit: "s",
            title: "x",
            firing_for: 0.0,
            repeat: false,
        };
        assert!(big.json("d", chrono::Utc::now())["value"].is_number());
        assert!(finite(f64::INFINITY).is_null());
    }

    #[test]
    fn tls_with_secret() {
        assert!(need_tls("X", Some("http://hooks.example.com/a")).is_err());
        assert!(need_tls("X", Some("https://hooks.example.com/a")).is_ok());
        assert!(need_tls("X", Some("http://127.0.0.1:9000/a")).is_ok());
        assert!(need_tls("X", Some("http://localhost/a")).is_ok());
        assert!(need_tls("X", Some("http://[::1]:80/a")).is_ok());
        assert!(need_tls("X", None).is_ok());
    }

    #[test]
    fn email_requires_its_own_sender() {
        let to = vec!["ops@x.com".to_string()];
        assert_eq!(
            email_sender(&to, None).unwrap_err(),
            "VITRAL_ALERT_EMAIL_TO without VITRAL_ALERT_EMAIL_FROM"
        );
        assert_eq!(
            email_sender(&to, Some("Alerts <a@x.com>".into())).unwrap(),
            "Alerts <a@x.com>"
        );
        assert_eq!(email_sender(&[], None).unwrap(), "");
    }

    #[test]
    fn overrides_are_validated() {
        let mut rules = default_rules();
        assert!(apply_overrides(&mut rules, r#"{"nope": {}}"#).is_err());
        assert!(apply_overrides(&mut rules, r#"{"ack_p99": {"threshold": -1}}"#).is_err());
        assert!(apply_overrides(&mut rules, r#"{"ack_p99": {"thresold": 1}}"#).is_err());
        apply_overrides(
            &mut rules,
            r#"{"ack_p99": {"threshold": 250, "enabled": false}}"#,
        )
        .unwrap();
        let r = rules.iter().find(|r| r.id == "ack_p99").unwrap();
        assert_eq!((r.threshold, r.enabled), (250.0, false));
    }

    #[test]
    fn hmac_rfc4231_case_2() {
        assert_eq!(
            hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn email_is_ready() {
        let n = Notify {
            log: false,
            webhook: None,
            webhook_secret: None,
            email_to: vec!["ops@x.com".into()],
            email_from: "a@b.com".into(),
            email_url: None,
            email_token: None,
        };
        let ev = Event {
            status: "firing",
            rule: "ack_p99",
            severity: Severity::Critical,
            tenant: None,
            value: 412.0,
            threshold: 300.0,
            unit: "ms",
            title: "mutation ack p99",
            firing_for: 0.0,
            repeat: false,
        };
        let mail = email_payload(
            &n,
            "agency<1>",
            &[ev.json("agency<1>", chrono::Utc::now())],
        );
        assert_eq!(mail["to"][0], "ops@x.com");
        assert!(
            mail["subject"]
                .as_str()
                .unwrap()
                .contains("CRITICAL ack_p99"),
            "{mail}"
        );
        assert!(
            mail["subject"].as_str().unwrap().contains("412 ms"),
            "{mail}"
        );
        assert!(
            mail["html"].as_str().unwrap().contains("agency&lt;1&gt;"),
            "{mail}"
        );
    }
}
