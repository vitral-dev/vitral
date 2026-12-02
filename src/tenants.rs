//! Per-tenant (subaccount) usage: calls, engine errors, and busy time. Used to see which
//! tenant is loading the deployment (`/metrics` → `tenants`, `tenant_hot_spot` alert).
//!
//! Recording costs a read lock and a few atomics. `tenantId` comes from the arguments
//! (or from a scoped server key), so it is not access control and is chosen by the
//! caller: the map has a cap (`VITRAL_TENANT_METER_MAX`) and anything past that is counted together
//! in `OTHERS`, so invented tenants cannot grow memory without bound.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, RwLock};
use std::time::Instant;

use serde_json::{Value, json};

/// Calls without a tenant (a project-wide key without `tenantId`, an anonymous httpAction).
pub const NONE: &str = "(no tenant)";
/// Tenants that no longer fit in the map. The label value stays as is: docs and dashboards use it.
pub const OTHERS: &str = "(otros)";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    Query = 0,
    Mutation = 1,
    Subscribe = 2,
    Http = 3,
    Action = 4,
}
const CLASSES: usize = 5;
const CLASS_NAMES: [&str; CLASSES] = ["query", "mutation", "subscribe", "http", "action"];

#[derive(Default)]
pub struct Usage {
    calls: [AtomicU64; CLASSES],
    errors: AtomicU64,
    busy_us: AtomicU64,
    /// Tenant limits (`quota.rs`).
    pub quota: crate::quota::TenantQuota,
}

impl Usage {
    pub fn calls(&self) -> u64 {
        self.calls.iter().map(|c| c.load(Ordering::Relaxed)).sum()
    }
    pub fn busy_us(&self) -> u64 {
        self.busy_us.load(Ordering::Relaxed)
    }
    fn json(&self) -> Value {
        let by: serde_json::Map<String, Value> = CLASS_NAMES
            .iter()
            .zip(self.calls.iter())
            .map(|(n, c)| (n.to_string(), json!(c.load(Ordering::Relaxed))))
            .collect();
        json!({
            "calls": self.calls(),
            "by_class": by,
            "errors": self.errors.load(Ordering::Relaxed),
            "busy_ms": self.busy_us() as f64 / 1000.0,
            "quota": self.quota.json(),
        })
    }
}

static METER: LazyLock<RwLock<HashMap<String, Arc<Usage>>>> = LazyLock::new(Default::default);

static CAP: LazyLock<usize> =
    LazyLock::new(|| crate::limits::env_usize("VITRAL_TENANT_METER_MAX", 10_000));

/// Ids longer than this (the same limit a key allows) are counted under `OTHERS`.
pub const MAX_TENANT_LEN: usize = 64;

/// The tenant of a call: the scoped server key's tenant if there is one, otherwise `args.tenantId`.
pub fn tenant_of<'a>(args: &'a Value, server_scope: Option<&'a str>) -> &'a str {
    if let Some(scope) = server_scope {
        return scope;
    }
    match args.get("tenantId").and_then(Value::as_str) {
        Some(t) if !t.is_empty() => t,
        _ => NONE,
    }
}

fn meter_key(tenant: &str) -> &str {
    if tenant.len() > MAX_TENANT_LEN {
        OTHERS
    } else {
        tenant
    }
}

/// Tenant counter (created if missing, up to the cap).
pub fn usage(tenant: &str) -> Arc<Usage> {
    let tenant = meter_key(tenant);
    {
        let map = METER.read().unwrap_or_else(|e| e.into_inner());
        if let Some(found) = map.get(tenant) {
            return found.clone();
        }
        // Map is full: new tenants go to `OTHERS` without taking the write lock.
        if map.len() >= *CAP
            && let Some(others) = map.get(OTHERS)
        {
            return others.clone();
        }
    }
    let mut map = METER.write().unwrap_or_else(|e| e.into_inner());
    if let Some(found) = map.get(tenant) {
        return found.clone();
    }
    let key = if map.len() >= *CAP { OTHERS } else { tenant };
    map.entry(key.to_string()).or_default().clone()
}

