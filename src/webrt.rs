//! Web-APIs isolate runtime for actions (in progress: nothing in the engine calls it yet).
//!
//! The strict isolates (`isolate.rs`) are deterministic and have almost no web APIs. Actions that
//! run npm SDKs (Stripe, OpenAI, Resend, Cloudflare) need the standard ones, so they get a second,
//! separate kind of isolate: `deno_core` plus the pure-computation Deno extension crates
//! (`deno_webidl`, `deno_web` with URL, streams, Blob, timers, console, `deno_crypto`) and nothing
//! else. No `deno_fetch`/`deno_net`/`deno_fs`/`deno_runtime`, no `node:` built-ins, no FFI, no
//! subprocess, no `Deno` namespace. A guarded `fetch` is a later change; until then no op that
//! opens a connection is registered, and `tests::op_table_is_the_allowlist` fails if a crate bump
//! adds one.
//!
//! Model. A `WebIsolate` evaluates one bundled ES module (the artifact) once and stays warm for
//! that `(artifact hash, env version)` key: module-level state persists across invocations (an
//! accepted property of this tier) and is gone when either part of the key changes, because the
//! `JsRuntime` is then created again. `invoke` calls one exported function with JSON arguments and
//! returns JSON plus the invocation's `console.*` lines.
//!
//! What differs from the strict tier:
//! - `Date` and `Math.random` are real.
//! - `FinalizationRegistry` and `WeakRef` are removed: their callbacks run when the garbage
//!   collector decides, which is outside any invocation. The async `WebAssembly` entry points are
//!   disabled for the same reason (V8 delivers their results from platform tasks).
//! - `process` exists with only `env`, frozen and supplied by the caller.
//! - Timers and other async work are real, and are awaited until the handler's promise settles.
//!
//! Nothing outlives its invocation. When an invocation ends (success, throw or timeout) every
//! pending timer is cleared (`AbortSignal.timeout` is re-implemented on the same tracked timers:
//! deno_web's own keeps a deno_core timer object where user code can reach it), resources opened
//! during it are closed, microtasks are drained, and the event loop is polled again; if anything
//! is still pending the isolate is marked not reusable and its owner drops it. A timeout, a
//! heap-limit hit or a failed load also make it not reusable. The cleanup runs user JavaScript
//! too, so the watchdog keeps terminating it after the deadline and every cleanup round checks
//! that neither the deadline nor the heap cap was hit.
//!
//! At most one web runtime is alive per OS thread, and `Web::new` fails with a `WebError` when a
//! second is requested. `deno_crypto` keeps the brand symbols of its keys in per-thread state that
//! belongs to whichever isolate registered last; a second runtime on the thread would overwrite
//! the first one's (and a dropped one leaves handles into a disposed isolate), which aborts the
//! process on the next key. The glue registers its isolate's symbols before user code runs and
//! removes the statics that could mint keys otherwise (see `web_glue.js`); this rule covers the
//! rest. `WebIsolate::load` drops its old runtime before it creates the new one.
//!
//! WebCrypto work that user code sizes (PBKDF2 iterations, RSA modulus, XOF output, derived key
//! length) runs on a blocking pool and cannot be cancelled, so the glue caps it and rejects
//! Argon2 (see `web_glue.js`).
//!
//! While an invocation (or the load of the artifact) is live, `OpState` holds a `Live` record with
//! the invocation id and the log sink. Ops that act on behalf of an invocation (the `console`
//! sink today, `fetch` and `ctx.*` later) go through `live_invocation`, which fails when none is.

use std::cell::Cell;
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::task::Poll;
use std::time::Duration;

use deno_core::{
    JsRuntime, OpState, PollEventLoopOptions, RuntimeOptions, ModuleSpecifier, extension, op2, v8,
};
use deno_error::JsErrorBox;

use crate::logs::{Level, Line, Sink};

extension!(
    vitral_web,
    deps = [deno_webidl, deno_web, deno_crypto],
    ops = [op_vitral_invocation_id, op_vitral_log],
    esm_entry_point = "ext:vitral_web/web_glue.js",
    esm = [dir "src/webrt", "web_glue.js"],
    state = |state| {
        state.put(Slot(None));
    },
);

/// The invocation (or artifact load) that is running now.
struct Live {
    id: u64,
    logs: Arc<Sink>,
}

struct Slot(Option<Live>);

/// The id and log sink of the live invocation. Ops that do something on behalf of an invocation
/// call this first: a callback that outlived its invocation, or any call made while the isolate is
/// idle, gets an error instead of running with the next invocation's authority.
fn live_invocation(state: &OpState) -> Result<&Live, JsErrorBox> {
    state
        .borrow::<Slot>()
        .0
        .as_ref()
        .ok_or_else(|| JsErrorBox::generic("no invocation is live"))
}

#[op2(fast)]
fn op_vitral_invocation_id(state: &mut OpState) -> Result<f64, JsErrorBox> {
    Ok(live_invocation(state)?.id as f64)
}

#[op2(fast)]
fn op_vitral_log(
    state: &mut OpState,
    #[string] level: &str,
    #[string] text: &str,
) -> Result<(), JsErrorBox> {
    let live = live_invocation(state)?;
    live.logs
        .push(Level::parse(level).unwrap_or(Level::Log), text.to_string());
    Ok(())
}

/// Per-isolate limits. The defaults are the ones of the strict tier and of the action API.
#[derive(Clone, Debug)]
pub struct WebLimits {
    /// V8 heap cap (`VITRAL_ISOLATE_HEAP_MB` overrides it, as for the strict tier).
    pub heap_bytes: usize,
    /// Largest arguments JSON `invoke` accepts.
    pub max_args_bytes: usize,
    /// Largest result JSON `invoke` returns.
    pub max_result_bytes: usize,
    /// Wall-clock budget to evaluate the artifact (its top level, including top-level `await`).
    pub load_deadline: Duration,
}

impl Default for WebLimits {
    fn default() -> Self {
        Self {
            heap_bytes: crate::limits::env_usize(
                "VITRAL_ISOLATE_HEAP_MB",
                crate::limits::ISOLATE_HEAP_MAX_BYTES >> 20,
            ) << 20,
            max_args_bytes: crate::limits::MAX_API_BODY_BYTES as usize,
            max_result_bytes: crate::limits::MAX_API_BODY_BYTES as usize,
            load_deadline: Duration::from_secs(10),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebError {
    /// The handler threw (or its promise rejected). `stack` is trimmed to a few frames.
    Thrown { message: String, stack: String },
    /// The wall-clock deadline passed (the watchdog stopped the script or it never settled).
    TimedOut,
    /// The V8 heap cap was hit.
    OutOfMemory,
    /// The handler's promise can never settle: nothing is left that could resolve it.
    Stalled,
    ArgsTooLarge { len: usize, max: usize },
    /// The arguments are not valid JSON.
    BadArgs(String),
    ResultTooLarge { len: usize, max: usize },
    /// The result cannot be represented as JSON.
    BadResult(String),
    /// The artifact does not export a function with that name.
    NoSuchExport(String),
    /// The artifact failed to load or evaluate.
    Load(String),
    /// `invoke` before a successful `load`, or on an isolate that is not reusable.
    NotLoaded,
}

impl std::fmt::Display for WebError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Thrown { message, .. } => f.write_str(message),
            Self::TimedOut => f.write_str(crate::isolate::TIMED_OUT),
            Self::OutOfMemory => f.write_str("out of memory"),
            Self::Stalled => f.write_str("the function's promise never settled"),
            Self::ArgsTooLarge { len, max } => {
                write!(f, "the arguments are {len} bytes; the limit is {max}")
            }
            Self::BadArgs(why) => write!(f, "the arguments are not valid JSON: {why}"),
            Self::ResultTooLarge { len, max } => {
                write!(f, "the result is {len} bytes; the limit is {max}")
            }
            Self::BadResult(why) => write!(f, "the result is not JSON-serialisable: {why}"),
            Self::NoSuchExport(name) => write!(f, "the artifact does not export a function named {name}"),
            Self::Load(why) => write!(f, "the artifact failed to load: {why}"),
            Self::NotLoaded => f.write_str("the isolate has no usable artifact loaded"),
        }
    }
}

impl std::error::Error for WebError {}

/// What `invoke` produced: the result (JSON text) or the error, and the `console.*` lines either
/// way.
#[derive(Debug)]
pub struct Outcome {
    pub result: Result<String, WebError>,
    pub logs: Vec<Line>,
}

/// One web isolate. It lives on one thread (a `JsRuntime` is not `Send`), like the strict ones.
pub struct WebIsolate {
    limits: WebLimits,
    web: Option<Web>,
    key: Option<(String, i64)>,
    /// Set when this isolate must not serve another invocation (see the module docs).
    dead: bool,
    next_id: u64,
}

impl WebIsolate {
    pub fn new(limits: WebLimits) -> Self {
        Self {
            limits,
            web: None,
            key: None,
            dead: false,
            next_id: 1,
        }
    }

    /// Whether the isolate can serve another `load`/`invoke`. False after a timeout, a heap-limit
    /// hit, a failed load, or an invocation that left work pending that could not be cancelled.
    pub fn is_reusable(&self) -> bool {
        !self.dead
    }

