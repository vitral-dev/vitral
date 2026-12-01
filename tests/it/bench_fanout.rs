//! Local micro-benchmark (ignored in CI): fan-out with many tenants, subscribers and writers.
//! `cargo test --release --test it bench_fanout:: -- --ignored --nocapture` (run it alone: it resets
//! the process metrics).
//! BENCH_TENANTS (50), BENCH_SUBS subscribers per tenant (4), BENCH_RATE incs/s per tenant (4),
//! BENCH_SECS (30). Measures ack -> visible to a subscriber (client), commit -> send (/metrics),
//! process CPU, and the sequencer and fan-out counters.
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use vitral::harness::{self, TestServer, WsClient};
use serde_json::{Value, json};

fn env(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

fn cpu_secs() -> f64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
    let rest = &stat[stat.rfind(')').unwrap() + 2..];
    let f: Vec<&str> = rest.split_whitespace().collect();
    (f[11].parse::<f64>().unwrap() + f[12].parse::<f64>().unwrap()) / 100.0
}

fn hist_total(h: &Value) -> Value {
    // ByPath: sum the counts and take the worst p99 across paths.
    match h.get("count") {
        Some(_) => h.clone(),
        None => {
            let o = h.as_object().unwrap();
            let count: u64 = o.values().map(|p| p["count"].as_u64().unwrap_or(0)).sum();
            let p99 = o.values().map(|p| p["p99_ms"].as_f64().unwrap_or(0.0)).fold(0.0, f64::max);
            json!({"count": count, "p99_ms": p99})
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore]
async fn fanout_with_many_tenants() {
    let tenants = env("BENCH_TENANTS", 50) as usize;
    let subs = env("BENCH_SUBS", 4) as usize;
    let rate = env("BENCH_RATE", 4);
    let secs = env("BENCH_SECS", 30);
    let server = TestServer::start(&harness::fixtures_dir().join("order"), false).await.unwrap();
    let setup = WsClient::connect(&server.url).await.unwrap();
    for t in 0..tenants {
        let r = setup.mutate(&format!("c{t}"), "create", json!({"tenantId": format!("f-{t}")})).await.unwrap();
        assert_eq!(r["type"], "mutation_ok", "{r}");
    }
    // Subscribers: the first one for each tenant is the observer being measured.
    let mut observers = Vec::new();
    let mut keep = Vec::new();
    for t in 0..tenants {
        for s in 0..subs {
            let c = WsClient::connect(&server.url).await.unwrap();
            c.subscribe("s", "count", json!({"tenantId": format!("f-{t}")})).await.unwrap();
            if s == 0 { observers.push(Arc::new(c)) } else { keep.push(c) }
        }
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    vitral::metrics::reset();
    let cpu0 = cpu_secs();
    let started = Instant::now();
    let until = started + Duration::from_secs(secs);
    let lat = Arc::new(Mutex::new(Vec::<f64>::new()));
    let acks = Arc::new(Mutex::new(Vec::<f64>::new()));
    let mut tasks = Vec::new();
    for (t, obs) in observers.iter().enumerate() {
        let (url, obs, lat, acks) = (server.url.clone(), obs.clone(), lat.clone(), acks.clone());
        tasks.push(tokio::spawn(async move {
            let c = WsClient::connect(&url).await.unwrap();
            let period = Duration::from_millis(1000 / rate);
            let mut next = Instant::now() + Duration::from_millis((t as u64 * 37) % period.as_millis() as u64);
            let mut i = 0u64;
            while Instant::now() < until {
                tokio::time::sleep_until(next.into()).await;
                next += period;
                let at = Instant::now();
                let r = c.mutate(&format!("m{i}"), "inc", json!({"tenantId": format!("f-{t}")})).await.unwrap();
                assert_eq!(r["type"], "mutation_ok", "{r}");
                acks.lock().unwrap().push(at.elapsed().as_secs_f64() * 1000.0);
                let want = harness::as_i64(&r["commit"]);
                let acked = Instant::now();
                // ack -> the observer receives a result with commit >= the ack's.
                loop {
                    let seen = obs.results("s").last().map(|m| harness::as_i64(&m["commit"])).unwrap_or(0);
                    if seen >= want {
                        lat.lock().unwrap().push(acked.elapsed().as_secs_f64() * 1000.0);
                        break;
                    }
                    if acked.elapsed() > Duration::from_secs(10) {
                        lat.lock().unwrap().push(10_000.0);
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                i += 1;
            }
            i
        }));
    }
    let mut n = 0;
    for task in tasks {
        n += task.await.unwrap();
    }
    let wall = started.elapsed().as_secs_f64();
    let cpu = (cpu_secs() - cpu0) / wall * 100.0;
    let m = vitral::metrics::snapshot(json!({}));
    let q = |v: &Mutex<Vec<f64>>, p: f64| {
        let mut l = v.lock().unwrap().clone();
        l.sort_by(|a, b| a.partial_cmp(b).unwrap());
        l[((l.len() as f64 * p) as usize).min(l.len() - 1)]
    };
    let c = &m["counters"];
    println!(
        "BENCH_FANOUT tenants={tenants} subs={subs} rate={rate}/s secs={secs} muts={n} mut/s={:.0} \
         ack p50={:.1} p99={:.1} visible p50={:.1} p99={:.1} ms | delivery {} | cpu={cpu:.0}% \
         reruns={} shared={} warm hit/miss={}/{} drains={} drain_commits={} \
         saw_unnumbered={} pass_now={} reread={} seq_passes={} seq_rows={} settle {} pass {}",
        n as f64 / wall,
        q(&acks, 0.5), q(&acks, 0.99), q(&lat, 0.5), q(&lat, 0.99),
        m["delivery"], c["fanout_reruns"], c["fanout_shared"], c["warm_hit"], c["warm_miss"],
        c["drains"], c["drain_commits"], c["query_saw_unnumbered"], c["query_pass_now"],
        c["query_reread_unnumbered"], c["seq_passes"], c["seq_pass_rows"],
        hist_total(&m["settle_wait"]), hist_total(&m["seq_pass"]),
    );
    drop(keep);
    server.shutdown().await;
}
