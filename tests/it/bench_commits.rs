//! Micro-benchmark local (ignorado en CI): commits/s con muchos tenants confirmando en paralelo.
//! `cargo test --release --test it bench_commits:: -- --ignored --nocapture`
//! BENCH_TENANTS (64), BENCH_SECS (10).
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use vitral::harness::{self, TestServer, WsClient};
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore]
async fn commits_por_segundo_entre_tenants() {
    let tenants: usize = std::env::var("BENCH_TENANTS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(64);
    let secs: u64 = std::env::var("BENCH_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10);
    let server = TestServer::start(&harness::fixtures_dir().join("order"), false)
        .await
        .unwrap();
    let setup = WsClient::connect(&server.url).await.unwrap();
    for t in 0..tenants {
        let r = setup
            .mutate(
                &format!("c{t}"),
                "create",
                json!({"tenantId": format!("b-{t}")}),
            )
            .await
            .unwrap();
        assert_eq!(r["type"], "mutation_ok", "{r}");
    }
    let done = Arc::new(AtomicU64::new(0));
    let lat = Arc::new(std::sync::Mutex::new(Vec::new()));
    let until = Instant::now() + Duration::from_secs(secs);
    let mut tasks = Vec::new();
    for t in 0..tenants {
        let (url, done, lat) = (server.url.clone(), done.clone(), lat.clone());
        tasks.push(tokio::spawn(async move {
            let c = WsClient::connect(&url).await.unwrap();
            let mut i = 0u64;
            while Instant::now() < until {
                let at = Instant::now();
                let r = c
                    .mutate(
                        &format!("m{i}"),
                        "inc",
                        json!({"tenantId": format!("b-{t}")}),
                    )
                    .await
                    .unwrap();
                assert_eq!(r["type"], "mutation_ok", "{r}");
                lat.lock()
                    .unwrap()
                    .push(at.elapsed().as_secs_f64() * 1000.0);
                done.fetch_add(1, Ordering::Relaxed);
                i += 1;
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    let n = done.load(Ordering::Relaxed);
    let mut l = lat.lock().unwrap().clone();
    l.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p = |q: f64| l[((l.len() as f64 * q) as usize).min(l.len() - 1)];
    println!(
        "BENCH tenants={tenants} secs={secs} commits={n} commits/s={:.0} ack p50={:.1}ms p99={:.1}ms",
        n as f64 / secs as f64,
        p(0.5),
        p(0.99)
    );
    server.shutdown().await;
}