    /// Makes the isolate ready to invoke `code` for `(artifact_hash, env_version)`. With the same
    /// key and a reusable isolate this does nothing; otherwise the runtime is created again (module
    /// state is dropped) and the artifact is evaluated once with `process.env = env`. Returns the
    /// `console.*` lines of the artifact's top level.
    pub async fn load(
        &mut self,
        artifact_hash: &str,
        env_version: i64,
        code: &str,
        env: &BTreeMap<String, String>,
    ) -> Result<Vec<Line>, WebError> {
        if !self.dead
            && self.web.is_some()
            && self.key.as_ref().is_some_and(|(h, v)| h == artifact_hash && *v == env_version)
        {
            return Ok(Vec::new());
        }
        // The old runtime goes first: isolates on one thread must be dropped last-in first-out.
        self.web = None;
        self.key = None;
        self.dead = true;
        crate::isolate::ensure_platform();
        let env = serde_json::to_string(env).map_err(|e| WebError::Load(e.to_string()))?;
        let mut web = Web::new(self.limits.heap_bytes)?;
        let id = self.take_id();
        let phase = web
            .phase(id, self.limits.load_deadline, Step::Load { code, env: &env })
            .await;
        if let Err(err) = phase.result {
            return Err(match err {
                WebError::Thrown { message, .. } => WebError::Load(message),
                other => other,
            });
        }
        if !phase.clean {
            return Err(WebError::Load("the top level left work pending".into()));
        }
        web.baseline = web.resources();
        self.web = Some(web);
        self.key = Some((artifact_hash.to_string(), env_version));
        self.dead = false;
        Ok(phase.logs)
    }

    /// Calls the artifact's export `export_name` with `args_json` (any JSON value, passed as the
    /// single argument), waits for its promise while pumping the event loop, and returns the
    /// result as JSON. `deadline` bounds the whole call, cleanup included.
    pub async fn invoke(&mut self, export_name: &str, args_json: &str, deadline: Duration) -> Outcome {
        let fail = |error| Outcome { result: Err(error), logs: Vec::new() };
        if self.dead || self.web.is_none() {
            return fail(WebError::NotLoaded);
        }
        if args_json.len() > self.limits.max_args_bytes {
            return fail(WebError::ArgsTooLarge { len: args_json.len(), max: self.limits.max_args_bytes });
        }
        if let Err(e) = serde_json::from_str::<serde::de::IgnoredAny>(args_json) {
            return fail(WebError::BadArgs(e.to_string()));
        }
        let id = self.take_id();
        let max_result = self.limits.max_result_bytes;
        let web = self.web.as_mut().expect("checked above");
        let mut phase = web
            .phase(id, deadline, Step::Call { export: export_name, args: args_json })
            .await;
        if let Ok(json) = &phase.result
            && json.len() > max_result
        {
            phase.result = Err(WebError::ResultTooLarge { len: json.len(), max: max_result });
        }
        if !phase.clean {
            self.dead = true;
        }
        Outcome { result: phase.result, logs: phase.logs }
    }

    fn take_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// Lets scripts call `__vitral_invocation_id()` (an op that needs a live invocation).
    #[cfg(test)]
    fn expose_test_hooks(&mut self) {
        let web = self.web.as_mut().expect("loaded");
        web.ctl("exposeInvocationId", &[]).expect("hook");
    }
}

/// How many times the cleanup loop cancels, closes and polls before it gives up.
const SETTLE_ROUNDS: usize = 8;

enum Step<'a> {
    Load { code: &'a str, env: &'a str },
    Call { export: &'a str, args: &'a str },
}

struct Phase {
    result: Result<String, WebError>,
    logs: Vec<Line>,
    /// Nothing was left pending and neither the watchdog nor the heap cap fired.
    clean: bool,
}

thread_local! {
    /// Whether a `Web` is alive on this thread (see the module docs).
    static WEB_ALIVE: Cell<bool> = const { Cell::new(false) };
}

/// Holds this thread's single web-runtime slot; declared after the runtime in `Web`, so the slot
/// is released only once the runtime is gone.
struct ThreadSlot;

impl ThreadSlot {
    fn take() -> Result<Self, WebError> {
        if WEB_ALIVE.replace(true) {
            return Err(WebError::Load("another web runtime is alive on this thread".into()));
        }
        Ok(Self)
    }
}

impl Drop for ThreadSlot {
    fn drop(&mut self) {
        WEB_ALIVE.set(false);
    }
}

/// The runtime of one key.
struct Web {
    rt: JsRuntime,
    /// The control object the bootstrap exposes (`setEnv`, `invoke`, `cancelTimers`, ...).
    ctl: v8::Global<v8::Value>,
    oom: Arc<AtomicBool>,
    /// Resources that belong to the loaded module, not to an invocation.
    baseline: HashSet<u32>,
    _slot: ThreadSlot,
}

const TAKE_CTL: &str = r#"(() => {
  const ctl = globalThis.__vitral_ctl;
  delete globalThis.__vitral_ctl;
  return ctl;
})()"#;

/// Removes everything that reaches the ops table from user-visible scope and the one global that
/// would let a callback run outside its invocation (see the module docs). `Date` and
/// `Math.random` stay as they are.
const LOCK_DOWN_JS: &str = r#"(() => {
  delete globalThis.Deno;
  // deno_core also leaves `core` (with all its ops) and the primordials here.
  delete globalThis.__bootstrap;
  delete globalThis.FinalizationRegistry;
  delete globalThis.WeakRef;
  const refuse = (name) => function () { throw new Error(name + " is not available"); };
  const wasm = globalThis.WebAssembly;
  if (wasm) {
    for (const k of ["instantiate", "compile", "instantiateStreaming", "compileStreaming"]) {
      try { wasm[k] = refuse("WebAssembly." + k); } catch (_) {}
    }
  }
  if (globalThis.Atomics) {
    try { globalThis.Atomics.waitAsync = refuse("Atomics.waitAsync"); } catch (_) {}
  }
})()"#;

impl Web {
    fn new(heap_bytes: usize) -> Result<Self, WebError> {
        let slot = ThreadSlot::take()?;
        let mut rt = JsRuntime::new(RuntimeOptions {
            extensions: vec![
                deno_webidl::deno_webidl::init(),
                deno_web::deno_web::init(
                    Arc::new(deno_web::BlobStore::default()),
                    None,
                    false,
                    deno_web::InMemoryBroadcastChannel::default(),
                ),
                deno_crypto::deno_crypto::init(None),
                vitral_web::init(),
            ],
            create_params: Some(v8::CreateParams::default().heap_limits(0, heap_bytes)),
            ..Default::default()
        });
        let oom = crate::isolate::guard_heap(&mut rt, heap_bytes);
        let ctl = rt
            .execute_script("vitral-ctl.js", TAKE_CTL)
            .map_err(|e| WebError::Load(e.to_string()))?;
        rt.execute_script("vitral-lockdown.js", LOCK_DOWN_JS)
            .map_err(|e| WebError::Load(e.to_string()))?;
        let mut web = Web { rt, ctl, oom, baseline: HashSet::new(), _slot: slot };
        web.baseline = web.resources();
        Ok(web)
    }

    fn resources(&self) -> HashSet<u32> {
        self.rt.op_state().borrow().resource_table.names().map(|(rid, _)| rid).collect()
    }

    /// Runs one step with a live invocation, the watchdog and the cleanup around it.
    async fn phase(&mut self, id: u64, deadline: Duration, step: Step<'_>) -> Phase {
        let sink = Arc::new(Sink::default());
        self.set_live(Some(Live { id, logs: sink.clone() }));
        let _ = self.rt.v8_isolate().cancel_terminate_execution();
        let dog = Watchdog::start(self.rt.v8_isolate().thread_safe_handle(), deadline);
        let work = async {
            match step {
                Step::Load { code, env } => self.load_module(code, env).await.map(|()| String::new()),
                Step::Call { export, args } => self.call(export, args).await,
            }
        };
        let mut result = match tokio::time::timeout(deadline, work).await {
            Ok(result) => result,
            Err(_) => Err(WebError::TimedOut),
        };
        let stopped = matches!(result, Err(WebError::TimedOut)) || self.oom.load(Ordering::SeqCst);
        // Cleanup runs under the same watchdog: a `finally` or a microtask can loop forever too.
        let settled = !stopped && self.settle(&sink, &dog).await;
        let fired = dog.stop();
        let _ = self.rt.v8_isolate().cancel_terminate_execution();
        self.set_live(None);
        if self.oom.load(Ordering::SeqCst) {
            result = Err(WebError::OutOfMemory);
        } else if fired {
            result = Err(WebError::TimedOut);
        }
        let clean = settled && !fired && !self.oom.load(Ordering::SeqCst);
        Phase { result, logs: sink.take(), clean }
    }

    fn set_live(&self, live: Option<Live>) {
        self.rt.op_state().borrow_mut().borrow_mut::<Slot>().0 = live;
    }

