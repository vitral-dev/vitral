//! `startup`: wall time and RSS to create a runtime, bare (as the engine does today) vs. with the
//! web extensions, with and without a V8 startup snapshot.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::time::Instant;

use deno_core::{JsRuntime, JsRuntimeForSnapshot, RuntimeOptions};
use serde_json::json;

use crate::bare_rt;
use crate::report::{self, ms, rss_kb, stats};
use crate::web::{self, Web, WebOpts};

const RUNS: usize = 30;
const POOL: usize = 8;

/// A live runtime (dropped with this value) and the V8 heap it uses right after creation.
struct Created {
    live: Live,
    heap_used: usize,
}

enum Live {
    Bare(Box<JsRuntime>),
    Web(Box<Web>),
}

impl Live {
    /// Used V8 heap after a forced GC: the as-created figure depends on when V8 last collected
    /// (a snapshot-booted isolate starts collected), so variants are compared after a GC too.
    fn heap_after_gc(&mut self) -> usize {
        let isolate = match self {
            Live::Bare(rt) => rt.v8_isolate(),
            Live::Web(w) => w.rt.v8_isolate(),
        };
        isolate.low_memory_notification();
        isolate.get_heap_statistics().used_heap_size()
    }
}

struct Variant {
    name: &'static str,
    create: Box<dyn Fn() -> Created>,
}

fn web_variant(opts: WebOpts) -> Box<dyn Fn() -> Created> {
    Box::new(move || {
        let mut w = Web::new(&opts);
        let heap_used = w.heap().0;
        Created {
            live: Live::Web(Box::new(w)),
            heap_used,
        }
    })
}

/// Next to the running binary, i.e. inside the cargo target directory, never in a shared temp dir.
fn snapshot_path() -> std::path::PathBuf {
    std::env::current_exe()
        .expect("exe")
        .with_file_name("vitral-spike-web.snapshot")
}

/// `snapshot-build`: runs in its own process, as a `build.rs` would. V8 aborts if a process that
/// created a snapshot goes on to create regular isolates.
pub fn snapshot_build() {
    let tokio = web::tokio_rt();
    let _enter = tokio.enter();
    let mut rt = JsRuntimeForSnapshot::new(RuntimeOptions {
        extensions: web::extensions(&WebOpts::default()),
        ..Default::default()
    });
    // Pre-evaluate every lazy script except deno_crypto's: it creates cppgc objects while loading and
    // those cannot be created in a snapshot builder (panic at deno_core cppgc.rs:84). Its source
    // is passed as a residual lazy script when the snapshot is loaded (see `crypto_residual`).
    rt.execute_script("touch.js", r#"globalThis.__vitral_ctl.touchAll({ skip: ["Crypto", "CryptoKey", "SubtleCrypto", "crypto"] })"#).expect("touch all");
    // `create_new` (O_EXCL) plus O_NOFOLLOW: never write through a symlink or over an existing file.
    // The parent removes any old file before spawning this process.
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(snapshot_path())
        .expect("create snapshot file");
    f.write_all(&rt.snapshot()).expect("write snapshot");
}

/// Source of `deno_crypto/00_crypto.js` from the cargo registry, leaked for `residual_lazy_js_sources`.
fn crypto_residual() -> &'static [(&'static str, &'static str)] {
    let home = std::env::var("CARGO_HOME")
        .unwrap_or_else(|_| format!("{}/.cargo", std::env::var("HOME").expect("HOME")));
    let src = std::fs::read_dir(format!("{home}/registry/src"))
        .expect("cargo registry")
        .flatten()
        .map(|d| d.path().join("deno_crypto-0.273.0/00_crypto.js"))
        .find(|p| p.exists())
        .expect("deno_crypto source in the cargo registry");
    let text: &'static str = Box::leak(
        std::fs::read_to_string(src)
            .expect("read 00_crypto.js")
            .into_boxed_str(),
    );
    Box::leak(Box::new([("ext:deno_crypto/00_crypto.js", text)]))
}

/// Builds the snapshot in a child process and loads it.
fn load_snapshot() -> (&'static [u8], f64) {
    // `remove_file` unlinks a symlink itself and never follows it.
    let _ = std::fs::remove_file(snapshot_path());
    let t = Instant::now();
    let status = std::process::Command::new(std::env::current_exe().expect("exe"))
        .arg("snapshot-build")
        .status()
        .expect("spawn snapshot-build");
    assert!(status.success(), "snapshot-build failed");
    let build_ms = ms(t.elapsed());
    let bytes = std::fs::read(snapshot_path()).expect("read snapshot");
    let _ = std::fs::remove_file(snapshot_path());
    (Box::leak(bytes.into_boxed_slice()), build_ms)
}

