//! `cleanup`: what a call leaves behind (timeout, interval, in-flight fetch) and how the engine
//! can get rid of it: (1) cancel in place, (2) recycle the isolate. Plus the check that V8's
//! continuation-preserved embedder data carries a per-call token through async continuations.

use std::time::{Duration, Instant};

use deno_core::v8;
use serde_json::json;

use crate::guard;
use crate::mock::{Mock, Reply};
use crate::report::{self, ms};
use crate::web::{self, Web, WebOpts};

fn mock() -> Mock {
    Mock::start(|req, _| {
        if req.path == "/slow" {
            Reply::Hang
        } else {
            Reply::text("pong")
        }
    })
}

/// The "call": leaves a pending timeout, interval and fetch, then returns.
fn call_script(m: &Mock) -> String {
    format!(
        "globalThis.__ev = []; \
         setTimeout(() => {{ __ev.push('timeout'); fetch('http://{a}/ping-timeout'); }}, 400); \
         setInterval(() => {{ __ev.push('interval'); fetch('http://{a}/ping-interval'); }}, 150); \
         fetch('http://{a}/slow').then(() => __ev.push('fetch-ok'), e => __ev.push('fetch-err:' + e.name)); 'returned'",
        a = m.addr
    )
}

async fn wait_until(limit: Duration, mut cond: impl FnMut() -> bool) -> Option<f64> {
    let t = Instant::now();
    while t.elapsed() < limit {
        if cond() {
            return Some(ms(t.elapsed()));
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    None
}

async fn start_call(web: &mut Web, m: &Mock) {
    web.eval("call.js", call_script(m)).expect("call");
    // Let the engine send the slow request, then "return from the call".
    let seen = wait_until(Duration::from_secs(3), || {
        m.requests().iter().any(|r| r.path == "/slow")
    });
    tokio::select! { _ = web.drain(Duration::from_secs(3)) => {}, _ = seen => {} }
    assert!(
        m.requests().iter().any(|r| r.path == "/slow"),
        "slow request reached the mock"
    );
}

pub fn run() {
    guard::allow_loopback(true);
    let tokio = web::tokio_rt();
    let _enter = tokio.enter();
    let mut rows: Vec<Vec<String>> = vec![];
    let mut add = |what: &str, value: String, detail: &str| {
        rows.push(vec![what.into(), value.clone(), detail.into()]);
        report::record(
            "cleanup",
            json!({"what": what, "value": value, "detail": detail}),
        );
    };

    // (1) cancel in place
    let (cancel_ms, closed_ms, quiet_ms, reused, leftovers) = tokio.block_on(async {
        let m = mock();
        let mut web = Web::new(&WebOpts::default());
        start_call(&mut web, &m).await;
        let before = web.ctl_call("pending", json!(null));
        let t = Instant::now();
        let cancelled = web.ctl_call("cancelAll", json!(null));
        let cancel_ms = ms(t.elapsed());
        let closed = wait_until(Duration::from_secs(3), || !m.hang_closed.lock().expect("lock").is_empty()).await;
        let t = Instant::now();
        let quiet = web.drain(Duration::from_secs(3)).await;
        let quiet_ms = ms(t.elapsed());
        // Past both timers' deadlines: nothing may fire.
        tokio::time::sleep(Duration::from_millis(700)).await;
        web.drain(Duration::from_millis(200)).await;
        let events = web.eval("ev.js", "JSON.stringify(__ev)").expect("events");
        let pings = m.requests().iter().filter(|r| r.path.starts_with("/ping")).count();
        let reused = web
            .eval_async("reuse.js", format!("fetch('http://{}/ping-reuse').then(r => r.text())", m.addr), Duration::from_secs(5))
            .await;
        println!("(1) pending before cancel: {before}; cancelAll reported {cancelled}; events after: {events}; pings: {pings}; drained: {quiet}");
        (cancel_ms, closed, quiet_ms, reused, (events, pings))
    });
    add(
        "cancel in place: cancelAll() time",
        format!("{cancel_ms:.2} ms"),
        "clears timers, aborts the in-flight fetch",
    );
    add(
        "cancel in place: slow socket closed at mock",
        closed_ms.map_or("never".into(), |v| format!("{v:.0} ms after cancel")),
        "AbortController -> CancelHandle drops the request future",
    );
    add(
        "cancel in place: event loop quiescent",
        format!("{quiet_ms:.1} ms"),
        "run_event_loop returns once nothing is pending",
    );
    add(
        "cancel in place: callbacks run afterwards",
        format!("events={} pings={}", leftovers.0, leftovers.1),
        "only fetch-err:AbortError expected, 0 pings",
    );
    add(
        "cancel in place: isolate still usable",
        format!("{reused:?}"),
        "a new fetch in the same isolate after cancelAll",
    );
    add(
        "cancel in place: globals the call wrote",
        format!("__ev still defined: {}", leftovers.0),
        "cancelAll stops pending async work only; state written to globals stays (the engine's RESET_JS is not applied here)",
    );

    // (1b) timers deno_web creates for itself are not the glue's wrappers
    let sig_fired = tokio.block_on(async {
        let mut web = Web::new(&WebOpts::default());
        web.eval(
            "sig.js",
            "globalThis.__sigfired = false; globalThis.__sig = AbortSignal.timeout(300); \
             __sig.addEventListener('abort', () => { __sigfired = true; }); 0",
        )
        .expect("signal probe");
        web.ctl_call("cancelAll", json!(null));
        // AbortSignal.timeout's timer is unref'd, so a referenced timer keeps the event loop running
        // past its 300 ms deadline (created after cancelAll, so it is not cancelled).
        web.eval("keep.js", "setTimeout(() => {}, 600); 0")
            .expect("keepalive");
        web.drain(Duration::from_secs(3)).await;
        web.eval("sig-read.js", "String(__sigfired)").expect("read")
    });
    add(
        "cancel in place: AbortSignal.timeout(300) after cancelAll",
        format!("fired anyway: {sig_fired}"),
        "deno_web's own timer is not in the glue's tracked set; recycling the isolate is what stops it",
    );

    // (2) recycle
    let (drop_ms, closed_ms, pings) = tokio.block_on(async {
        let m = mock();
        let mut web = Web::new(&WebOpts::default());
        start_call(&mut web, &m).await;
        let t = Instant::now();
        drop(web);
        let drop_ms = ms(t.elapsed());
        let closed = wait_until(Duration::from_secs(3), || {
            !m.hang_closed.lock().expect("lock").is_empty()
        })
        .await;
        tokio::time::sleep(Duration::from_millis(700)).await;
        let pings = m
            .requests()
            .iter()
            .filter(|r| r.path.starts_with("/ping"))
            .count();
        (drop_ms, closed, pings)
    });
    add(
        "recycle: drop(isolate) time",
        format!("{drop_ms:.2} ms"),
        "JsRuntime dropped with a timeout, interval and fetch pending",
    );
    add(
        "recycle: slow socket closed at mock",
        closed_ms.map_or("never".into(), |v| format!("{v:.0} ms after drop")),
        "dropping the runtime drops the resource table",
    );
    add(
        "recycle: callbacks run afterwards",
        format!("{pings} pings in 700 ms"),
        "timers live inside the runtime, so none can fire",
    );
    let create_ms = {
        let t = Instant::now();
        let w = Web::new(&WebOpts::default());
        let create = ms(t.elapsed());
        drop(w);
        create
    };
    add(
        "recycle: replacement isolate creation",
        format!("{create_ms:.1} ms"),
        "see `startup` for the distribution",
    );

    // (3) continuation-preserved embedder data
    let m = mock();
    let (js_tokens, rust_tokens) = tokio.block_on(async {
        let mut web = Web::new(&WebOpts { keep_deno: true, ..Default::default() });
        let script = format!(
            "(async () => {{ const core = Deno.core; const v = new core.AsyncVariable(); const got = {{}}; \
             const rec = (k) => {{ got[k] = v.get(); }}; \
             const call = (tok) => {{ const prev = v.enter(tok); try {{ return new Promise((resolve) => {{ \
               queueMicrotask(() => rec(tok + ':microtask')); Promise.resolve().then(() => rec(tok + ':then')); \
               setTimeout(() => rec(tok + ':timeout'), 5); \
               fetch('http://{a}/ping-cped').then(async (r) => {{ rec(tok + ':fetch'); await r.text(); rec(tok + ':fetch-body'); }}); \
               (async () => {{ await null; rec(tok + ':await'); await new Promise(r => setTimeout(r, 20)); rec(tok + ':await-timer'); resolve(); }})(); \
             }}); }} finally {{ core.setAsyncContext(prev); }} }}; \
             await Promise.all([call('A'), call('B')]); await new Promise(r => setTimeout(r, 150)); return JSON.stringify(got); }})()",
            a = m.addr
        );
        let js = web.eval_async("cped.js", script, Duration::from_secs(10)).await.unwrap_or_else(|e| e);

        // The Rust side sets the token itself, the way the engine would per call.
        {
            deno_core::scope!(scope, &mut web.rt);
            let token = v8::String::new(scope, "call-42").expect("token");
            scope.set_continuation_preserved_embedder_data(token.into());
        }
        web.eval(
            "cped-rust.js",
            format!(
                "globalThis.__got = {{}}; const g = () => String(Deno.core.getAsyncContext()); \
                 Promise.resolve().then(() => __got.then = g()); setTimeout(() => __got.timer = g(), 5); \
                 fetch('http://{}/ping-cped2').then(() => __got.fetch = g()); 0",
                m.addr
            ),
        )
        .expect("rust cped");
        {
            deno_core::scope!(scope, &mut web.rt);
            let undef = v8::undefined(scope);
            scope.set_continuation_preserved_embedder_data(undef.into());
        }
        web.drain(Duration::from_secs(3)).await;
        let rust = web.eval("cped-read.js", "JSON.stringify(__got)").expect("read");
        (js, rust)
    });
    let parsed: serde_json::Value = serde_json::from_str(&js_tokens).unwrap_or(json!({}));
    let all_ok = parsed
        .as_object()
        .is_some_and(|o| !o.is_empty() && o.iter().all(|(k, v)| v.as_str() == k.split(':').next()));
    add(
        "CPED via AsyncVariable (JS), A/B interleaved [probe isolate keeps Deno.core: not the production setup]",
        format!(
            "{} keys, all correct: {all_ok}",
            parsed.as_object().map_or(0, |o| o.len())
        ),
        &js_tokens,
    );
    let rust: serde_json::Value = serde_json::from_str(&rust_tokens).unwrap_or(json!({}));
    let rust_ok = ["then", "timer", "fetch"]
        .iter()
        .all(|k| rust[*k] == "call-42");
    add(
        "CPED set from Rust (scope.set_continuation_preserved_embedder_data) [one call, no interleaving; Deno.core kept to read it back]",
        format!("all continuations see the token: {rust_ok}"),
        &rust_tokens,
    );

    // (4) the engine's heap cap still applies with the extensions loaded
    let (terminated, cap_hit, oom_ms) = {
        let mut web = Web::new(&WebOpts::default());
        let t = Instant::now();
        let r = web.eval(
            "oom.js",
            "const a = []; for (;;) a.push(new Array(1e6).fill(1));",
        );
        (r.is_err(), web.out_of_memory(), ms(t.elapsed()))
    };
    add(
        "heap cap (128 MiB) with the web extensions",
        format!("terminated={terminated} cap_hit={cap_hit} after {oom_ms:.0} ms"),
        "near-heap-limit callback from src/isolate.rs works unchanged",
    );

    report::table(&["check", "result", "note"], &rows);
}