    async fn load_module(&mut self, code: &str, env: &str) -> Result<(), WebError> {
        self.ctl("setEnv", &[CtlArg::Str(env)]).map_err(WebError::Load)?;
        let specifier = ModuleSpecifier::parse("file:///vitral/artifact.mjs").expect("constant");
        let load_err = |e: deno_core::error::CoreError| WebError::Load(crate::isolate::clean_js_error(&e.to_string()));
        let module = self
            .rt
            .load_main_es_module_from_code(&specifier, code.to_string())
            .await
            .map_err(load_err)?;
        let evaluated = Box::pin(self.rt.mod_evaluate(module));
        self.rt
            .with_event_loop_promise(evaluated, PollEventLoopOptions::default())
            .await
            .map_err(|e| match e.to_string() {
                s if s.contains("Promise resolution is still pending") => {
                    WebError::Load("top-level await never settled".into())
                }
                _ => load_err(e),
            })?;
        let namespace = self.rt.get_module_namespace(module).map_err(load_err)?;
        self.ctl("setModule", &[CtlArg::Object(&namespace)]).map_err(WebError::Load)?;
        Ok(())
    }

    async fn call(&mut self, export: &str, args: &str) -> Result<String, WebError> {
        let promise = self
            .ctl("invoke", &[CtlArg::Str(export), CtlArg::Str(args)])
            .map_err(|e| WebError::Thrown { message: e, stack: String::new() })?;
        let settled = Box::pin(self.rt.resolve(promise));
        let value = self
            .rt
            .with_event_loop_promise(settled, PollEventLoopOptions::default())
            .await
            .map_err(|e| {
                let text = e.to_string();
                if text.contains("Promise resolution is still pending") {
                    WebError::Stalled
                } else {
                    // The event loop failed (an unhandled rejection, for instance).
                    WebError::Thrown { message: crate::isolate::clean_js_error(&text), stack: String::new() }
                }
            })?;
        deno_core::scope!(scope, &mut self.rt);
        let local = v8::Local::new(scope, value);
        let parts: Vec<String> = deno_core::serde_v8::from_v8(scope, local)
            .map_err(|e| WebError::BadResult(e.to_string()))?;
        let mut parts = parts.into_iter();
        match (parts.next().as_deref(), parts.next(), parts.next()) {
            (Some("ok"), Some(json), _) => Ok(json),
            (Some("err"), Some(message), stack) => Err(WebError::Thrown { message, stack: stack.unwrap_or_default() }),
            (Some("bad"), Some(why), _) => Err(WebError::BadResult(why)),
            (Some("noexport"), ..) => Err(WebError::NoSuchExport(export.to_string())),
            _ => Err(WebError::BadResult("unexpected reply from the bootstrap".into())),
        }
    }

    /// Undoes what the invocation left: cancels timers, closes new resources, drains microtasks and
    /// polls the event loop. Repeats while callbacks that ran meanwhile arm new work. True when
    /// nothing is pending any more.
    ///
    /// Every round can run user JavaScript (a continuation of an op that completed meanwhile, a
    /// microtask), so each starts and each failed poll ends with a check that the deadline and the
    /// heap cap still hold; once one has been hit nothing else runs and the isolate is not clean.
    async fn settle(&mut self, sink: &Sink, dog: &Watchdog) -> bool {
        let stopped = |web: &Self| dog.fired() || web.oom.load(Ordering::SeqCst);
        for _ in 0..SETTLE_ROUNDS {
            if stopped(self) {
                return false;
            }
            let _ = self.ctl("cancelTimers", &[]);
            self.close_new_resources();
            self.rt.v8_isolate().perform_microtask_checkpoint();
            let polled = std::future::poll_fn(|cx| {
                Poll::Ready(self.rt.poll_event_loop(cx, PollEventLoopOptions::default()))
            })
            .await;
            match polled {
                Poll::Pending => {
                    // An async op is still in flight; give the cancelled ones a turn to finish.
                    tokio::task::yield_now().await;
                    continue;
                }
                Poll::Ready(Err(e)) => {
                    if stopped(self) {
                        return false;
                    }
                    sink.push(
                        Level::Error,
                        format!("unhandled error after the function returned: {}", crate::isolate::clean_js_error(&e.to_string())),
                    );
                }
                Poll::Ready(Ok(())) => {}
            }
            let pending = self.ctl_number("pendingTimers").unwrap_or(1.0);
            if pending == 0.0 && self.resources() == self.baseline {
                return true;
            }
        }
        false
    }

    fn close_new_resources(&mut self) {
        let state = self.rt.op_state();
        let taken: Vec<_> = {
            let mut state = state.borrow_mut();
            let new: Vec<u32> = state
                .resource_table
                .names()
                .map(|(rid, _)| rid)
                .filter(|rid| !self.baseline.contains(rid))
                .collect();
            new.into_iter().filter_map(|rid| state.resource_table.take_any(rid).ok()).collect()
        };
        // Closed after the borrow ends: a resource's `close` may reach back into the state.
        for resource in taken {
            resource.close();
        }
    }

    fn ctl(&mut self, method: &str, args: &[CtlArg<'_>]) -> Result<v8::Global<v8::Value>, String> {
        deno_core::scope!(scope, &mut self.rt);
        let ctl = v8::Local::new(scope, &self.ctl);
        let ctl = v8::Local::<v8::Object>::try_from(ctl).map_err(|e| e.to_string())?;
        let key = v8::String::new(scope, method).ok_or("method name")?;
        let func = ctl.get(scope, key.into()).ok_or("missing control method")?;
        let func = v8::Local::<v8::Function>::try_from(func).map_err(|e| e.to_string())?;
        let mut values: Vec<v8::Local<v8::Value>> = Vec::with_capacity(args.len());
        for arg in args {
            values.push(match arg {
                CtlArg::Str(text) => v8::String::new(scope, text).ok_or("argument too large")?.into(),
                CtlArg::Object(global) => v8::Local::new(scope, *global).into(),
            });
        }
        v8::tc_scope!(let tc, scope);
        match func.call(tc, ctl.into(), &values) {
            Some(v) => Ok(v8::Global::new(tc, v)),
            None => Err(tc
                .exception()
                .map(|e| e.to_rust_string_lossy(tc))
                .unwrap_or_else(|| "call failed".into())),
        }
    }

    fn ctl_number(&mut self, method: &str) -> Option<f64> {
        let value = self.ctl(method, &[]).ok()?;
        deno_core::scope!(scope, &mut self.rt);
        v8::Local::new(scope, value).number_value(scope)
    }

    #[cfg(test)]
    fn op_names(&self) -> Vec<&'static str> {
        self.rt.op_names()
    }
}