pub fn run() {
    let tokio = web::tokio_rt();
    let _enter = tokio.enter();

    let (snapshot, snapshot_build_ms) = load_snapshot();
    println!(
        "snapshot built in a child process in {snapshot_build_ms:.0} ms (includes process start), {} KiB\n",
        snapshot.len() / 1024
    );
    report::record(
        "startup",
        json!({"variant": "snapshot-build", "ms": snapshot_build_ms, "bytes": snapshot.len()}),
    );

    let snapshot_opts = WebOpts {
        startup_snapshot: Some(snapshot),
        residual: crypto_residual(),
        ..Default::default()
    };
    let variants = vec![
        Variant {
            name: "bare (engine today)",
            create: Box::new(|| {
                // The near-heap-limit callback owns its own clone of the flag.
                let (mut rt, _oom) = bare_rt::new_runtime();
                let heap_used = rt.v8_isolate().get_heap_statistics().used_heap_size();
                Created {
                    live: Live::Bare(Box::new(rt)),
                    heap_used,
                }
            }),
        },
        Variant {
            name: "web, lazy globals",
            create: web_variant(WebOpts::default()),
        },
        Variant {
            name: "web, all globals touched",
            create: web_variant(WebOpts {
                eager: true,
                ..Default::default()
            }),
        },
        Variant {
            name: "web + V8 snapshot (all but deno_crypto pre-evaluated)",
            create: web_variant(snapshot_opts.clone()),
        },
    ];

    // The snapshot-booted isolate must behave like the others.
    let check = Web::new(&snapshot_opts).eval(
        "snapshot-check.js",
        "JSON.stringify([new URL('http://a/b').pathname, new TextEncoder().encode('é').length, typeof crypto.randomUUID(), new Request('http://a').method, typeof fetch])",
    );
    println!("snapshot-booted isolate check: {check:?}\n");

    let mut rows = vec![];
    for v in &variants {
        drop((v.create)()); // warm-up: one-time V8 / allocator initialisation
        let (mut times, mut rss, mut drops, mut heaps) = (vec![], vec![], vec![], vec![]);
        for _ in 0..RUNS {
            let before = rss_kb();
            let t = Instant::now();
            let rt = (v.create)();
            times.push(ms(t.elapsed()));
            heaps.push(rt.heap_used as f64 / 1048576.0);
            rss.push(rss_kb().saturating_sub(before) as f64);
            let t = Instant::now();
            drop(rt);
            drops.push(ms(t.elapsed()));
        }
        // Heap after a forced GC, in extra runs so the GC does not touch the timings above.
        let heaps_gc: Vec<f64> = (0..5)
            .map(|_| {
                let mut c = (v.create)();
                c.live.heap_after_gc() as f64 / 1048576.0
            })
            .collect();
        // POOL runtimes alive at once: RSS per isolate in a pool.
        let before = rss_kb();
        let mut pool: Vec<_> = (0..POOL).map(|_| (v.create)()).collect();
        let per_isolate = rss_kb().saturating_sub(before) as f64 / POOL as f64;
        // Isolates sharing a thread must be dropped last-in first-out (the engine uses one thread each).
        while let Some(rt) = pool.pop() {
            drop(rt);
        }
        let (st, sr, sd, sh) = (stats(&times), stats(&rss), stats(&drops), stats(&heaps));
        let sg = stats(&heaps_gc);
        rows.push(vec![
            v.name.to_string(),
            format!("{:.1}", st.median),
            format!("{:.1}", st.p95),
            format!("{:.2}", sh.median),
            format!("{:.2}", sg.median),
            format!("{:.0}", sr.median),
            format!("{:.0}", per_isolate),
            format!("{:.1}", sd.median),
        ]);
        report::record(
            "startup",
            json!({"variant": v.name, "create_ms": st.json(), "v8_heap_used_mib": sh.json(), "v8_heap_used_after_gc_mib": sg.json(), "rss_delta_kb": sr.json(), "rss_per_isolate_in_pool_kb": per_isolate, "drop_ms": sd.json(), "runs": RUNS, "pool": POOL}),
        );
    }
    report::table(
        &[
            "variant",
            "create ms p50",
            "p95",
            "V8 heap MiB as created",
            "after GC",
            "RSS Δ KiB p50",
            "RSS/isolate x8 KiB",
            "drop ms p50",
        ],
        &rows,
    );
}
