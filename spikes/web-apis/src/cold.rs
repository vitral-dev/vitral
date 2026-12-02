//! `cold <bundle.js> [--runs N]`: evaluate an SDK bundle in fresh isolates (128 MiB heap cap).

use std::time::Instant;

use serde_json::json;

use crate::report::{self, ms, rss_kb, stats};
use crate::web::{self, Web, WebOpts};

pub struct ColdRun {
    pub eval_ms: f64,
    pub second_eval_ms: Option<f64>,
    pub heap_used: usize,
    pub heap_total: usize,
    pub heap_used_gc: usize,
    pub heap_total_gc: usize,
    pub rss_delta_kb: u64,
    pub hit_cap: bool,
    pub error: Option<String>,
}

/// One fresh isolate, one evaluation of `source`.
pub fn cold_once(source: &str, opts: &WebOpts) -> ColdRun {
    let mut web = Web::new(opts);
    let rss0 = rss_kb();
    let t = Instant::now();
    let first = web.rt.execute_script("bundle.js", source.to_string());
    let eval_ms = ms(t.elapsed());
    let error = first.err().map(|e| e.to_string());
    let (heap_used, heap_total) = web.heap();
    let rss_delta_kb = rss_kb().saturating_sub(rss0);
    web.force_gc();
    let (heap_used_gc, heap_total_gc) = web.heap();
    let second_eval_ms = if error.is_none() {
        let t = Instant::now();
        web.rt
            .execute_script("bundle.js", source.to_string())
            .ok()
            .map(|_| ms(t.elapsed()))
    } else {
        None
    };
    ColdRun {
        eval_ms,
        second_eval_ms,
        heap_used,
        heap_total,
        heap_used_gc,
        heap_total_gc,
        rss_delta_kb,
        hit_cap: web.out_of_memory(),
        error,
    }
}

pub fn run(args: &[String]) {
    let Some(path) = args.first() else {
        eprintln!("usage: cold <bundle.js> [--runs N]");
        std::process::exit(2);
    };
    let runs = args
        .iter()
        .position(|a| a == "--runs")
        .and_then(|i| args.get(i + 1))
        .and_then(|n| n.parse().ok())
        .unwrap_or(15usize);
    let source = std::fs::read_to_string(path).expect("read bundle");
    let name = std::path::Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("bundle")
        .to_string();

    let tokio = web::tokio_rt();
    let _enter = tokio.enter();
    drop(Web::new(&WebOpts::default())); // warm-up
    let results: Vec<ColdRun> = (0..runs)
        .map(|_| cold_once(&source, &WebOpts::default()))
        .collect();
    if let Some(e) = results.iter().find_map(|r| r.error.as_ref()) {
        println!("{name}: evaluation failed: {e}");
        report::record("cold", json!({"bundle": name, "error": e}));
        return;
    }
    let col = |f: fn(&ColdRun) -> f64| results.iter().map(f).collect::<Vec<_>>();
    let eval = stats(&col(|r| r.eval_ms));
    let used = stats(&col(|r| r.heap_used as f64 / 1048576.0));
    let total = stats(&col(|r| r.heap_total as f64 / 1048576.0));
    let used_gc = stats(&col(|r| r.heap_used_gc as f64 / 1048576.0));
    let total_gc = stats(&col(|r| r.heap_total_gc as f64 / 1048576.0));
    let rss = stats(&col(|r| r.rss_delta_kb as f64));
    let second = stats(
        &results
            .iter()
            .filter_map(|r| r.second_eval_ms)
            .collect::<Vec<_>>(),
    );
    let capped = results.iter().filter(|r| r.hit_cap).count();
    report::table(
        &[
            "bundle",
            "bytes",
            "runs",
            "eval ms p50",
            "p95",
            "heap used MiB",
            "heap total MiB",
            "used after GC",
            "total after GC",
            "RSS Δ KiB p50",
            "hit cap",
            "2nd eval ms p50",
        ],
        &[vec![
            name.clone(),
            source.len().to_string(),
            runs.to_string(),
            format!("{:.1}", eval.median),
            format!("{:.1}", eval.p95),
            format!("{:.1}", used.median),
            format!("{:.1}", total.median),
            format!("{:.1}", used_gc.median),
            format!("{:.1}", total_gc.median),
            format!("{:.0}", rss.median),
            format!("{capped}/{runs}"),
            format!("{:.1}", second.median),
        ]],
    );
    report::record(
        "cold",
        json!({
            "bundle": name, "bytes": source.len(), "runs": runs, "eval_ms": eval.json(),
            "heap_used_mib": used.json(), "heap_total_mib": total.json(),
            "heap_used_after_gc_mib": used_gc.json(), "heap_total_after_gc_mib": total_gc.json(),
            "rss_delta_kb": rss.json(), "hit_heap_cap": capped, "second_eval_ms": second.json(),
        }),
    );
}