enum CtlArg<'a> {
    Str(&'a str),
    Object(&'a v8::Global<v8::Object>),
}

/// How often the watchdog terminates the script again after the deadline.
const REPEAT_TERMINATION: Duration = Duration::from_millis(5);

/// Terminates the script when the deadline passes, and keeps doing so until it is stopped (an idle
/// wait is bounded separately, by the `tokio` timeout around the work: `terminate_execution` only
/// acts on running JavaScript).
struct Watchdog {
    cancel: mpsc::Sender<()>,
    fired: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
}

impl Watchdog {
    fn start(handle: v8::IsolateHandle, deadline: Duration) -> Self {
        let (cancel, rx) = mpsc::channel::<()>();
        let fired = Arc::new(AtomicBool::new(false));
        let flag = fired.clone();
        let thread = std::thread::spawn(move || {
            if rx.recv_timeout(deadline) != Err(mpsc::RecvTimeoutError::Timeout) {
                return;
            }
            // `terminate_execution` only lasts until the terminated JavaScript has unwound; code
            // that runs afterwards (a continuation of an op that completed meanwhile, say) would
            // run unbounded. So it is issued again until the phase is over, and no JavaScript
            // can run past the deadline. The flag is set first, so a script that sees the
            // termination can tell why.
            loop {
                flag.store(true, Ordering::SeqCst);
                handle.terminate_execution();
                if rx.recv_timeout(REPEAT_TERMINATION) != Err(mpsc::RecvTimeoutError::Timeout) {
                    break;
                }
            }
        });
        Self { cancel, fired, thread }
    }

    fn fired(&self) -> bool {
        self.fired.load(Ordering::SeqCst)
    }

    /// Stops the watchdog and waits for it, so it cannot terminate a later invocation. Returns
    /// whether it fired.
    fn stop(self) -> bool {
        let _ = self.cancel.send(());
        let _ = self.thread.join();
        self.fired.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const SECOND: Duration = Duration::from_secs(1);

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    async fn loaded_with(limits: WebLimits, code: &str) -> WebIsolate {
        let mut iso = WebIsolate::new(limits);
        iso.load("h", 1, code, &BTreeMap::new()).await.expect("load");
        iso
    }

    async fn loaded(code: &str) -> WebIsolate {
        loaded_with(WebLimits::default(), code).await
    }

    /// Invokes and returns the parsed result JSON.
    async fn run(iso: &mut WebIsolate, export: &str, args: Value) -> Value {
        let out = iso.invoke(export, &args.to_string(), 10 * SECOND).await;
        match out.result {
            Ok(json) => serde_json::from_str(&json).expect("result is JSON"),
            Err(e) => panic!("{export} failed: {e}"),
        }
    }

    fn texts(lines: &[Line]) -> Vec<String> {
        lines.iter().map(|l| l.text.clone()).collect()
    }

    #[tokio::test]
    async fn web_apis_are_present() {
        let mut iso = loaded(
            r#"
            export async function check() {
              const hex = (buf) => [...new Uint8Array(buf)].map((b) => b.toString(16).padStart(2, "0")).join("");
              const out = {};
              const u = new URL("https://user:pw@example.com:8443/a/b?x=1&y=2#frag");
              out.url = [u.hostname, u.port, u.pathname, u.searchParams.get("y"), u.hash];
              const p = new URLSearchParams({ a: "1 2", b: "&" });
              p.append("c", "3");
              out.params = p.toString();
              out.encoder = [...new TextEncoder().encode("héllo")];
              out.decoder = new TextDecoder().decode(new Uint8Array([104, 195, 169]));
              out.sha256 = hex(await crypto.subtle.digest("SHA-256", new TextEncoder().encode("abc")));
              const rnd = crypto.getRandomValues(new Uint8Array(16));
              out.random = [rnd.length, rnd.some((b) => b !== 0)];
              out.uuid = crypto.randomUUID();
              out.base64 = [btoa("hello"), atob("aGVsbG8=")];
              const src = { a: [1, { b: new Date(0) }], m: new Map([[1, 2]]) };
              const copy = structuredClone(src);
              out.clone = [copy !== src, copy.a[1].b instanceof Date, copy.m.get(1)];
              const reader = new ReadableStream({ start(c) { c.enqueue("x"); c.enqueue("y"); c.close(); } }).getReader();
              out.stream = [(await reader.read()).value, (await reader.read()).value, (await reader.read()).done];
              out.blob = await new Blob(["ab", "cd"]).text();
              const ac = new AbortController();
              let aborted = false;
              ac.signal.addEventListener("abort", () => { aborted = true; });
              ac.abort();
              out.abort = [ac.signal.aborted, aborted];
              const order = [];
              await new Promise((resolve) => {
                setTimeout(() => order.push("b"), 20);
                setTimeout(() => order.push("a"), 5);
                setTimeout(() => { order.push("c"); resolve(); }, 40);
              });
              out.timers = order;
              const t0 = performance.now();
              await new Promise((r) => setTimeout(r, 15));
              out.perf = performance.now() - t0 >= 10;
              out.names = ["queueMicrotask", "TextDecoderStream", "CompressionStream", "URLPattern", "EventTarget", "DOMException"]
                .map((n) => typeof globalThis[n]);
              return out;
            }
            "#,
        )
        .await;
        let out = run(&mut iso, "check", Value::Null).await;
        assert_eq!(out["url"], json!(["example.com", "8443", "/a/b", "2", "#frag"]));
        assert_eq!(out["params"], "a=1+2&b=%26&c=3");
        assert_eq!(out["encoder"], json!([104, 195, 169, 108, 108, 111]));
        assert_eq!(out["decoder"], "hé");
        assert_eq!(out["sha256"], "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(out["random"], json!([16, true]));
        let uuid = out["uuid"].as_str().unwrap();
        let shape: Vec<usize> = uuid.split('-').map(str::len).collect();
        assert_eq!(shape, [8, 4, 4, 4, 12], "{uuid}");
        assert!(uuid.as_bytes()[14] == b'4' && "89ab".contains(uuid.as_bytes()[19] as char), "{uuid}");
        assert_eq!(out["base64"], json!(["aGVsbG8=", "hello"]));
        assert_eq!(out["clone"], json!([true, true, 2]));
        assert_eq!(out["stream"], json!(["x", "y", true]));
        assert_eq!(out["blob"], "abcd");
        assert_eq!(out["abort"], json!([true, true]));
        assert_eq!(out["timers"], json!(["a", "b", "c"]));
        assert_eq!(out["perf"], true);
        assert_eq!(out["names"], json!(vec!["function"; 6]));
    }

    #[tokio::test]
    async fn internals_and_network_apis_are_absent() {
        let mut iso = loaded(
            r#"
            export function check() {
              const missing = ["Deno", "__bootstrap", "FinalizationRegistry", "WeakRef", "fetch", "Headers", "Request",
                "Response", "WebSocket", "XMLHttpRequest", "EventSource", "Worker", "BroadcastChannel", "MessageChannel",
                "navigator", "require", "Buffer", "setImmediate"];
              return {
                present: missing.filter((n) => n in globalThis),
                // Everything internal starts with `__` or is named after a crate.
                suspicious: Object.getOwnPropertyNames(globalThis).filter((n) => n.startsWith("__") || /^(core|ops)$/i.test(n)),
                viaThis: typeof (function () { return this; })()?.Deno,
                asyncWasm: ["instantiate", "compile"].map((k) => { try { WebAssembly[k](); return "ran"; } catch (e) { return e.message; } }),
              };
            }
            "#,
        )
        .await;
        let out = run(&mut iso, "check", Value::Null).await;
        assert_eq!(out["present"], json!([]));
        assert_eq!(out["suspicious"], json!([]));
        assert_eq!(out["viaThis"], "undefined");
        assert_eq!(
            out["asyncWasm"],
            json!(["WebAssembly.instantiate is not available", "WebAssembly.compile is not available"])
        );
    }

    #[tokio::test]
    async fn user_code_cannot_import_internal_modules() {
        let mut iso = loaded(
            r#"
            export async function f() {
              const out = {};
              for (const spec of ["ext:core/ops", "ext:core/mod.js", "ext:deno_web/00_url.js", "ext:vitral_web/web_glue.js", "node:fs", "data:text/javascript,export default 1", "file:///etc/passwd", "https://example.com/x.js"]) {
                try { await import(spec); out[spec] = "imported"; } catch (e) { out[spec] = String(e.message).slice(0, 80); }
              }
              return out;
            }
            "#,
        )
        .await;
        let out = run(&mut iso, "f", Value::Null).await;
        for (spec, result) in out.as_object().unwrap() {
            assert_ne!(result, "imported", "{spec}");
        }
    }

    #[tokio::test]
    async fn date_and_random_are_real() {
        let mut iso = loaded("export const f = () => [Date.now(), Math.random(), Math.random(), new Date().getFullYear()];").await;
        let a = run(&mut iso, "f", Value::Null).await;
        assert!(a[0].as_f64().unwrap() > 1.6e12);
        assert_ne!(a[1], a[2]);
        assert!(a[3].as_i64().unwrap() >= 2026);
    }

    #[tokio::test]
    async fn process_has_only_a_frozen_env_and_reloads_with_the_version() {
        let code = r#"
            let calls = 0;
            export function f() {
              calls += 1;
              let write = "none";
              try { process.env.KEY = "changed"; write = process.env.KEY; } catch (_) { write = "threw"; }
              return { calls, key: process.env.KEY, keys: Reflect.ownKeys(process), frozen: [Object.isFrozen(process), Object.isFrozen(process.env)], write };
            }
        "#;
        let mut iso = WebIsolate::new(WebLimits::default());
        iso.load("h", 1, code, &env(&[("KEY", "one")])).await.unwrap();
        let first = run(&mut iso, "f", Value::Null).await;
        assert_eq!(first["key"], "one");
        assert_eq!(first["keys"], json!(["env"]));
        assert_eq!(first["frozen"], json!([true, true]));
        assert_ne!(first["write"], "changed");
        assert_eq!(run(&mut iso, "f", Value::Null).await["calls"], 2);
        // Same key: nothing is reloaded, even if the env passed differs.
        iso.load("h", 1, code, &env(&[("KEY", "ignored")])).await.unwrap();
        let again = run(&mut iso, "f", Value::Null).await;
        assert_eq!((again["key"].clone(), again["calls"].clone()), (json!("one"), json!(3)));
        // New env version: new values and a fresh module.
        iso.load("h", 2, code, &env(&[("KEY", "two")])).await.unwrap();
        let reloaded = run(&mut iso, "f", Value::Null).await;
        assert_eq!((reloaded["key"].clone(), reloaded["calls"].clone()), (json!("two"), json!(1)));
    }

    #[tokio::test]
    async fn module_state_persists_for_a_key_and_resets_when_it_changes() {
        let code = "let n = 0; export const next = () => ++n;";
        let mut iso = WebIsolate::new(WebLimits::default());
        iso.load("a", 1, code, &BTreeMap::new()).await.unwrap();
        assert_eq!(run(&mut iso, "next", Value::Null).await, 1);
        assert_eq!(run(&mut iso, "next", Value::Null).await, 2);
        iso.load("a", 1, code, &BTreeMap::new()).await.unwrap();
        assert_eq!(run(&mut iso, "next", Value::Null).await, 3, "same key keeps the warm module");
        iso.load("b", 1, code, &BTreeMap::new()).await.unwrap();
        assert_eq!(run(&mut iso, "next", Value::Null).await, 1, "a new artifact hash starts clean");
        iso.load("b", 2, code, &BTreeMap::new()).await.unwrap();
        assert_eq!(run(&mut iso, "next", Value::Null).await, 1, "a new env version starts clean");
    }

    #[tokio::test]
    async fn console_lines_are_captured_per_invocation() {
        // The artifact's own top-level lines come back from `load`. (One isolate per thread is
        // in use at a time: V8 isolates that share a thread must not be interleaved.)
        {
            let mut other = WebIsolate::new(WebLimits::default());
            let load_logs = other
                .load("h", 1, "console.log('top level'); export const x = 1;", &BTreeMap::new())
                .await
                .unwrap();
            assert_eq!(texts(&load_logs), ["top level"]);
        }
        let mut iso = loaded(
            r#"
            export function f(args) {
              console.log("hello", { a: [1, 2] }, 3);
              console.info("info line");
              console.warn("warn line");
              console.error(new Error("boom").message);
              console.debug("%s is %d", "x", 5);
              return args;
            }
            export function quiet() { return 1; }
            "#,
        )
        .await;
        let out = iso.invoke("f", "7", SECOND).await;
        assert_eq!(out.result.as_deref(), Ok("7"));
        let seen: Vec<(Level, String)> = out.logs.iter().map(|l| (l.level, l.text.clone())).collect();
        assert_eq!(
            seen,
            [
                (Level::Log, "hello { a: [ 1, 2 ] } 3".to_string()),
                (Level::Info, "info line".to_string()),
                (Level::Warn, "warn line".to_string()),
                (Level::Error, "boom".to_string()),
                (Level::Debug, "x is 5".to_string()),
            ]
        );
        assert!(iso.invoke("quiet", "null", SECOND).await.logs.is_empty(), "lines do not carry over");
    }

    #[tokio::test]
    async fn console_output_is_bounded_like_the_strict_tier() {
        let mut iso = loaded(
            r#"export function many() { for (let i = 0; i < 300; i++) console.log("line " + i); }
               export function wide() { console.log("x".repeat(100000)); console.log("y".repeat(60000)); console.log("z".repeat(60000)); }"#,
        )
        .await;
        let out = iso.invoke("many", "null", SECOND).await;
        assert_eq!(out.logs.len(), crate::logs::MAX_LINES + 1);
        assert!(out.logs.last().unwrap().text.starts_with("44 log lines omitted"));
        let out = iso.invoke("wide", "null", SECOND).await;
        assert!(out.logs[0].text.len() <= crate::logs::MAX_LINE_BYTES + '…'.len_utf8());
        let kept: usize = out.logs.iter().filter(|l| l.level == Level::Log).map(|l| l.text.len()).sum();
        assert!(kept <= crate::logs::MAX_CALL_BYTES, "{kept}");
    }

    #[tokio::test]
    async fn a_timer_left_behind_never_fires() {
        let mut iso = loaded(
            r#"
            let hits = [];
            export function leave() {
              setTimeout(() => { hits.push("timeout"); console.log("late timeout"); }, 50);
              setInterval(() => { hits.push("interval"); console.log("late interval"); }, 20);
              const signal = AbortSignal.timeout(30);
              signal.addEventListener("abort", () => { hits.push("signal"); console.log("late signal"); });
              return "left";
            }
            export async function peek() {
              await new Promise((r) => setTimeout(r, 150));
              return hits;
            }
            "#,
        )
        .await;
        let out = iso.invoke("leave", "null", 5 * SECOND).await;
        assert_eq!(out.result.as_deref(), Ok("\"left\""));
        assert!(iso.is_reusable(), "everything the call left could be cancelled");
        let out = iso.invoke("peek", "null", 5 * SECOND).await;
        assert_eq!(out.result.as_deref(), Ok("[]"), "no leftover timer ran");
        assert!(out.logs.is_empty(), "{:?}", texts(&out.logs));
    }

    #[tokio::test]
    async fn a_timer_cleared_by_the_user_is_not_counted_and_one_that_ran_is_gone() {
        let mut iso = loaded(
            r#"export async function f() {
                 const a = setTimeout(() => console.log("never"), 20);
                 clearTimeout(a);
                 const i = setInterval(() => {}, 5);
                 clearInterval(i);
                 await new Promise((r) => setTimeout(r, 30));
                 return AbortSignal.timeout(10).aborted;
               }"#,
        )
        .await;
        let out = iso.invoke("f", "null", 5 * SECOND).await;
        assert_eq!(out.result.as_deref(), Ok("false"));
        assert!(out.logs.is_empty() && iso.is_reusable());
    }

    #[tokio::test]
    async fn async_work_in_flight_is_driven_to_the_end_of_the_invocation() {
        let mut iso = loaded(
            r#"export function f() {
                 const reader = new Blob(["abc"]).stream().getReader();
                 reader.read().then((r) => console.log("read " + r.value.length));
                 Promise.resolve().then(() => console.log("microtask"));
                 queueMicrotask(() => console.log("queued"));
                 return 1;
               }
               export function g() { return 2; }"#,
        )
        .await;
        let out = iso.invoke("f", "null", 5 * SECOND).await;
        assert!(iso.is_reusable());
        let mut lines = texts(&out.logs);
        lines.sort();
        assert_eq!(lines, ["microtask", "queued", "read 3"]);
        assert!(iso.invoke("g", "null", 5 * SECOND).await.logs.is_empty());
    }

    #[tokio::test]
    async fn the_deadline_stops_a_wait_and_the_isolate_is_not_reused() {
        let mut iso = loaded("export const slow = () => new Promise((r) => setTimeout(r, 10000)); export const ok = () => 1;").await;
        let started = std::time::Instant::now();
        let out = iso.invoke("slow", "null", Duration::from_millis(150)).await;
        assert_eq!(out.result, Err(WebError::TimedOut));
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(!iso.is_reusable());
        assert_eq!(iso.invoke("ok", "null", SECOND).await.result, Err(WebError::NotLoaded));
        // Loading again recreates the isolate.
        iso.load("h", 1, "export const ok = () => 1;", &BTreeMap::new()).await.unwrap();
        assert!(iso.is_reusable());
        assert_eq!(iso.invoke("ok", "null", SECOND).await.result.as_deref(), Ok("1"));
    }

    #[tokio::test]
    async fn an_infinite_loop_is_terminated() {
        let code = "export function spin() { for (;;) {} } export async function spinAsync() { await null; while (true) {} }";
        let mut iso = loaded(code).await;
        for export in ["spin", "spinAsync"] {
            let started = std::time::Instant::now();
            let out = iso.invoke(export, "null", Duration::from_millis(200)).await;
            assert_eq!(out.result, Err(WebError::TimedOut), "{export}");
            assert!(started.elapsed() < Duration::from_secs(5));
            assert!(!iso.is_reusable());
            iso.load("h", 1, code, &BTreeMap::new()).await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_loop_in_the_cleanup_is_terminated_too() {
        let mut iso = loaded("export function f() { queueMicrotask(() => { for (;;) {} }); return 1; }").await;
        let out = iso.invoke("f", "null", Duration::from_millis(200)).await;
        assert_eq!(out.result, Err(WebError::TimedOut));
        assert!(!iso.is_reusable());
    }

    #[tokio::test]
    async fn running_out_of_memory_is_contained() {
        let limits = WebLimits { heap_bytes: 32 << 20, ..WebLimits::default() };
        let mut iso = loaded_with(
            limits,
            "export function hog() { const a = []; for (;;) a.push(new Array(1e5).fill(1)); }",
        )
        .await;
        let out = iso.invoke("hog", "null", 20 * SECOND).await;
        assert_eq!(out.result, Err(WebError::OutOfMemory));
        assert!(!iso.is_reusable());
        // The process is fine and a new isolate works (once this one has released the thread).
        drop(iso);
        let mut next = loaded("export const ok = () => 1;").await;
        assert_eq!(next.invoke("ok", "null", SECOND).await.result.as_deref(), Ok("1"));
    }

    #[tokio::test]
    async fn a_live_invocation_is_required_by_ops() {
        let mut iso = loaded("export const id = () => __vitral_invocation_id(); export const noop = () => 0;").await;
        iso.expose_test_hooks();
        let first = run(&mut iso, "id", Value::Null).await.as_f64().unwrap();
        let second = run(&mut iso, "id", Value::Null).await.as_f64().unwrap();
        assert!(first > 0.0 && second > first, "{first} {second}");
        // Between invocations nothing is live: the same op, and the log op, fail.
        let web = iso.web.as_mut().unwrap();
        let err = web.rt.execute_script("idle.js", "__vitral_invocation_id()").unwrap_err().to_string();
        assert!(err.contains("no invocation is live"), "{err}");
        let err = web.rt.execute_script("idle.js", "console.log('x')").unwrap_err().to_string();
        assert!(err.contains("no invocation is live"), "{err}");
    }

    #[tokio::test]
    async fn errors_are_reported_like_the_strict_tier() {
        let mut iso = loaded(
            r#"
            export function boom() { throw new Error("it broke"); }
            export async function typed() { throw new TypeError("bad type"); }
            export function text() { throw "just text"; }
            export function nothing() { throw undefined; }
            export const value = (v) => v;
            export const big = () => 1n;
            export const circular = () => { const a = {}; a.a = a; return a; };
            export const fn = () => () => 1;
            export const undef = () => undefined;
            export const nested = () => ({ f() {}, u: undefined, n: NaN, d: new Date(0), list: [undefined] });
            export const notAFunction = 5;
            export const stalled = () => new Promise(() => {});
            export const detached = () => { Promise.reject(new Error("detached")); return 1; };
            "#,
        )
        .await;
        let thrown = |out: &Outcome| match &out.result {
            Err(WebError::Thrown { message, stack }) => (message.clone(), stack.clone()),
            other => panic!("not thrown: {other:?}"),
        };
        let (message, stack) = thrown(&iso.invoke("boom", "null", SECOND).await);
        assert_eq!(message, "it broke");
        assert!(stack.contains("at boom") && !stack.contains("ext:") && stack.lines().count() <= 8, "{stack}");
        assert_eq!(thrown(&iso.invoke("typed", "null", SECOND).await).0, "TypeError: bad type");
        assert_eq!(thrown(&iso.invoke("text", "null", SECOND).await).0, "just text");
        assert_eq!(thrown(&iso.invoke("nothing", "null", SECOND).await).0, "undefined");
        assert!(iso.is_reusable(), "a throw is not a reason to drop the isolate");

        assert_eq!(run(&mut iso, "value", json!({"a": [1, "x", null, true]})).await, json!({"a": [1, "x", null, true]}));
        assert!(matches!(iso.invoke("big", "null", SECOND).await.result, Err(WebError::BadResult(m)) if m.contains("BigInt")));
        assert!(matches!(iso.invoke("circular", "null", SECOND).await.result, Err(WebError::BadResult(m)) if m.contains("circular")));
        assert!(matches!(iso.invoke("fn", "null", SECOND).await.result, Err(WebError::BadResult(m)) if m.contains("function")));
        assert_eq!(iso.invoke("undef", "null", SECOND).await.result.as_deref(), Ok("null"));
        assert_eq!(
            iso.invoke("nested", "null", SECOND).await.result.as_deref(),
            Ok(r#"{"n":null,"d":"1970-01-01T00:00:00.000Z","list":[null]}"#)
        );
        assert_eq!(iso.invoke("missing", "null", SECOND).await.result, Err(WebError::NoSuchExport("missing".into())));
        assert_eq!(iso.invoke("notAFunction", "null", SECOND).await.result, Err(WebError::NoSuchExport("notAFunction".into())));
        assert_eq!(iso.invoke("stalled", "null", SECOND).await.result, Err(WebError::Stalled));
        assert!(iso.is_reusable());
        // A rejection nobody handles fails the call, as in the strict tier.
        assert!(matches!(iso.invoke("detached", "null", SECOND).await.result, Err(WebError::Thrown { message, .. }) if message.contains("detached")));
    }

    #[tokio::test]
    async fn arguments_and_results_are_capped_at_one_mib_and_must_be_json() {
        let mut iso = loaded("export const echo = (v) => v; export const huge = () => 'x'.repeat(2 * 1024 * 1024);").await;
        let cap = crate::limits::MAX_API_BODY_BYTES as usize;
        assert_eq!(cap, 1024 * 1024);
        let at_cap = format!("\"{}\"", "a".repeat(cap - 2));
        assert_eq!(at_cap.len(), cap);
        let out = iso.invoke("echo", &at_cap, 10 * SECOND).await;
        assert_eq!(out.result.as_deref().map(str::len), Ok(cap));
        let over = format!("\"{}\"", "a".repeat(cap - 1));
        assert_eq!(
            iso.invoke("echo", &over, SECOND).await.result,
            Err(WebError::ArgsTooLarge { len: cap + 1, max: cap })
        );
        assert!(matches!(iso.invoke("echo", "{not json", SECOND).await.result, Err(WebError::BadArgs(_))));
        assert!(matches!(
            iso.invoke("huge", "null", 10 * SECOND).await.result,
            Err(WebError::ResultTooLarge { max, .. }) if max == cap
        ));
        assert!(iso.is_reusable());
    }

    #[tokio::test]
    async fn a_bad_artifact_fails_to_load() {
        let mut iso = WebIsolate::new(WebLimits::default());
        for (code, needle) in [
            ("export const = ;", "Unexpected token"),
            ("throw new Error('top level');", "top level"),
            ("import x from 'node:fs'; export default x;", "Module loading is not supported"),
            ("await new Promise(() => {}); export {};", "never"),
        ] {
            let err = iso.load("bad", 1, code, &BTreeMap::new()).await.unwrap_err();
            assert!(matches!(&err, WebError::Load(m) if m.contains(needle)), "{code}: {err}");
            assert_eq!(iso.invoke("x", "null", SECOND).await.result, Err(WebError::NotLoaded));
        }
        // Top-level await that settles is fine, and a failed load did not poison the isolate.
        iso.load("ok", 1, "const v = await Promise.resolve(41); export const f = () => v + 1;", &BTreeMap::new())
            .await
            .unwrap();
        assert_eq!(iso.invoke("f", "null", SECOND).await.result.as_deref(), Ok("42"));
    }

    #[tokio::test]
    async fn a_timer_started_at_the_top_level_is_cancelled_with_the_load() {
        let mut iso = loaded(
            "let hit = 0; setTimeout(() => { hit++; console.log('late'); }, 30); export const peek = () => new Promise((r) => setTimeout(() => r(hit), 100));",
        )
        .await;
        let out = iso.invoke("peek", "null", 5 * SECOND).await;
        assert_eq!(out.result.as_deref(), Ok("0"));
        assert!(out.logs.is_empty());
    }

    #[tokio::test]
    async fn abort_signal_timeout_exposes_no_timer_object_and_cannot_be_taken_over() {
        let mut iso = loaded(
            r#"
            export function exposure() {
              const s = AbortSignal.timeout(1);
              const exposed = Reflect.ownKeys(s).filter((k) => {
                let v;
                try { v = s[k]; } catch { return false; }
                return v !== null && typeof v === "object" && "_timerId" in v;
              });
              // The takeover that works on deno_web's own implementation.
              const key = Object.getOwnPropertySymbols(s).find((k) => typeof s[k]?._timerId === "number");
              if (key) {
                const t = s[key];
                t._destroyed = true;
                t._onTimeout = () => console.log("still here");
                t._repeat = 1;
              }
              return { exposed: exposed.length, found: key !== undefined };
            }
            export async function peek() {
              await new Promise((r) => setTimeout(r, 100));
              return "quiet";
            }
            export async function viaSignal() {
              const s = AbortSignal.timeout(20);
              await new Promise((r) => s.addEventListener("abort", r));
              const bad = [];
              for (const args of [[], [-1], ["x"]]) {
                try { AbortSignal.timeout(...args); bad.push("no error"); } catch (e) { bad.push(e.name); }
              }
              return [s.aborted, s.reason.name, s.reason.message, bad];
            }
            "#,
        )
        .await;
        let out = run(&mut iso, "exposure", Value::Null).await;
        assert_eq!(out, json!({"exposed": 0, "found": false}));
        assert!(iso.is_reusable());
        let out = iso.invoke("peek", "null", 5 * SECOND).await;
        assert_eq!(out.result.as_deref(), Ok("\"quiet\""));
        assert!(out.logs.is_empty(), "{:?}", texts(&out.logs));
        assert!(iso.is_reusable());
        // A promise that only settles through the signal's timer works (it used to stall).
        let out = run(&mut iso, "viaSignal", Value::Null).await;
        assert_eq!(
            out,
            json!([true, "TimeoutError", "The operation was aborted due to timeout", ["TypeError", "TypeError", "TypeError"]])
        );
    }

    #[tokio::test]
    async fn abort_signal_timeout_with_a_huge_delay_does_not_fire_at_once() {
        // The timer's own conversion wraps 2**31 to a negative delay and 2**32 + 5 to 5 ms.
        let mut iso = loaded(
            r#"
            export async function f() {
              const signals = [2 ** 31, 2 ** 31 - 1, 2 ** 32 + 5, Number.MAX_SAFE_INTEGER]
                .map((ms) => AbortSignal.timeout(ms));
              await new Promise((r) => setTimeout(r, 100));
              return signals.map((s) => s.aborted);
            }
            "#,
        )
        .await;
        assert_eq!(run(&mut iso, "f", Value::Null).await, json!([false, false, false, false]));
        assert!(iso.is_reusable());
    }

    #[tokio::test]
    async fn crypto_internals_are_gone_and_survive_a_reload() {
        let mut iso = WebIsolate::new(WebLimits::default());
        let first = "export const f = () => crypto.subtle.digest('SHA-256', new Uint8Array(4)).then((d) => d.byteLength);";
        iso.load("a", 1, first, &BTreeMap::new()).await.unwrap();
        assert_eq!(run(&mut iso, "f", Value::Null).await, 32);
        // A second artifact on the same isolate: its runtime replaces the first one's on this
        // thread. Its top level must not be able to mint keys through the internal statics.
        iso.load(
            "b",
            1,
            r#"
            const statics = {
              Crypto: ["registerSymbols", "create"],
              SubtleCrypto: ["create"],
              CryptoKey: ["importSync", "exportNodeMaterial", "fromCloneData"],
            };
            const seen = Object.entries(statics).flatMap(([cls, names]) =>
              names.map((n) => cls + "." + n + ": " + typeof globalThis[cls][n]));
            const imported = typeof CryptoKey.importSync;
            const key = await crypto.subtle.generateKey(
              { name: "HMAC", hash: "SHA-256" }, true, ["sign"]);
            // A clone no longer becomes a key (it used to be rebuilt by `fromCloneData`).
            const cloned = (() => {
              try { return structuredClone(key) instanceof CryptoKey; } catch { return false; }
            })();
            export const f = () => [seen, imported, key.type, cloned];
            "#,
            &BTreeMap::new(),
        )
        .await
        .unwrap();
        let out = run(&mut iso, "f", Value::Null).await;
        assert_eq!(
            out,
            json!([
                [
                    "Crypto.registerSymbols: undefined",
                    "Crypto.create: undefined",
                    "SubtleCrypto.create: undefined",
                    "CryptoKey.importSync: undefined",
                    "CryptoKey.exportNodeMaterial: undefined",
                    "CryptoKey.fromCloneData: undefined",
                ],
                "undefined",
                "secret",
                false
            ])
        );
        assert!(iso.is_reusable());
    }

    #[tokio::test]
    async fn only_one_web_runtime_is_alive_per_thread() {
        let first = loaded("export const x = 1;").await;
        let mut second = WebIsolate::new(WebLimits::default());
        let err = second.load("h", 1, "export const x = () => 2;", &BTreeMap::new()).await.unwrap_err();
        assert!(matches!(&err, WebError::Load(m) if m.contains("another web runtime")), "{err:?}");
        assert!(!second.is_reusable());
        // Dropping the first one frees the thread.
        drop(first);
        second.load("h", 1, "export const x = () => 2;", &BTreeMap::new()).await.unwrap();
        assert_eq!(run(&mut second, "x", Value::Null).await, 2);
        // A load that replaces the runtime of the same isolate is not "a second one".
        second.load("h", 2, "export const x = () => 3;", &BTreeMap::new()).await.unwrap();
        assert_eq!(run(&mut second, "x", Value::Null).await, 3);
    }

    #[tokio::test]
    async fn continuations_that_spin_after_the_deadline_are_terminated_too() {
        // Many digests complete while the handler is still busy; once it returns, the cleanup
        // delivers the completions and every continuation spins. The first one is stopped by the
        // watchdog, the rest must not get to run unbounded.
        let mut iso = loaded(
            r#"export function f() {
                 for (let i = 0; i < 200; i++) {
                   crypto.subtle.digest("SHA-256", new Uint8Array(16)).then(() => { for (;;) {} });
                 }
                 const end = Date.now() + 100;
                 while (Date.now() < end) {}
                 return 1;
               }"#,
        )
        .await;
        let started = std::time::Instant::now();
        let out = iso.invoke("f", "null", Duration::from_millis(300)).await;
        assert_eq!(out.result, Err(WebError::TimedOut));
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
        assert!(!iso.is_reusable());
    }

    #[tokio::test]
    async fn webcrypto_work_is_capped() {
        let mut iso = loaded(
            r#"
            const subtle = crypto.subtle;
            const outcome = async (fn) => {
              try { const v = await fn(); return v instanceof ArrayBuffer ? "ok:" + v.byteLength : "ok"; }
              catch (e) { return e.name; }
            };
            const rsa = (modulusLength, publicExponent = new Uint8Array([1, 0, 1])) =>
              ({ name: "RSA-OAEP", modulusLength, publicExponent, hash: "SHA-256" });
            export async function caps() {
              const out = {};
              const salt = new Uint8Array(8);
              const pbkdf2 = await subtle.importKey("raw", new Uint8Array(8), "PBKDF2", false, ["deriveBits", "deriveKey"]);
              const bits = (iterations, length = 256) =>
                subtle.deriveBits({ name: "PBKDF2", hash: "SHA-256", salt, iterations }, pbkdf2, length);
              out.pbkdf2 = [
                await outcome(() => bits(1000)),
                await outcome(() => bits(100000)),
                await outcome(() => bits(100001)),
                await outcome(() => bits(4e9)),
                await outcome(() => bits(-1)),
                await outcome(() => bits(2 ** 32 + 5)),
                await outcome(() => bits(10, 4104)),
                await outcome(() => bits(10, 4096)),
              ];
              out.pbkdf2Key = [
                await outcome(() => subtle.deriveKey({ name: "PBKDF2", hash: "SHA-256", salt, iterations: 1e9 }, pbkdf2, { name: "AES-GCM", length: 256 }, true, ["encrypt"])),
                await outcome(() => subtle.deriveKey({ name: "PBKDF2", hash: "SHA-256", salt, iterations: 10 }, pbkdf2, { name: "HMAC", hash: "SHA-256", length: 4e9 }, true, ["sign"])),
                await outcome(() => subtle.deriveKey({ name: "PBKDF2", hash: "SHA-256", salt, iterations: 10 }, pbkdf2, { name: "AES-GCM", length: 256 }, true, ["encrypt"])),
              ];
              // Each member is read once: the checked value is the one deno_crypto gets.
              let reads = 0;
              const sneaky = { name: "PBKDF2", hash: "SHA-256", salt, get iterations() { return ++reads === 1 ? 1000 : 4e9; } };
              out.getter = [await outcome(() => subtle.deriveBits(sneaky, pbkdf2, 256)), reads];
              let namesRead = 0;
              const sneakyName = { get name() { return ++namesRead === 1 ? "PBKDF2" : "Argon2id"; }, hash: "SHA-256", salt, iterations: 10 };
              out.nameGetter = [await outcome(() => subtle.deriveBits(sneakyName, pbkdf2, 256)), namesRead];

              const argon = await subtle.importKey("raw", new Uint8Array(8), "Argon2id", false, ["deriveBits", "deriveKey"]);
              const params = (name) => ({ name, memory: 8, passes: 1, parallelism: 1, nonce: salt });
              out.argon2 = [];
              for (const name of ["Argon2id", "Argon2i", "Argon2d", "argon2id", "ARGON2D"]) {
                out.argon2.push(await outcome(() => subtle.deriveBits(params(name), argon, 256)));
              }
              out.argon2.push(await outcome(() => subtle.deriveBits({ ...params("Argon2id"), memory: 4294967295 }, argon, 256)));
              out.argon2.push(await outcome(() => subtle.deriveKey(params("Argon2id"), argon, { name: "AES-GCM", length: 256 }, true, ["encrypt"])));
              out.argon2.push(await outcome(() => subtle.deriveBits("Argon2id", argon, 256)));

              out.rsa = [
                await outcome(() => subtle.generateKey(rsa(8192), true, ["encrypt", "decrypt"])),
                await outcome(() => subtle.generateKey(rsa(4097), true, ["encrypt", "decrypt"])),
                await outcome(() => subtle.generateKey(rsa(2 ** 32 + 512), true, ["encrypt", "decrypt"])),
                await outcome(() => subtle.generateKey(rsa(-1), true, ["encrypt", "decrypt"])),
                await outcome(() => subtle.generateKey({ ...rsa(8192), name: "rsa-pss" }, true, ["sign", "verify"])),
                await outcome(() => subtle.generateKey(rsa(2048, new Uint8Array(100)), true, ["encrypt", "decrypt"])),
              ];
              let sizeReads = 0;
              const key = await subtle.generateKey(
                { name: "RSA-OAEP", get modulusLength() { return ++sizeReads === 1 ? 512 : 1e9; }, publicExponent: new Uint8Array([1, 0, 1]), hash: "SHA-256" },
                true, ["encrypt", "decrypt"],
              );
              out.rsaSnapshot = [key.privateKey.algorithm.modulusLength, sizeReads];

              out.mac = [
                await outcome(() => subtle.generateKey({ name: "HMAC", hash: "SHA-256", length: 4097 }, true, ["sign"])),
                await outcome(() => subtle.generateKey({ name: "HMAC", hash: "SHA-256", length: 4e9 }, true, ["sign"])),
                await outcome(() => subtle.generateKey({ name: "HMAC", hash: "SHA-256", length: 256 }, true, ["sign"])),
                await outcome(() => subtle.generateKey({ name: "KMAC128", length: 4e9 }, true, ["sign"])),
                await outcome(() => subtle.generateKey({ name: "AES-GCM", length: 256 }, true, ["encrypt"])),
                await outcome(() => subtle.generateKey({ name: "ECDSA", namedCurve: "P-256" }, true, ["sign"])),
              ];
              out.xof = [
                await outcome(() => subtle.digest({ name: "cSHAKE128", outputLength: 2 ** 21 }, new Uint8Array(1))),
                await outcome(() => subtle.digest({ name: "cSHAKE128", outputLength: 4e9 }, new Uint8Array(1))),
                await outcome(() => subtle.digest({ name: "cSHAKE128", outputLength: 256 }, new Uint8Array(1))),
                await outcome(() => subtle.digest("SHA-256", new Uint8Array(1))),
              ];
              out.shape = [subtle.deriveBits.length, subtle.deriveKey.length, subtle.generateKey.length, subtle.digest.length,
                Object.getPrototypeOf(subtle).deriveBits === subtle.deriveBits, crypto.subtle === subtle];
              return out;
            }
            "#,
        )
        .await;
        let out = iso.invoke("caps", "null", 60 * SECOND).await;
        let out: Value = serde_json::from_str(&out.result.expect("caps ran")).unwrap();
        assert_eq!(
            out["pbkdf2"],
            json!(["ok:32", "ok:32", "OperationError", "OperationError", "TypeError", "TypeError", "OperationError", "ok:512"])
        );
        assert_eq!(out["pbkdf2Key"], json!(["OperationError", "OperationError", "ok"]));
        assert_eq!(out["getter"], json!(["ok:32", 1]));
        assert_eq!(out["nameGetter"], json!(["ok:32", 1]));
        assert_eq!(out["argon2"], json!(vec!["NotSupportedError"; 8]));
        assert_eq!(
            out["rsa"],
            json!(["OperationError", "OperationError", "TypeError", "TypeError", "OperationError", "OperationError"])
        );
        assert_eq!(out["rsaSnapshot"], json!([512, 1]));
        assert_eq!(out["mac"], json!(["OperationError", "OperationError", "ok", "OperationError", "ok", "ok"]));
        assert_eq!(out["xof"], json!(["OperationError", "OperationError", "ok:32", "ok:32"]));
        assert_eq!(out["shape"], json!([2, 5, 3, 2, true, true]));
        assert!(iso.is_reusable());
    }

    /// Every op of the table, by name. A crate bump that adds one (a socket, a file, a process)
    /// fails here until someone reads what it does and adds it on purpose. None of these opens a
    /// connection or touches the file system or the environment.
    const ALLOWED_OPS: &[&str] = &[
        "op_abort_wasm_streaming", "op_add", "op_add_async", "op_add_main_module_handler",
        "op_base64_atob", "op_base64_btoa", "op_base64_decode", "op_base64_decode_into",
        "op_base64_encode_from_buffer", "op_base64url_decode", "op_base64url_decode_into",
        "op_base64url_encode_from_buffer", "op_blob_clone_part", "op_blob_create_object_url",
        "op_blob_create_part", "op_blob_from_object_url", "op_blob_read_part",
        "op_blob_remove_part", "op_blob_revoke_object_url", "op_blob_slice_part",
        "op_broadcast_deserialize", "op_broadcast_free", "op_broadcast_recv",
        "op_broadcast_send", "op_broadcast_serialize", "op_broadcast_subscribe",
        "op_broadcast_unsubscribe", "op_cancel_handle", "op_cancel_read", "op_close",
        "op_compile_function", "op_compression_finish", "op_compression_new",
        "op_compression_write", "op_console_css_to_ansi", "op_console_format_value",
        "op_console_get_string_width", "op_console_inspect", "op_console_inspect_args",
        "op_console_parse_css", "op_console_parse_css_color", "op_console_quote_string",
        "op_console_strip_vt", "op_crypto_is_seeded", "op_crypto_random_uuid_batch",
        "op_current_user_call_site", "op_decode", "op_defer", "op_deserialize",
        "op_destructure_error", "op_dispatch_exception", "op_drain_pending_rejections",
        "op_encode", "op_encode_binary_string", "op_encoding_decode",
        "op_encoding_decode_single", "op_encoding_decode_utf8",
        "op_encoding_decode_utf8_ascii_only", "op_encoding_encode_into",
        "op_encoding_encode_into_fallback", "op_encoding_new_decoder",
        "op_encoding_normalize_label", "op_error_async", "op_error_async_deferred",
        "op_eval_context", "op_event_loop_has_more_work",
        "op_geometry_get_enable_css_parser_features", "op_geometry_matrix_set_matrix_value",
        "op_geometry_matrix_to_string", "op_get_constructor_name",
        "op_get_ext_import_meta_proto", "op_get_extras_binding_object",
        "op_get_non_index_property_names", "op_get_promise_details", "op_get_proxy_details",
        "op_immediate_check", "op_import_sync", "op_import_sync_with_source",
        "op_is_any_array_buffer", "op_is_arguments_object", "op_is_array_buffer",
        "op_is_array_buffer_view", "op_is_async_function", "op_is_big_int_object",
        "op_is_boolean_object", "op_is_boxed_primitive", "op_is_data_view", "op_is_date",
        "op_is_generator_function", "op_is_generator_object", "op_is_map",
        "op_is_map_iterator", "op_is_module_namespace_object", "op_is_native_error",
        "op_is_number_object", "op_is_promise", "op_is_proxy", "op_is_reg_exp", "op_is_set",
        "op_is_set_iterator", "op_is_shared_array_buffer", "op_is_string_object",
        "op_is_symbol_object", "op_is_terminal", "op_is_typed_array", "op_is_weak_map",
        "op_is_weak_set", "op_lazy_load_esm", "op_leak_tracing_enable", "op_leak_tracing_get",
        "op_leak_tracing_get_all", "op_leak_tracing_submit", "op_load_ext_script",
        "op_lock_manager_await_lock", "op_lock_manager_await_steal", "op_lock_manager_cancel",
        "op_lock_manager_is_stolen", "op_lock_manager_query", "op_lock_manager_release",
        "op_lock_manager_request", "op_memory_usage", "op_message_port_create_entangled",
        "op_message_port_post_message", "op_message_port_post_message_raw",
        "op_message_port_recv_message", "op_message_port_recv_message_sync", "op_now",
        "op_op_names", "op_panic", "op_pipe", "op_preview_entries", "op_print", "op_read",
        "op_read_all", "op_read_sync", "op_readable_stream_resource_allocate",
        "op_readable_stream_resource_allocate_sized",
        "op_readable_stream_resource_await_close", "op_readable_stream_resource_close",
        "op_readable_stream_resource_get_sink", "op_readable_stream_resource_write_buf",
        "op_readable_stream_resource_write_error", "op_readable_stream_resource_write_sync",
        "op_ref_op", "op_resources", "op_run_microtasks", "op_serialize",
        "op_set_captured_bootstrap", "op_set_format_exception_callback",
        "op_set_handled_promise_rejection_handler", "op_set_promise_hooks",
        "op_set_wasm_streaming_callback", "op_shutdown", "op_str_byte_length",
        "op_structured_clone", "op_time_origin", "op_timer_now", "op_timer_schedule",
        "op_timer_track", "op_timer_untrack", "op_try_close", "op_unref_op",
        "op_url_get_serialization", "op_url_parse", "op_url_parse_search_params",
        "op_url_parse_with_base", "op_url_reparse", "op_url_stringify_search_params",
        "op_urlpattern_parse", "op_urlpattern_process_match_input", "op_vitral_invocation_id",
        "op_vitral_log", "op_void_async", "op_void_async_deferred", "op_void_sync",
        "op_wasm_streaming_feed", "op_wasm_streaming_set_url", "op_write", "op_write_all",
        "op_write_sync", "op_write_type_error",
    ];

    /// Names that are not `op_*`: classes and methods of the native objects (console, crypto,
    /// geometry, ...). Pinned for the same reason.
    const ALLOWED_OBJECT_MEMBERS: &[&str] = &[
        "CSSRule", "CSSStyleSheet", "Console", "Crypto", "CryptoKey", "DOMMatrix",
        "DOMMatrixReadOnly", "DOMPoint", "DOMPointReadOnly", "DOMQuad", "DOMRect",
        "DOMRectReadOnly", "ImageData", "SubtleCrypto", "a", "algorithm", "assert", "b",
        "bottom", "c", "clear", "colorSpace", "count", "countReset", "create", "cssRules",
        "cssText", "d", "data", "debug", "decapsulateBits", "decapsulateKey", "decrypt",
        "deriveBits", "deriveKey", "digest", "dir", "e", "encapsulateBits", "encapsulateKey",
        "encrypt", "error", "exportKey", "exportNodeMaterial", "extractable", "f", "flipX",
        "flipY", "fromCloneData", "fromFloat32Array", "fromFloat64Array", "fromMatrix",
        "fromPoint", "fromQuad", "fromRect", "generateKey", "getBounds", "getPublicKey",
        "getRandomValues", "height", "importKey", "importSync", "indentLevel", "info",
        "inverse", "invertSelf", "is2D", "isIdentity", "left", "log", "m11", "m12", "m13",
        "m14", "m21", "m22", "m23", "m24", "m31", "m32", "m33", "m34", "m41", "m42", "m43",
        "m44", "matrixTransform", "multiply", "multiplySelf", "p1", "p2", "p3", "p4",
        "pixelFormat", "preMultiplySelf", "randomUUID", "registerSymbols", "replace",
        "replaceSync", "right", "rotate", "rotateAxisAngle", "rotateAxisAngleSelf",
        "rotateFromVector", "rotateFromVectorSelf", "rotateSelf", "scale", "scale3d",
        "scale3dSelf", "scaleNonUniform", "scaleSelf", "sign", "skewX", "skewXSelf", "skewY",
        "skewYSelf", "subtle", "supports", "table", "time", "timeEnd", "timeLog",
        "toFloat32Array", "toFloat64Array", "toJSON", "top", "transformPoint", "translate",
        "translateSelf", "type", "unwrapKey", "usages", "verify", "w", "warn", "width",
        "wrapKey", "x", "y", "z",
    ];

    #[tokio::test]
    async fn op_table_is_the_allowlist() {
        let iso = loaded("export const x = 1;").await;
        let names = iso.web.as_ref().unwrap().op_names();
        let (ops, members): (Vec<&str>, Vec<&str>) = names.into_iter().partition(|n| n.starts_with("op_"));
        let diff = |found: &[&str], allowed: &[&str]| {
            let mut found: Vec<&str> = found.to_vec();
            found.sort_unstable();
            found.dedup();
            let extra: Vec<&&str> = found.iter().filter(|n| !allowed.contains(n)).collect();
            let gone: Vec<&&str> = allowed.iter().filter(|n| !found.contains(n)).collect();
            (extra.is_empty() && gone.is_empty(), format!("not allowed: {extra:?}; allowed but missing: {gone:?}"))
        };
        let (same, why) = diff(&ops, ALLOWED_OPS);
        assert!(same, "{why}");
        let (same, why) = diff(&members, ALLOWED_OBJECT_MEMBERS);
        assert!(same, "{why}");
        // Belt and braces: the names a network, file system or process extension would bring.
        for name in ops.iter().chain(members.iter()) {
            for bad in ["fetch", "net_", "tcp", "udp", "tls", "http", "fs_", "spawn", "ffi", "dlopen", "listen", "connect"] {
                assert!(!name.contains(bad), "{name}");
            }
        }
    }
}
