//! `churn`: a small seeded simulation of a web-isolate pool serving two units (two SDK bundles),
//! fed with measured costs. It compares dispatchers: naive (earliest-free isolate), warm-affinity
//! (min completion time, counting the cost of loading a bundle) and a static partition by unit.

use std::time::Instant;

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use serde_json::json;

use crate::cold::cold_once;
use crate::report::{self, ms, stats};
use crate::web::{self, Web, WebOpts};

#[derive(Clone, Copy, PartialEq)]
enum Policy {
    Naive,
    Affinity,
    Partition,
}

struct Result_ {
    misses: usize,
    recycles: usize,
    added_ms: f64,
    mean_ms: f64,
    p95_ms: f64,
}

/// `held[i]`: which unit isolate `i` has loaded (a loaded isolate serves only that unit; changing
/// unit means recycling it: create + eval).
fn simulate(
    policy: Policy,
    n: usize,
    calls: &[(f64, usize)],
    service_ms: f64,
    eval: [f64; 2],
    create_ms: f64,
    split: usize,
) -> Result_ {
    let mut free_at = vec![0.0f64; n];
    let mut held: Vec<Option<usize>> = vec![None; n];
    let (mut misses, mut recycles, mut added) = (0, 0, 0.0);
    let mut latencies = vec![];
    for &(arrival, unit) in calls {
        let cost = |i: usize| match held[i] {
            Some(u) if u == unit => 0.0,
            Some(_) => create_ms + eval[unit],
            None => eval[unit],
        };
        let candidates: Vec<usize> = match policy {
            Policy::Partition => (0..n).filter(|&i| (i < split) == (unit == 0)).collect(),
            _ => (0..n).collect(),
        };
        let pick = match policy {
            Policy::Naive => *candidates
                .iter()
                .min_by(|&&a, &&b| free_at[a].total_cmp(&free_at[b]))
                .expect("pool"),
            _ => *candidates
                .iter()
                .min_by(|&&a, &&b| {
                    let fa = free_at[a].max(arrival) + cost(a);
                    let fb = free_at[b].max(arrival) + cost(b);
                    fa.total_cmp(&fb)
                })
                .expect("pool"),
        };
        let c = cost(pick);
        if c > 0.0 {
            misses += 1;
            if held[pick].is_some() {
                recycles += 1;
            }
            added += c;
        }
        let start = free_at[pick].max(arrival);
        free_at[pick] = start + c + service_ms;
        held[pick] = Some(unit);
        latencies.push(free_at[pick] - arrival);
    }
    let s = stats(&latencies);
    Result_ {
        misses,
        recycles,
        added_ms: added,
        mean_ms: latencies.iter().sum::<f64>() / latencies.len() as f64,
        p95_ms: s.p95,
    }
}

pub fn run(args: &[String]) {
    let arg = |name: &str, default: usize| {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    };
    let (n, ncalls, seed) = (
        arg("--isolates", 8),
        arg("--calls", 20000),
        arg("--seed", 42) as u64,
    );
    let service_ms = 25.0;

    let tokio = web::tokio_rt();
    let _enter = tokio.enter();
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/bundles/out");
    let load = |name: &str| {
        std::fs::read_to_string(format!("{dir}/{name}.js"))
            .unwrap_or_else(|e| panic!("bundle {name}: {e} (run bundles/build.sh)"))
    };
    let sources = [load("stripe"), load("openai")];
    drop(Web::new(&WebOpts::default()));
    let eval: Vec<f64> = sources
        .iter()
        .map(|s| {
            stats(
                &(0..7)
                    .map(|_| cold_once(s, &WebOpts::default()).eval_ms)
                    .collect::<Vec<_>>(),
            )
            .median
        })
        .collect();
    let create = stats(
        &(0..15)
            .map(|_| {
                let t = Instant::now();
                let w = Web::new(&WebOpts::default());
                let c = ms(t.elapsed());
                drop(w);
                c
            })
            .collect::<Vec<_>>(),
    )
    .median;
    println!(
        "measured: stripe eval {:.1} ms, openai eval {:.1} ms, isolate create {create:.1} ms; service {service_ms} ms, {n} isolates, {ncalls} calls, seed {seed}\n",
        eval[0], eval[1]
    );
    let eval = [eval[0], eval[1]];

    let mut rows = vec![];
    for (mix_name, p0, split_for) in [
        ("50/50", 0.5, 0.5),
        ("90/10", 0.9, 0.9),
        ("90/10, split sized for 50/50", 0.9, 0.5),
    ] {
        for rho in [0.5, 0.9] {
            // Poisson arrivals with rate = rho * n / service.
            let mut rng = StdRng::seed_from_u64(seed);
            let rate = rho * n as f64 / service_ms;
            let mut t = 0.0;
            let calls: Vec<(f64, usize)> = (0..ncalls)
                .map(|_| {
                    t += -rng.r#gen::<f64>().max(1e-12).ln() / rate;
                    (t, usize::from(rng.r#gen::<f64>() >= p0))
                })
                .collect();
            let split = ((n as f64 * split_for).round() as usize).clamp(1, n - 1);
            for (name, policy) in [
                ("naive", Policy::Naive),
                ("warm-affinity", Policy::Affinity),
                ("partition", Policy::Partition),
            ] {
                let r = simulate(policy, n, &calls, service_ms, eval, create, split);
                rows.push(vec![
                    mix_name.to_string(),
                    format!("{rho}"),
                    name.to_string(),
                    r.misses.to_string(),
                    r.recycles.to_string(),
                    format!("{:.0}", r.added_ms),
                    format!("{:.1}", r.added_ms / ncalls as f64),
                    format!("{:.1}", r.mean_ms),
                    format!("{:.1}", r.p95_ms),
                ]);
                report::record(
                    "churn",
                    json!({"mix": mix_name, "utilization": rho, "dispatcher": name, "isolates": n, "calls": ncalls, "seed": seed,
                           "cold_evals": r.misses, "recycles": r.recycles, "added_ms_total": r.added_ms, "added_ms_per_call": r.added_ms / ncalls as f64,
                           "latency_mean_ms": r.mean_ms, "latency_p95_ms": r.p95_ms,
                           "measured": {"eval_ms": eval, "create_ms": create, "service_ms": service_ms}}),
                );
            }
        }
    }
    report::table(
        &[
            "mix",
            "util",
            "dispatcher",
            "cold evals",
            "of which recycles",
            "added ms total",
            "added ms/call",
            "latency mean ms",
            "p95 ms",
        ],
        &rows,
    );
}