/// An existing counter. Does not insert: looking up an unknown tenant does not take a slot under the cap.
pub fn tracked(tenant: &str) -> Option<Arc<Usage>> {
    let tenant = meter_key(tenant);
    METER
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(tenant)
        .cloned()
}

/// Busy time without a client call (re-runs from subscription fan-out).
pub fn add_busy(tenant: &str, took: std::time::Duration) {
    let us = took.as_micros().min(u64::MAX as u128) as u64;
    usage(tenant).busy_us.fetch_add(us, Ordering::Relaxed);
}

/// A call in progress. `end` closes it; if it is dropped without `end` (cancelled) it counts as done without error.
pub struct Call {
    usage: Arc<Usage>,
    start: Instant,
    done: bool,
}

impl Call {
    pub fn begin(tenant: &str, class: Class) -> Self {
        let usage = usage(tenant);
        usage.calls[class as usize].fetch_add(1, Ordering::Relaxed);
        crate::metrics::bump(crate::metrics::Counter::ClientCalls, 1);
        Self {
            usage,
            start: Instant::now(),
            done: false,
        }
    }

    pub fn usage(&self) -> &Arc<Usage> {
        &self.usage
    }

    /// `engine_error`: the engine failed (not the caller).
    pub fn end(mut self, engine_error: bool) {
        self.finish(engine_error);
    }

    fn finish(&mut self, engine_error: bool) {
        if self.done {
            return;
        }
        self.done = true;
        let us = self.start.elapsed().as_micros().min(u64::MAX as u128) as u64;
        self.usage.busy_us.fetch_add(us, Ordering::Relaxed);
        if engine_error {
            self.usage.errors.fetch_add(1, Ordering::Relaxed);
            crate::metrics::bump(crate::metrics::Counter::ClientErrors, 1);
        }
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        self.finish(false);
    }
}

/// (tenant, calls, busy µs, limit rejections) for every tenant, for alerts.
pub fn totals() -> Vec<(String, u64, u64, u64)> {
    METER
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|(t, u)| (t.clone(), u.calls(), u.busy_us(), u.quota.limited_total()))
        .collect()
}

pub fn all() -> Vec<(String, Arc<Usage>)> {
    METER
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|(t, u)| (t.clone(), u.clone()))
        .collect()
}

/// The `n` tenants with the most busy time, plus how many are tracked.
pub fn snapshot(n: usize) -> Value {
    let map = METER.read().unwrap_or_else(|e| e.into_inner());
    let mut all: Vec<(&String, &Arc<Usage>)> = map.iter().collect();
    all.sort_by_key(|(_, u)| std::cmp::Reverse(u.busy_us()));
    let top: serde_json::Map<String, Value> = all
        .iter()
        .take(n)
        .map(|(t, u)| (t.to_string(), u.json()))
        .collect();
    json!({ "tracked": map.len(), "top": top })
}

/// Resets usage to zero (not the limits: live subscriptions and connections stay counted).
pub fn reset() {
    for u in METER.read().unwrap_or_else(|e| e.into_inner()).values() {
        u.calls.iter().for_each(|c| c.store(0, Ordering::Relaxed));
        u.errors.store(0, Ordering::Relaxed);
        u.busy_us.store(0, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_tenant_wins_over_argument_tenant() {
        let args = json!({"tenantId": "a"});
        assert_eq!(tenant_of(&args, Some("k")), "k");
        assert_eq!(tenant_of(&args, None), "a");
        assert_eq!(tenant_of(&json!({"tenantId": ""}), None), NONE);
        assert_eq!(tenant_of(&json!({"tenantId": 3}), None), NONE);
    }

    #[test]
    fn counts_calls_errors_and_time() {
        let t = "tenants-test-unique";
        Call::begin(t, Class::Query).end(false);
        Call::begin(t, Class::Mutation).end(true);
        drop(Call::begin(t, Class::Mutation));
        let u = usage(t);
        assert_eq!(u.calls(), 3);
        assert_eq!(u.errors.load(Ordering::Relaxed), 1);
    }
}
