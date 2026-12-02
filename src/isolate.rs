use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Once, mpsc};
use std::time::Duration;

use deno_core::JsRuntime;
use deno_core::RuntimeOptions;
use deno_core::extension;
use deno_core::op2;
use deno_error::JsErrorBox;
use serde_json::Value;
use tokio::sync::{mpsc as tokio_mpsc, oneshot};

use crate::cmd::{self, Cmd};

pub enum Fail {
    /// The caller or the scene made a mistake.
    User(String),
    /// sqlx, the pool or an engine lock.
    Internal(String),
    Retry,
}

/// What the caller sees when the watchdog stopped the execution.
pub const TIMED_OUT: &str = "timed out";
/// Text of `CallFail::NotLoggedIn`.
pub const NOT_LOGGED_IN: &str = "NOT_LOGGED_IN";
/// Text of `CallFail::Busy` (and of `Busy`).
pub const BUSY: &str = "server busy";
/// Text of `CallFail::Reread`.
pub const REREAD: &str = "retry read";
/// Text of `CallFail::Unnumbered`.
pub const UNNUMBERED: &str = "visible commit without a number";

/// Failure of a query or mutation. The class is set where the failure originates, not by reading the text: a scene
/// that throws `NOT_LOGGED_IN` or `server busy` is a `Caller` (or an `Internal`, if it saw an
/// engine failure first), never one of the variants the engine builds itself.
pub enum CallFail {
    Caller(String),
    Internal(String),
    /// A tenant limit (`quota.rs`): 429 with `Retry-After`.
    Limited(Box<crate::quota::Limited>),
    /// The function does not exist for the caller (not registered or internal): 404 over HTTP. Carries the
    /// full text, `function not registered: <name>`.
    NotRegistered(String),
    /// The native session is no longer live: 401 over HTTP. Text `NOT_LOGGED_IN`.
    NotLoggedIn,
    /// No free isolate in time: 503 on a route; the WebSocket shows it as is. Engine-side.
    Busy,
    /// The function needs a runtime this engine does not have (a Node action with `VITRAL_NODE`
    /// unset): 503 over HTTP, with this text, which says what to enable. Engine-side.
    Unavailable(String),
    /// The query's snapshot collided with a write: `query::run` reads it again. Engine-side.
    Reread,
    /// The snapshot saw an in-scope commit without a number and could not be labeled: it gets numbered and reread.
    /// Engine-side.
    Unnumbered,
}

impl From<crate::quota::Limited> for CallFail {
    fn from(limited: crate::quota::Limited) -> Self {
        Self::Limited(Box::new(limited))
    }
}

/// The isolate group had no free isolate within the deadline (`server busy`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Busy;

impl From<Busy> for CallFail {
    fn from(_: Busy) -> Self {
        Self::Busy
    }
}

impl CallFail {
    pub fn caller(message: impl Into<String>) -> Self {
        Self::Caller(message.into())
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::Internal(message.into())
    }

    /// `function not registered: <name>`.
    pub fn not_registered(name: &str) -> Self {
        Self::NotRegistered(format!("function not registered: {name}"))
    }

    pub fn message(&self) -> &str {
        match self {
            Self::Caller(message)
            | Self::Internal(message)
            | Self::NotRegistered(message)
            | Self::Unavailable(message) => message,
            Self::Limited(limited) => &limited.message,
            Self::NotLoggedIn => NOT_LOGGED_IN,
            Self::Busy => BUSY,
            Self::Reread => REREAD,
            Self::Unnumbered => UNNUMBERED,
        }
    }

    /// An engine failure (not the caller's, nor a limit): counts as an error in the tenant's
    /// metrics and the client does not see its details.
    pub fn is_engine(&self) -> bool {
        matches!(
            self,
            Self::Internal(_)
                | Self::Busy
                | Self::Unavailable(_)
                | Self::Reread
                | Self::Unnumbered
        )
    }

    /// What an external client (WebSocket) sees: the scene's error as is; an engine
    /// failure (SQL, isolate, registry) as "internal error", with the details only in the log.
    pub fn public_message(&self, what: &str) -> String {
        match self {
            Self::Caller(message) | Self::NotRegistered(message) | Self::Unavailable(message) => {
                message.clone()
            }
            Self::NotLoggedIn => NOT_LOGGED_IN.into(),
            Self::Limited(limited) => limited.message.clone(),
            Self::Busy => BUSY.into(),
            Self::Internal(_) | Self::Reread | Self::Unnumbered => {
                eprintln!("{what} failed: {:?}", crate::envvars::logged(self.message()));
                "internal error".into()
            }
        }
    }

    pub fn into_message(self) -> String {
        match self {
            Self::Caller(message)
            | Self::Internal(message)
            | Self::NotRegistered(message)
            | Self::Unavailable(message) => message,
            Self::Limited(limited) => limited.message,
            other => other.message().to_string(),
        }
    }

    /// If this execution already saw an engine failure, the text is kept but the class is not.
    pub fn as_engine(self, fault: bool) -> Self {
        if fault {
            Self::internal(self.into_message())
        } else {
            self
        }
    }
}

impl std::fmt::Display for CallFail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

pub struct DbRequest {
    pub cmd: Cmd,
    pub reply: mpsc::SyncSender<Result<Value, Fail>>,
}

struct Active {
    tx: tokio_mpsc::UnboundedSender<DbRequest>,
    op_timeout: Duration,
    /// This execution's token: the template passes it on every op. An op with a different token comes from
    /// a callback left over from an earlier call and is rejected.
    token: String,
    /// This call's `console.*` lines (`logs.rs`); without a `Sink`, they are dropped.
    logs: Option<Arc<crate::logs::Sink>>,
}

// Each isolate thread has a single JsRuntime. The op runs on that thread,
// so the bridge lives in a thread-local rather than in the OpState.
thread_local! {
    static BRIDGE: RefCell<Option<Active>> = const { RefCell::new(None) };
    // JS only returns text. This thread remembers whether the engine flagged the failure.
    static ENGINE_FAULT: Cell<bool> = const { Cell::new(false) };
}

struct Job {
    source: String,
    timeout: Duration,
    bridge: tokio_mpsc::UnboundedSender<DbRequest>,
    op_timeout: Duration,
    done: Option<oneshot::Sender<Result<Value, CallFail>>>,
    logs: Option<Arc<crate::logs::Sink>>,
    /// When the isolate was requested and for which path (metrics).
    queued: (std::time::Instant, crate::metrics::Path),
}

extension!(vitral_ext, ops = [op_call]);

/// Splits the `script::build` text into code (the same for every call) and input.
fn split_input(mut source: String) -> (String, Option<String>) {
    match source.rfind(crate::script::INPUT_SEPARATOR) {
        Some(at) => {
            let input = source[at + 1..].to_string();
            source.truncate(at);
            (source, Some(input))
        }
        None => (source, None),
    }
}

#[op2]
#[serde]
fn op_call(
    #[string] token: String,
    #[string] op: String,
    #[serde] payload: serde_json::Value,
) -> Result<serde_json::Value, JsErrorBox> {
    let (tx, op_timeout) = BRIDGE.with(|slot| {
        let guard = slot.borrow();
        // A scene error, not an engine one: it is the stale callback that fails, not the current call.
        let active = guard.as_ref().ok_or_else(|| js_err("op outside its call"))?;
        if active.token != token {
            return Err(js_err("op outside its call"));
        }
        Ok::<_, JsErrorBox>((active.tx.clone(), active.op_timeout))
    })?;
    // `console.*`: stays on this thread (does not cross to the host or wait for anyone).
    if op == "log" {
        log_line(payload);
        return Ok(Value::Null);
    }
    // `ctx.crypto.*` (G1): pure functions, also on this thread. No database, so they work in
    // queries, mutations, actions and httpActions without touching reactivity.
    if let Some(value) = crypto_op(&op, &payload) {
        return value.map_err(js_err);
    }
    let cmd = cmd::parse_cmd(&op, payload).map_err(js_err)?;
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    tx.send(DbRequest {
        cmd,
        reply: reply_tx,
    })
    .map_err(|_| js_engine("the host closed"))?;
    match reply_rx.recv_timeout(op_timeout) {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(Fail::User(message))) => Err(js_err(message)),
        Ok(Err(Fail::Internal(message))) => Err(js_engine(message)),
        Ok(Err(Fail::Retry)) => Err(js_engine("retry")),
        Err(_) => Err(js_engine("the host did not respond")),
    }
}

/// `ctx.crypto.hmacSha256(key, text)` → lowercase hex, and
/// `ctx.crypto.timingSafeEqual(a, b)` → constant-time boolean (with different lengths it is
/// `false` right away: the length of a signature is not secret). `None` if `op` is not a crypto op.
fn crypto_op(op: &str, payload: &Value) -> Option<Result<Value, String>> {
    let text = |field: &str| -> Result<&str, String> {
        payload
            .get(field)
            .and_then(Value::as_str)
            .ok_or_else(|| format!("crypto: {field} must be a string"))
    };
    match op {
        "hmacSha256" => Some((|| {
            let mac = crate::alerts::hmac_sha256(text("key")?.as_bytes(), text("text")?.as_bytes());
            Ok(Value::String(mac.iter().map(|b| format!("{b:02x}")).collect()))
        })()),
        "timingSafeEqual" => Some((|| {
            use subtle::ConstantTimeEq;
            let (a, b) = (text("a")?.as_bytes(), text("b")?.as_bytes());
            Ok(Value::Bool(a.len() == b.len() && bool::from(a.ct_eq(b))))
        })()),
        _ => None,
    }
}

fn log_line(payload: Value) {
    BRIDGE.with(|slot| {
        let guard = slot.borrow();
        let Some(sink) = guard.as_ref().and_then(|a| a.logs.as_ref()) else {
            return;
        };
        let level = payload
            .get("level")
            .and_then(Value::as_str)
            .and_then(crate::logs::Level::parse)
            .unwrap_or(crate::logs::Level::Log);
        let text = match payload.get("text") {
            Some(Value::String(text)) => text.clone(),
            _ => String::new(),
        };
        sink.push(level, text);
    });
}

fn js_err(message: impl Into<String>) -> JsErrorBox {
    JsErrorBox::generic(message.into())
}

fn js_engine(message: impl Into<String>) -> JsErrorBox {
    ENGINE_FAULT.with(|slot| slot.set(true));
    js_err(message)
}

fn take_engine_fault() -> bool {
    ENGINE_FAULT.with(|slot| slot.replace(false))
}

pub(crate) fn ensure_platform() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // This crate's cfg(test) does not recompile deno_core, so the public signature takes one argument.
        JsRuntime::init_platform(None);
    });
}

/// Counts an extra thread for as long as the thread exists (not as long as whoever requested it exists): it is
/// released when the thread and its isolate finish, or if the thread never gets created.
struct ExtraGuard;

impl Drop for ExtraGuard {
    fn drop(&mut self) {
        EXTRA.fetch_sub(1, Ordering::AcqRel);
    }
}

fn spawn_worker() -> mpsc::Sender<Job> {
    spawn_worker_with(None)
}

fn spawn_worker_with(extra: Option<ExtraGuard>) -> mpsc::Sender<Job> {
    ensure_platform();
    let (tx, rx) = mpsc::channel::<Job>();
    std::thread::Builder::new()
        .name("rf-isolate".into())
        .spawn(move || {
            let _extra = extra;
            worker_main(rx)
        })
        .expect("could not create the isolate thread");
    tx
}

/// Bans globalThis.Date and Math.random in the isolate for good, before the `reset` snapshot
/// (previously the template rewrote them on every call).
const BAN_JS: &str = r#"(() => {
  const ban = (name) => function () { throw new Error(name + " is forbidden"); };
  const D = ban("Date");
  D.now = ban("Date"); D.UTC = ban("Date"); D.parse = ban("Date");
  try { globalThis.Date = D; } catch (_err) {}
  try { globalThis.Math.random = ban("Math.random"); } catch (_err) {}
  // Work that V8 runs later, outside the call (platform tasks that the microtask checkpoint
  // does not drain) or that depends on the garbage collector: forbidden, like Date.
  const g = globalThis;
  try { g.FinalizationRegistry = ban("FinalizationRegistry"); } catch (_err) {}
  try { g.WeakRef = ban("WeakRef"); } catch (_err) {}
  try { if (g.Atomics) g.Atomics.waitAsync = ban("Atomics.waitAsync"); } catch (_err) {}
  if (g.WebAssembly) {
    for (const k of ["instantiate", "compile", "instantiateStreaming", "compileStreaming"]) {
      try { g.WebAssembly[k] = ban("WebAssembly." + k); } catch (_err) {}
    }
  }
  // Legacy RegExp statics ($1…$9, lastMatch, input…): they keep the last match from
  // any call in the context and are not properties the reset can compare.
  const statics = ["$1", "$2", "$3", "$4", "$5", "$6", "$7", "$8", "$9", "input", "$_", "lastMatch",
    "$&", "lastParen", "$+", "leftContext", "$`", "rightContext", "$'"];
  for (const k of statics) { try { delete g.RegExp[k]; } catch (_err) {} }
})()"#;

/// Takes the ops from `Deno.core` and deletes `globalThis.Deno` and `globalThis.__bootstrap`: the scene cannot reach them. The
/// `script::build` template is a function that receives this object.
const OPS_JS: &str = r#"(() => {
  const ops = Object.freeze({ __proto__: null, call: globalThis.Deno.core.ops.op_call });
  delete globalThis.Deno;
  // deno_core also leaves `core` (with all its ops) and the primordials there.
  delete globalThis.__bootstrap;
  return ops;
})()"#;

/// Saves the properties of `globalThis` and of the intrinsics at startup and returns a
/// function that puts them back as they were. It only uses references captured here, so a scene
/// that changes `Array.prototype` or `Reflect` cannot fool the reset. If something cannot be
/// restored (e.g. a frozen object), it returns false and the isolate is recreated.
const RESET_JS: &str = r#"(() => {
  const g = globalThis;
  const ownKeys = Reflect.ownKeys, getD = Reflect.getOwnPropertyDescriptor, defP = Reflect.defineProperty;
  const delP = Reflect.deleteProperty, getP = Reflect.getPrototypeOf, setP = Reflect.setPrototypeOf;
  const isExt = Reflect.isExtensible;
  // Everything reachable from globalThis within two levels (constructors, their prototypes and
  // objects such as Intl or WebAssembly with their members), with no fixed list of names.
  const targets = [];
  const add = (v) => {
    if (v === null || (typeof v !== "object" && typeof v !== "function")) return false;
    for (let i = 0; i < targets.length; i++) if (targets[i] === v) return false;
    targets[targets.length] = v;
    return true;
  };
  const walk = (o, depth) => {
    if (!add(o)) return;
    // The whole prototype chain (%TypedArray%.prototype, %IteratorPrototype%, …).
    for (let p = getP(o); p !== null && add(p); p = getP(p)) {}
    if (depth === 0) return;
    const ks = ownKeys(o);
    for (let i = 0; i < ks.length; i++) {
      const d = getD(o, ks[i]);
      if (d && "value" in d) {
        walk(d.value, depth - 1);
        const v = d.value;
        if (v !== null && (typeof v === "function" || typeof v === "object")) {
          const pd = getD(v, "prototype");
          if (pd && "value" in pd) walk(pd.value, 0);
        }
      }
    }
  };
  walk(g, 2);
  const arrIter = getP([][Symbol.iterator]());
  const extra = [getP(Uint8Array), getP(Uint8Array.prototype), arrIter, getP(arrIter),
    getP(async function () {}), getP(function* () {}), getP(getP(function* () {}).prototype),
    getP(async function* () {}), getP(new Map()[Symbol.iterator]()), getP(new Set()[Symbol.iterator]()),
    getP(""[Symbol.iterator]()), getP(function* () {}).prototype, getP(async function* () {}).prototype,
    typeof Iterator === "function" && Iterator.prototype.map ? getP([].values().map((x) => x)) : null];
  for (let i = 0; i < extra.length; i++) if (extra[i]) walk(extra[i], 1);
  // Beyond those levels: everything reachable from the intrinsics (values, getters, setters,
  // prototypes). Functions (methods such as Array.prototype.push) are frozen: nothing can be hung on
  // them and their prototype cannot change. Objects are added to the reset snapshot. Runs when the
  // isolate is created, before any scene, so Set and the methods used here are the originals.
  {
    const seen = new Set(targets);
    const queue = targets.slice();
    const funcs = [];
    const visit = (v) => {
      if (v === null || (typeof v !== "object" && typeof v !== "function") || seen.has(v)) return;
      seen.add(v);
      queue.push(v);
      if (typeof v === "function") funcs.push(v); else targets[targets.length] = v;
    };
    for (let i = 0; i < queue.length; i++) {
      const o = queue[i];
      visit(getP(o));
      const ks = ownKeys(o);
      for (let j = 0; j < ks.length; j++) {
        const d = getD(o, ks[j]);
        if (!d) continue;
        if ("value" in d) visit(d.value); else { visit(d.get); visit(d.set); }
      }
    }
    for (let i = 0; i < funcs.length; i++) Object.freeze(funcs[i]);
  }
  const saved = [];
  for (let i = 0; i < targets.length; i++) {
    const t = targets[i];
    const ks = ownKeys(t);
    const ds = [];
    for (let j = 0; j < ks.length; j++) ds[j] = getD(t, ks[j]);
    saved[i] = { t, ks, ds, p: getP(t), ext: isExt(t) };
  }
  // Object.is: with ===, a NaN (globalThis.NaN, Number.NaN) is never equal to itself.
  const is = Object.is;
  const same = (a, b) => is(a.value, b.value) && a.get === b.get && a.set === b.set &&
    a.writable === b.writable && a.enumerable === b.enumerable && a.configurable === b.configurable;
  // 1: globalThis is unchanged; 2: something was restored (the warm scene is dropped); 0: it could not be restored.
  return function reset() {
    let dirty = false;
    try {
      for (let i = 0; i < saved.length; i++) {
        const s = saved[i], t = s.t;
        if (isExt(t) !== s.ext) return 0;
        if (getP(t) !== s.p) { dirty = true; if (!setP(t, s.p)) return 0; }
        const now = ownKeys(t);
        // Shortcut: the same keys in the same order (ownKeys follows insertion order) means nothing
        // was added; previously each key was looked up in the list (quadratic, ~1.7 ms per call).
        let sameKeys = now.length === s.ks.length;
        for (let j = 0; sameKeys && j < now.length; j++) if (now[j] !== s.ks[j]) sameKeys = false;
        if (!sameKeys) {
          for (let j = 0; j < now.length; j++) {
            let known = false;
            for (let k = 0; k < s.ks.length; k++) if (s.ks[k] === now[j]) { known = true; break; }
            if (!known) { dirty = true; if (!delP(t, now[j])) return 0; }
          }
        }
        for (let j = 0; j < s.ks.length; j++) {
          const d = getD(t, s.ks[j]);
          if (d === undefined || !same(d, s.ds[j])) {
            dirty = true;
            if (!defP(t, s.ks[j], s.ds[j])) return 0;
          }
        }
      }
      return dirty ? 2 : 1;
    } catch (_) {
      return 0;
    }
  };
})()"#;

struct Fresh {
    runtime: JsRuntime,
    /// The ops the template receives (`OPS_JS`).
    ops: deno_core::v8::Global<deno_core::v8::Value>,
    reset: deno_core::v8::Global<deno_core::v8::Function>,
    out_of_memory: Arc<AtomicBool>,
    /// Warm scene: the call function returned by the `script::build` template, with the
    /// hash of its code. As long as the code is the same and globalThis stays clean after each
    /// call, the next call invokes it directly, without evaluating the scene again.
    ///
    /// One scene per tenant (the input's `warm` key, see `script::build`): scene-level state
    /// left by one tenant's call is never seen by another tenant's call. Most
    /// recent first, up to `limits::warm_scenes()`.
    warm: Vec<(u64, String, deno_core::v8::Global<deno_core::v8::Function>)>,
}

fn new_runtime(rt: &tokio::runtime::Runtime) -> Fresh {
    let started = std::time::Instant::now();
    let fresh = new_runtime_inner(rt);
    crate::metrics::ISOLATE_NEW.since(started);
    fresh
}

/// Near-heap-limit policy shared by the isolate tiers: stops the execution and gives V8 headroom
/// to unwind it; the isolate is discarded afterwards. Returns the flag that says the cap was hit.
pub(crate) fn guard_heap(runtime: &mut JsRuntime, heap: usize) -> Arc<AtomicBool> {
    let out_of_memory = Arc::new(AtomicBool::new(false));
    let flag = out_of_memory.clone();
    let handle = runtime.v8_isolate().thread_safe_handle();
    runtime.add_near_heap_limit_callback(move |current, _initial| {
        // The first time it gives headroom (up to 2× the cap); if V8 calls again before stopping,
        // it grows gradually and never exceeds 8× the configured cap.
        let first = !flag.swap(true, Ordering::SeqCst);
        handle.terminate_execution();
        let next = if first {
            current.saturating_mul(2).min(heap.saturating_mul(2))
        } else {
            current.saturating_add(16 << 20)
        };
        next.max(current.saturating_add(1 << 20))
            .min(heap.saturating_mul(8))
            .max(current.saturating_add(1))
    });
    out_of_memory
}

fn new_runtime_inner(rt: &tokio::runtime::Runtime) -> Fresh {
    let _guard = rt.enter();
    let heap = crate::limits::env_usize(
        "VITRAL_ISOLATE_HEAP_MB",
        crate::limits::ISOLATE_HEAP_MAX_BYTES >> 20,
    ) << 20;
    let mut runtime = JsRuntime::new(RuntimeOptions {
        extensions: vec![vitral_ext::init()],
        create_params: Some(deno_core::v8::CreateParams::default().heap_limits(0, heap)),
        ..Default::default()
    });
    let out_of_memory = guard_heap(&mut runtime, heap);
    runtime
        .execute_script("vitral-ban.js", BAN_JS)
        .expect("isolate bans");
    let ops = runtime
        .execute_script("vitral-ops.js", OPS_JS)
        .expect("isolate ops");
    let value = runtime
        .execute_script("vitral-reset.js", RESET_JS)
        .expect("isolate prelude");
    let reset = {
        deno_core::scope!(scope, &mut runtime);
        let local = deno_core::v8::Local::new(scope, value);
        let func = deno_core::v8::Local::<deno_core::v8::Function>::try_from(local)
            .expect("reset is a function");
        deno_core::v8::Global::new(scope, func)
    };
    Fresh {
        runtime,
        ops,
        reset,
        out_of_memory,
        warm: Vec::new(),
    }
}

/// `Some(dirty)` if the global state is back to how it was at startup (`dirty`: something had to be restored);
/// `None` if it could not be cleaned.
fn reset_globals(fresh: &mut Fresh) -> Option<bool> {
    let reset = fresh.reset.clone();
    deno_core::scope!(scope, &mut fresh.runtime);
    let func = deno_core::v8::Local::new(scope, reset);
    let recv: deno_core::v8::Local<deno_core::v8::Value> = deno_core::v8::undefined(scope).into();
    let code = func
        .call(scope, recv, &[])
        .and_then(|v| v.int32_value(scope))
        .unwrap_or(0);
    match code {
        1 => Some(false),
        2 => Some(true),
        _ => None,
    }
}

fn worker_main(rx: mpsc::Receiver<Job>) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("isolate runtime");
    let mut fresh = {
        let _cpu = crate::cpu::Scope::new(crate::cpu::Area::IsoNew);
        new_runtime(&rt)
    };
    while let Ok(mut job) = rx.recv() {
        crate::metrics::ISOLATE_WAIT
            .get(job.queued.1)
            .since(job.queued.0);
        let done = job.done.take();
        let path = job.queued.1;
        let ran = std::time::Instant::now();
        let cpu0 = crate::cpu::thread_ns_opt();
        let (mut result, timed_out) = rt.block_on(run_job(&mut fresh, job));
        crate::cpu::since(
            match path {
                crate::metrics::Path::Client => crate::cpu::Area::IsoClient,
                crate::metrics::Path::Fanout => crate::cpu::Area::IsoFanout,
                crate::metrics::Path::Job => crate::cpu::Area::IsoJob,
            },
            cpu0,
        );
        crate::metrics::ISOLATE_EXEC.get(path).since(ran);
        let oom = fresh.out_of_memory.load(Ordering::SeqCst);
        if oom {
            result = Err(CallFail::caller("out of memory".to_string()));
        }
        // Every execution starts with a clean globalThis. If it could not be cleaned, or if V8 hit the
        // memory cap, the whole isolate is discarded.
        let resetting = std::time::Instant::now();
        let state = if oom || timed_out {
            None
        } else {
            let _cpu = crate::cpu::Scope::new(crate::cpu::Area::IsoReset);
            reset_globals(&mut fresh)
        };
        crate::metrics::ISOLATE_RESET.since(resetting);
        if state == Some(true) {
            // The call (or the scene while being evaluated) touched globalThis: what the scene left there has
            // been undone, so its warm function could depend on something that is gone. It is evaluated
            // again next time.
            fresh.warm.clear();
            crate::metrics::bump(crate::metrics::Counter::WarmDropped, 1);
        }
        let clean = state.is_some();
        if !clean || fresh.out_of_memory.load(Ordering::SeqCst) {
            // Dropping the old isolate and creating another one are counted together.
            let _cpu = crate::cpu::Scope::new(crate::cpu::Area::IsoNew);
            drop(fresh);
            fresh = new_runtime(&rt);
        }
        if let Some(done) = done {
            let _ = done.send(result);
        }
    }
}

/// Also returns whether the watchdog stopped the execution: in that case user microtasks may
/// still be queued and the isolate is not reused.
async fn run_job(fresh: &mut Fresh, job: Job) -> (Result<Value, CallFail>, bool) {
    take_engine_fault();
    let token = format!("{:032x}", rand::random::<u128>());
    set_bridge(Some(Active {
        tx: job.bridge,
        op_timeout: job.op_timeout,
        token: token.clone(),
        logs: job.logs,
    }));
    let handle = fresh.runtime.v8_isolate().thread_safe_handle();
    let _ = fresh.runtime.v8_isolate().cancel_terminate_execution();
    let (cancel_tx, cancel_rx) = mpsc::channel::<()>();
    let finished = std::sync::Arc::new(AtomicBool::new(false));
    let finished_timer = finished.clone();
    let fired = std::sync::Arc::new(AtomicBool::new(false));
    let fired_timer = fired.clone();
    std::thread::spawn(move || {
        if cancel_rx.recv_timeout(job.timeout).is_err() && !finished_timer.load(Ordering::SeqCst) {
            fired_timer.store(true, Ordering::SeqCst);
            handle.terminate_execution();
        }
    });
    let result = async {
        let (code, input) = split_input(job.source);
        let hash = code_hash(&code);
        let key = warm_key(input.as_deref());
        // Different code (reloaded scenes): the old warm scenes are no longer valid.
        fresh.warm.retain(|(h, _, _)| *h == hash);
        let call = match key.as_ref().and_then(|key| fresh.warm.iter().position(|(_, k, _)| k == key)) {
            Some(at) => {
                crate::metrics::bump(crate::metrics::Counter::WarmHit, 1);
                let entry = fresh.warm.remove(at);
                let func = entry.2.clone();
                fresh.warm.insert(0, entry);
                Some(func)
            }
            None => None,
        };
        let call = match call {
            Some(func) => func,
            None => {
                let global = fresh
                    .runtime
                    .execute_script("vitral-exec.js", code)
                    .map_err(|err| err.to_string())?;
                // The `script::build` template is a function (ops, token, input) that evaluates
                // the scene and returns its call function; other code (`run_fresh`) returns
                // the value directly.
                let global = match (&input, as_function(&mut fresh.runtime, &global)) {
                    (Some(text), Some(template)) => {
                        call_function(fresh, &template, &[CallArg::Ops, CallArg::Text(&token), CallArg::Text(text)])?
                    }
                    _ => global,
                };
                #[allow(deprecated)]
                let resolved = fresh
                    .runtime
                    .resolve_value(global)
                    .await
                    .map_err(|err| err.to_string())?;
                match as_function(&mut fresh.runtime, &resolved) {
                    Some(func) => {
                        crate::metrics::bump(crate::metrics::Counter::WarmMiss, 1);
                        // Without a key it is not stored: it is never shared with another call.
                        if let Some(key) = key {
                            fresh.warm.insert(0, (hash, key, func.clone()));
                            fresh.warm.truncate(crate::limits::warm_scenes());
                        }
                        func
                    }
                    None => return value_of(&mut fresh.runtime, resolved),
                }
            }
        };
        let text = input.as_deref().unwrap_or("null");
        let promise = call_function(fresh, &call, &[CallArg::Text(text), CallArg::Text(&token)])?;
        #[allow(deprecated)]
        let resolved = fresh
            .runtime
            .resolve_value(promise)
            .await
            .map_err(|err| err.to_string())?;
        value_of(&mut fresh.runtime, resolved)
    }
    .await;
    // Microtasks the scene left queued run here, still under the watchdog and with this call's bridge
    // (and log buffer), even if it failed: otherwise a `queueMicrotask` or a
    // `.then` would run at the start of the next call (which may belong to another tenant) and its
    // `console.log` would land in that call's log.
    fresh.runtime.v8_isolate().perform_microtask_checkpoint();
    finished.store(true, Ordering::SeqCst);
    let _ = cancel_tx.send(());
    set_bridge(None);
    let runtime = &mut fresh.runtime;
    let _ = runtime.v8_isolate().cancel_terminate_execution();
    let fault = take_engine_fault();
    let timed_out = fired.load(Ordering::SeqCst);
    let out = match result {
        Ok(value) => Ok(value),
        Err(message) => {
            // The watchdog flag decides, not the text: if it fired, the text may be just
            // `null` or "execution terminated" (V8's termination exception), and a scene
            // that throws "the appointment time has passed" is not `timed out`. The watchdog
            // sets `fired` before `terminate_execution`; the other V8 termination (the heap
            // cap) is rewritten by `worker_main` as `out of memory`.
            let text = if timed_out {
                TIMED_OUT.to_string()
            } else {
                clean_js_error(&message)
            };
            if fault {
                Err(CallFail::internal(text))
            } else {
                Err(CallFail::caller(text))
            }
        }
    };
    (out, timed_out)
}

/// The input's `warm` key (`script::build`). With no input or no key, none (the scene is
/// not stored).
fn warm_key(input: Option<&str>) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Key {
        warm: Option<String>,
    }
    input
        .and_then(|text| serde_json::from_str::<Key>(text).ok())
        .and_then(|k| k.warm)
}

/// A call's isolate preference: the hash of its warm scene key (none without a key).
fn affinity(source: &str) -> Option<u64> {
    let at = source.rfind(crate::script::INPUT_SEPARATOR)?;
    warm_key(Some(&source[at + 1..])).map(|key| code_hash(&key))
}

/// Known cost: `run_job` hashes the whole script (scene JS included) on every call, after
/// `script::build_checked` copied that JS into it. Linear in the bundle size; to revisit when
/// bundles carry npm packages, e.g. by hashing once per installed version.
fn code_hash(code: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    code.hash(&mut h);
    h.finish()
}

enum CallArg<'a> {
    Ops,
    Text(&'a str),
}

/// Calls `func(args…)` and returns its value, or the exception text.
fn call_function(
    fresh: &mut Fresh,
    func: &deno_core::v8::Global<deno_core::v8::Function>,
    args: &[CallArg<'_>],
) -> Result<deno_core::v8::Global<deno_core::v8::Value>, String> {
    let ops = fresh.ops.clone();
    let runtime = &mut fresh.runtime;
    deno_core::scope!(scope, runtime);
    let func = deno_core::v8::Local::new(scope, func);
    let mut values: Vec<deno_core::v8::Local<deno_core::v8::Value>> = Vec::with_capacity(args.len());
    for arg in args {
        values.push(match arg {
            CallArg::Ops => deno_core::v8::Local::new(scope, &ops),
            CallArg::Text(text) => deno_core::v8::String::new(scope, text)
                .ok_or("input too large")?
                .into(),
        });
    }
    let recv: deno_core::v8::Local<deno_core::v8::Value> = deno_core::v8::undefined(scope).into();
    deno_core::v8::tc_scope!(let tc, scope);
    match func.call(tc, recv, &values) {
        Some(v) => Ok(deno_core::v8::Global::new(tc, v)),
        None => Err(tc
            .exception()
            .map(|e| e.to_rust_string_lossy(tc))
            .unwrap_or_else(|| "call failed".into())),
    }
}

fn as_function(
    runtime: &mut JsRuntime,
    value: &deno_core::v8::Global<deno_core::v8::Value>,
) -> Option<deno_core::v8::Global<deno_core::v8::Function>> {
    deno_core::scope!(scope, runtime);
    let local = deno_core::v8::Local::new(scope, value);
    let func = deno_core::v8::Local::<deno_core::v8::Function>::try_from(local).ok()?;
    Some(deno_core::v8::Global::new(scope, func))
}

fn value_of(
    runtime: &mut JsRuntime,
    global: deno_core::v8::Global<deno_core::v8::Value>,
) -> Result<Value, String> {
    deno_core::scope!(scope, runtime);
    let local = deno_core::v8::Local::new(scope, global);
    if local.is_null() || local.is_undefined() {
        return Ok(Value::Null);
    }
    deno_core::serde_v8::from_v8(scope, local).map_err(|err| err.to_string())
}

fn set_bridge(active: Option<Active>) {
    BRIDGE.with(|slot| *slot.borrow_mut() = active);
}

pub(crate) fn clean_js_error(message: &str) -> String {
    let mut lines = Vec::new();
    for line in message.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let without = trimmed
            .strip_prefix("Uncaught ")
            .unwrap_or(trimmed)
            .strip_prefix("Error: ")
            .unwrap_or(trimmed.strip_prefix("Uncaught Error: ").unwrap_or(trimmed));
        if trimmed.starts_with("at ") || trimmed.starts_with("at\t") {
            break;
        }
        lines.push(without.to_string());
        break;
    }
    if lines.is_empty() {
        message.to_string()
    } else {
        lines.join(" ")
    }
}

/// Extra threads alive right now (see `Pool::acquire`).
static EXTRA: AtomicUsize = AtomicUsize::new(0);

struct Slot {
    tx: mpsc::Sender<Job>,
    inflight: Arc<AtomicUsize>,
}

/// Isolate groups: one for queries, mutations and subscription re-runs, and another only
/// for action bodies. An action holds its isolate while it waits on `fetch` (seconds); with a
/// single group, a few slow actions left mutations without a pool isolate and each one opened
/// a cold extra thread. An action's nested mutation (`runMutation`) uses the general group.
pub struct Pool {
    slots: Group,
    action_slots: Group,
    /// Fan-out re-runs: their own group, so they never take isolates from clients or
    /// open cold extra threads.
    fanout_slots: Group,
}

/// A group of isolates. The semaphore (one permit per isolate) is a FIFO queue: whoever waits
/// first takes the next isolate that frees up, and a later arrival cannot jump ahead.
struct Group {
    slots: Vec<Slot>,
    permits: Arc<tokio::sync::Semaphore>,
    /// Already-created extra threads that are free. An extra is not discarded after a call: it
    /// returns here warm (runtime and scene already loaded). Single-use extras would create a
    /// cold isolate on every overflow and spend CPU that slows every tenant.
    idle: Arc<std::sync::Mutex<Vec<mpsc::Sender<Job>>>>,
}

impl Group {
    fn new(threads: usize) -> Self {
        Self {
            permits: Arc::new(tokio::sync::Semaphore::new(threads)),
            slots: slots(threads),
            idle: Default::default(),
        }
    }

    /// With a permit there is at least one free slot (permits = slots). With `prefer` (the warm
    /// scene key), it searches starting from its slot: the same key lands on the same isolate and finds
    /// its warm scene. The key changes nothing else: it only picks where the call runs, never which scene it shares.
    fn take(
        &self,
        permit: tokio::sync::OwnedSemaphorePermit,
        prefer: Option<u64>,
    ) -> (mpsc::Sender<Job>, Hold) {
        let n = self.slots.len();
        let start = prefer.map_or(0, |h| (h % n as u64) as usize);
        for i in 0..n {
            let slot = &self.slots[(start + i) % n];
            if slot
                .inflight
                .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                return (slot.tx.clone(), Hold::Slot(slot.inflight.clone(), permit));
            }
        }
        unreachable!("permit without a free slot")
    }

    /// Waits up to `wait` for an isolate from the group (a busy warm one frees up in
    /// milliseconds; creating a cold one costs much more CPU). Then, with `extra`, it uses a free warm
    /// extra thread or creates one (with a global cap). With the cap full it does not reject right away:
    /// it stays in the queue until `limits::isolate_queue()` (backpressure) and only then returns
    /// "server busy". Without `extra` (fan-out), "server busy" once `wait` expires.
    async fn acquire(
        &self,
        wait: Duration,
        extra: bool,
    ) -> Result<(mpsc::Sender<Job>, Hold), Busy> {
        self.acquire_for(wait, extra, None).await
    }

    /// `acquire` with a slot preference (see `take`).
    async fn acquire_for(
        &self,
        wait: Duration,
        extra: bool,
        prefer: Option<u64>,
    ) -> Result<(mpsc::Sender<Job>, Hold), Busy> {
        if let Ok(permit) = self.permits.clone().try_acquire_owned() {
            return Ok(self.take(permit, prefer));
        }
        if extra && let Some(found) = self.reuse_extra() {
            return Ok(found);
        }
        if !wait.is_zero()
            && let Ok(Ok(permit)) =
                tokio::time::timeout(wait, self.permits.clone().acquire_owned()).await
        {
            return Ok(self.take(permit, prefer));
        }
        if !extra {
            crate::metrics::bump(crate::metrics::Counter::BusyFanout, 1);
            return Err(Busy);
        }
        if let Some(found) = self.reuse_extra() {
            return Ok(found);
        }
        if let Some(found) = self.new_extra() {
            return Ok(found);
        }
        // Extra cap full: the process is already saturated and opening more threads would only take CPU.
        // Stay in the queue (backpressure) until the deadline; clients see latency, not errors.
        let rest = crate::limits::isolate_queue().saturating_sub(wait);
        let deadline = tokio::time::Instant::now() + rest;
        loop {
            let slice = deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .min(Duration::from_millis(50));
            if slice.is_zero() {
                break;
            }
            if let Ok(Ok(permit)) =
                tokio::time::timeout(slice, self.permits.clone().acquire_owned()).await
            {
                return Ok(self.take(permit, prefer));
            }
            if let Some(found) = self.reuse_extra() {
                return Ok(found);
            }
        }
        crate::metrics::bump(crate::metrics::Counter::BusyIsolate, 1);
        Err(Busy)
    }

    fn reuse_extra(&self) -> Option<(mpsc::Sender<Job>, Hold)> {
        let tx = self.idle.lock().unwrap_or_else(|e| e.into_inner()).pop()?;
        Some((tx.clone(), Hold::Extra(Some(tx), self.idle.clone())))
    }

    fn new_extra(&self) -> Option<(mpsc::Sender<Job>, Hold)> {
        // Extra threads are capped: without it, a burst opens a thread (and an isolate) per request
        // until the process falls over.
        let max = crate::limits::env_usize(
            "VITRAL_MAX_EXTRA_ISOLATES",
            crate::limits::MAX_EXTRA_ISOLATES,
        );
        let guard = ExtraGuard;
        if EXTRA.fetch_add(1, Ordering::AcqRel) >= max {
            drop(guard);
            return None;
        }
        crate::metrics::bump(crate::metrics::Counter::IsolateOverflow, 1);
        let tx = spawn_worker_with(Some(guard));
        Some((tx.clone(), Hold::Extra(Some(tx), self.idle.clone())))
    }
}

fn slots(threads: usize) -> Vec<Slot> {
    (0..threads)
        .map(|_| Slot {
            tx: spawn_worker(),
            inflight: Arc::new(AtomicUsize::new(0)),
        })
        .collect()
}

impl Pool {
    /// `threads` general isolates (at least 2) and `action_threads` for actions (at least 1).
    pub fn new(threads: usize, action_threads: usize) -> Self {
        Self::with_fanout(threads, action_threads, crate::limits::fanout_isolates())
    }

    pub fn with_fanout(threads: usize, action_threads: usize, fanout_threads: usize) -> Self {
        Self {
            slots: Group::new(threads.max(2)),
            action_slots: Group::new(action_threads.max(1)),
            fanout_slots: Group::new(fanout_threads.max(1)),
        }
    }

    /// Takes an isolate from the matching group. `Path::Fanout` is only set by `drain_once` inside
    /// the task of each re-run group (which runs queries, never `runMutation`); clients and
    /// jobs never have it. Fan-out re-runs go to their own group
    /// and wait without opening extra threads. An action's nested mutation never waits for its
    /// own thread (the action is in another group), so waiting cannot deadlock.
    async fn acquire(&self, prefer: Option<u64>) -> Result<(mpsc::Sender<Job>, Hold), Busy> {
        let wait = crate::limits::isolate_wait();
        let path = crate::metrics::path();
        // Clients waiting for an isolate make jobs slow down (`pressure::job_limit`).
        // Clients only: fan-out waits in its own group (up to 30 s) and must not hold jobs back.
        let _waiting = (path == crate::metrics::Path::Client).then(crate::pressure::Waiting::start);
        if path == crate::metrics::Path::Fanout {
            return self
                .fanout_slots
                .acquire_for(Duration::from_secs(30), false, prefer)
                .await;
        }
        self.slots.acquire_for(wait, true, prefer).await
    }

    /// Job workers never wait here (there is one action isolate per worker); a burst
    /// of httpActions does wait, like mutations, before using an extra.
    async fn acquire_action(&self) -> Result<(mpsc::Sender<Job>, Hold), Busy> {
        self.action_slots
            .acquire(crate::limits::isolate_wait(), true)
            .await
    }

    #[cfg(test)]
    fn sizes(&self) -> (usize, usize) {
        (self.slots.slots.len(), self.action_slots.slots.len())
    }
}

enum Hold {
    /// A pool slot. Once released, another execution can use it.
    Slot(
        Arc<AtomicUsize>,
        #[allow(dead_code)] tokio::sync::OwnedSemaphorePermit,
    ),
    /// Extra thread (the pool's were busy). Once released it goes back warm to its group's
    /// free list.
    Extra(
        Option<mpsc::Sender<Job>>,
        Arc<std::sync::Mutex<Vec<mpsc::Sender<Job>>>>,
    ),
    None,
}

impl Drop for Hold {
    fn drop(&mut self) {
        match self {
            Hold::Slot(counter, _permit) => {
                // The slot is marked free before the permit (released afterwards) wakes
                // the next one in the queue.
                counter.fetch_sub(1, Ordering::AcqRel);
            }
            Hold::Extra(tx, idle) => {
                if let Some(tx) = tx.take() {
                    idle.lock().unwrap_or_else(|e| e.into_inner()).push(tx);
                }
            }
            Hold::None => {}
        }
    }
}

pub struct Running {
    pub bridge_rx: tokio_mpsc::UnboundedReceiver<DbRequest>,
    pub done_rx: oneshot::Receiver<Result<Value, CallFail>>,
    hold: Hold,
}

/// No free isolate in time is `CallFail::Busy`; a dead isolate thread is `Internal`.
pub async fn start_in(pool: &Pool, source: String, timeout: Duration) -> Result<Running, CallFail> {
    let (tx, hold) = pool.acquire(affinity(&source)).await?;
    start_on(&tx, source, timeout, hold).map_err(CallFail::internal)
}

/// Like `start_in`, but in the action group.
pub(crate) async fn start_action_in(
    pool: &Pool,
    source: String,
    timeout: Duration,
) -> Result<Running, CallFail> {
    let (tx, hold) = pool.acquire_action().await?;
    start_on(&tx, source, timeout, hold).map_err(CallFail::internal)
}

fn start_on(
    tx: &mpsc::Sender<Job>,
    source: String,
    timeout: Duration,
    hold: Hold,
) -> Result<Running, String> {
    let (bridge_tx, bridge_rx) = tokio_mpsc::unbounded_channel();
    let (done_tx, done_rx) = oneshot::channel();
    if tx
        .send(Job {
            source,
            timeout,
            bridge: bridge_tx,
            op_timeout: timeout + Duration::from_secs(2),
            done: Some(done_tx),
            logs: crate::logs::current(),
            queued: (std::time::Instant::now(), crate::metrics::path()),
        })
        .is_err()
    {
        return Err("isolate closed".to_string());
    }
    Ok(Running {
        bridge_rx,
        done_rx,
        hold,
    })
}

async fn drive_on<F, Fut>(
    tx: &mpsc::Sender<Job>,
    source: String,
    timeout: Duration,
    on_cmd: &mut F,
) -> Result<Value, String>
where
    F: FnMut(Cmd) -> Fut,
    Fut: std::future::Future<Output = Result<Value, Fail>>,
{
    let Running {
        mut bridge_rx,
        mut done_rx,
        hold: _hold,
    } = start_on(tx, source, timeout, Hold::None)?;
    loop {
        tokio::select! {
            biased;
            req = bridge_rx.recv() => {
                match req {
                    Some(req) => {
                        let res = on_cmd(req.cmd).await;
                        let _ = req.reply.send(res);
                    }
                    None => {
                        return match done_rx.await {
                            Ok(Ok(value)) => Ok(value),
                            Ok(Err(fail)) => Err(fail.into_message()),
                            Err(_) => Err("isolate closed".into()),
                        };
                    }
                }
            }
            res = &mut done_rx => {
                return match res {
                    Ok(Ok(value)) => Ok(value),
                    Ok(Err(fail)) => Err(fail.into_message()),
                    Err(_) => Err("isolate closed".into()),
                };
            }
        }
    }
}

/// Dedicated isolate. Tests 19 and 20 reuse this same `JsRuntime`.
pub struct Isolate {
    tx: mpsc::Sender<Job>,
}

impl Isolate {
    pub fn new() -> Self {
        Self { tx: spawn_worker() }
    }

    pub async fn run_fresh(&self, source: &str, timeout: Duration) -> Result<Value, String> {
        // A `script::build` text carries the input after the separator: only the code is wrapped.
        let (code, input) = split_input(source.to_string());
        let mut wrapped = format!("(function() {{\n{code}\n}})()");
        if let Some(input) = input {
            wrapped.push(crate::script::INPUT_SEPARATOR);
            wrapped.push_str(&input);
        }
        drive_on(&self.tx, wrapped, timeout, &mut |_cmd| async {
            Err(Fail::User("no ctx".into()))
        })
        .await
    }
}

impl Default for Isolate {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::{Hold, Isolate, Pool};
    use std::time::Duration;

    #[tokio::test]
    async fn actions_do_not_take_general_isolates() {
        let pool = Pool::with_fanout(2, 1, 1);
        assert_eq!(pool.sizes(), (2, 1));
        let now = Duration::ZERO;
        let (_t1, a) = pool.slots.acquire(now, true).await.unwrap();
        let (_t2, b) = pool.slots.acquire(now, true).await.unwrap();
        assert!(matches!(a, Hold::Slot(..)) && matches!(b, Hold::Slot(..)));
        let (_t3, c) = pool.slots.acquire(now, true).await.unwrap();
        assert!(
            matches!(c, Hold::Extra(..)),
            "the general group does not use the action slot"
        );
        drop((a, b, c));
        let (_t4, action) = pool.acquire_action().await.unwrap();
        assert!(matches!(action, Hold::Slot(..)));
        let (_t5, extra) = pool.acquire_action().await.unwrap();
        assert!(
            matches!(extra, Hold::Extra(..)),
            "actions do not use general slots"
        );
        let (_t6, g1) = pool.slots.acquire(now, true).await.unwrap();
        let (_t7, g2) = pool.slots.acquire(now, true).await.unwrap();
        assert!(matches!(g1, Hold::Slot(..)) && matches!(g2, Hold::Slot(..)));
        drop(action);
        let (_t8, again) = pool.acquire_action().await.unwrap();
        assert!(
            matches!(again, Hold::Slot(..)),
            "the action slot is freed when released"
        );
    }

    /// The same warm scene key returns to the same slot when it is free (otherwise to the next
    /// one): with "first free slot" keys were spread across every isolate and each one kept a
    /// low hit rate.
    #[tokio::test]
    async fn a_key_returns_to_its_isolate() {
        let pool = Pool::with_fanout(4, 1, 1);
        let at = |hold: &Hold| match hold {
            Hold::Slot(c, _) => pool.slots.slots.iter().position(|s| std::sync::Arc::ptr_eq(&s.inflight, c)).unwrap(),
            _ => panic!("not a slot"),
        };
        for h in 0..8u64 {
            let (_tx, hold) = pool.slots.acquire_for(Duration::ZERO, true, Some(h)).await.unwrap();
            assert_eq!(at(&hold), (h % 4) as usize, "key {h}");
        }
        let (_tx, busy) = pool.slots.acquire_for(Duration::ZERO, true, Some(1)).await.unwrap();
        assert_eq!(at(&busy), 1);
        let (_tx, next) = pool.slots.acquire_for(Duration::ZERO, true, Some(1)).await.unwrap();
        assert_eq!(at(&next), 2, "its own slot busy, the next one");
        drop((busy, next));
        // Without a key, as before: the first free one.
        let (_tx, none) = pool.slots.acquire_for(Duration::ZERO, true, None).await.unwrap();
        assert_eq!(at(&none), 0);
    }

    /// The key comes from the `script::build` input and does not depend on the order of any
    /// other fields: two calls with the same key get the same preference, a different key a different one.
    #[test]
    fn preference_comes_from_the_warm_key() {
        let a = crate::script::build("", true, "f", &serde_json::json!({"tenantId": "a"}), "query", 0, None);
        let a2 = crate::script::build("", true, "g", &serde_json::json!({"tenantId": "a", "x": 1}), "mutation", 0, None);
        let b = crate::script::build("", true, "f", &serde_json::json!({"tenantId": "b"}), "query", 0, None);
        let none = crate::script::build("", true, "f", &serde_json::json!({}), "query", 0, None);
        assert!(super::affinity(&a).is_some());
        assert_eq!(super::affinity(&a), super::affinity(&a2));
        assert_ne!(super::affinity(&a), super::affinity(&b));
        assert_eq!(super::affinity(&none), None);
    }

    #[tokio::test]
    async fn waits_for_a_warm_isolate_before_opening_a_cold_one() {
        let pool = std::sync::Arc::new(Pool::with_fanout(2, 1, 1));
        let (_a, ha) = pool.slots.acquire(Duration::ZERO, true).await.unwrap();
        let (_b, hb) = pool.slots.acquire(Duration::ZERO, true).await.unwrap();
        let p = pool.clone();
        let waiter = tokio::spawn(async move {
            p.slots
                .acquire(Duration::from_secs(5), true)
                .await
                .map(|(_, h)| matches!(h, Hold::Slot(..)))
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !waiter.is_finished(),
            "waits instead of opening an extra thread"
        );
        drop(ha);
        assert_eq!(waiter.await.unwrap(), Ok(true), "takes the freed slot");
        // FIFO: with the group full, whoever waits first takes the next slot that frees up.
        let (_c, hc) = pool.slots.acquire(Duration::ZERO, true).await.unwrap();
        let p1 = pool.clone();
        let first = tokio::spawn(async move {
            p1.slots
                .acquire(Duration::from_secs(5), false)
                .await
                .map(|(_, h)| h)
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        let p2 = pool.clone();
        let second = tokio::spawn(async move {
            p2.slots
                .acquire(Duration::from_millis(300), false)
                .await
                .is_ok()
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(hb);
        let got = first.await.unwrap();
        assert!(got.is_ok(), "the first in the queue takes the slot");
        assert!(!second.await.unwrap(), "the second does not jump ahead");
        drop((got, hc));
        // Fan-out never opens extra threads: with its group full and no wait, "server busy".
        let (_f, hf) = pool
            .fanout_slots
            .acquire(Duration::ZERO, false)
            .await
            .unwrap();
        assert!(
            pool.fanout_slots
                .acquire(Duration::ZERO, false)
                .await
                .is_err()
        );
        drop(hf);
    }

    #[tokio::test]
    async fn extra_returns_warm_and_is_reused() {
        let pool = Pool::with_fanout(2, 1, 1);
        let (_a, ha) = pool.slots.acquire(Duration::ZERO, true).await.unwrap();
        let (_b, hb) = pool.slots.acquire(Duration::ZERO, true).await.unwrap();
        let (_tx, extra) = pool.slots.acquire(Duration::ZERO, true).await.unwrap();
        assert!(matches!(extra, Hold::Extra(..)));
        assert_eq!(pool.slots.idle.lock().unwrap().len(), 0);
        drop(extra);
        assert_eq!(
            pool.slots.idle.lock().unwrap().len(),
            1,
            "the extra goes back to the free list"
        );
        let (_again, extra) = pool.slots.acquire(Duration::ZERO, true).await.unwrap();
        assert!(
            matches!(extra, Hold::Extra(..)),
            "the warm extra thread is reused"
        );
        assert_eq!(pool.slots.idle.lock().unwrap().len(), 0);
        drop((extra, ha, hb));
    }

    #[tokio::test]
    async fn error_that_mentions_time_is_not_a_timeout() {
        let isolate = Isolate::new();
        for text in [
            "the appointment time has passed",
            "execution terminated by the user",
            "Timed out according to the scene",
        ] {
            let err = isolate
                .run_fresh(&format!("throw new Error({text:?});"), Duration::from_secs(5))
                .await
                .expect_err("the scene throws");
            assert_eq!(err, text);
        }
    }

    #[tokio::test]
    async fn query_that_never_ends_is_stopped() {
        let isolate = Isolate::new();
        let err = isolate
            .run_fresh("while (true) {}", Duration::from_millis(400))
            .await
            .expect_err("the loop must be stopped");
        assert_eq!(err, super::TIMED_OUT);
        let value = isolate
            .run_fresh("return 1 + 1;", Duration::from_secs(2))
            .await
            .expect("the same isolate keeps working");
        assert_eq!(value, serde_json::json!(2));
    }

    #[tokio::test]
    async fn one_execution_does_not_see_another_ones_state() {
        let isolate = Isolate::new();
        let source = "let n = 0;\nn += 1;\nreturn n;";
        let first = isolate
            .run_fresh(source, Duration::from_secs(2))
            .await
            .unwrap();
        let second = isolate
            .run_fresh(source, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(first, serde_json::json!(1));
        assert_eq!(second, serde_json::json!(1));
    }

    #[tokio::test]
    async fn globalthis_does_not_carry_over_between_executions() {
        let isolate = Isolate::new();
        let first = isolate
            .run_fresh(
                "const before = globalThis.__leak ?? null; globalThis.__leak = 'A'; \
                 Object.prototype.toString = () => 'pwned'; Array.prototype.push = null; \
                 JSON.parse = () => 1; return before;",
                Duration::from_secs(2),
            )
            .await
            .unwrap();
        assert_eq!(first, serde_json::json!(null));
        let second = isolate
            .run_fresh(
                "return [globalThis.__leak ?? null, String({}), typeof [].push, JSON.parse('2')];",
                Duration::from_secs(2),
            )
            .await
            .unwrap();
        assert_eq!(
            second,
            serde_json::json!([null, "[object Object]", "function", 2])
        );
        isolate
            .run_fresh(
                "Object.getPrototypeOf(Object.getPrototypeOf([][Symbol.iterator]())).leak = 1; \
                 Object.getPrototypeOf(Uint8Array.prototype).leak = 1; return 0;",
                Duration::from_secs(2),
            )
            .await
            .unwrap();
        let protos = isolate
            .run_fresh(
                "return [Object.getPrototypeOf(Object.getPrototypeOf([][Symbol.iterator]())).leak ?? null, \
                 Object.getPrototypeOf(Uint8Array.prototype).leak ?? null];",
                Duration::from_secs(2),
            )
            .await
            .unwrap();
        assert_eq!(protos, serde_json::json!([null, null]));
        // A microtask left in the queue runs before the reset, not in the next execution.
        isolate
            .run_fresh(
                "Promise.resolve().then(() => Promise.resolve()).then(() => { globalThis.__late = 1; }); return 0;",
                Duration::from_secs(2),
            )
            .await
            .unwrap();
        let late = isolate
            .run_fresh("return globalThis.__late ?? null;", Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(late, serde_json::json!(null));
        // A frozen object cannot be restored: the isolate is recreated and stays clean.
        isolate
            .run_fresh(
                "globalThis.__x = 1; Object.freeze(globalThis); return 0;",
                Duration::from_secs(2),
            )
            .await
            .unwrap();
        let third = isolate
            .run_fresh(
                "return [globalThis.__x ?? null, Object.isFrozen(globalThis)];",
                Duration::from_secs(2),
            )
            .await
            .unwrap();
        assert_eq!(third, serde_json::json!([null, false]));
    }

    #[tokio::test]
    async fn memory_bomb_does_not_crash_the_process() {
        let isolate = Isolate::new();
        let err = isolate
            .run_fresh(
                "const parts = []; for (;;) parts.push('x'.repeat(1 << 20) + parts.length);",
                Duration::from_secs(30),
            )
            .await
            .expect_err("it must be stopped");
        assert!(err.contains("out of memory"), "{err}");
        let ok = isolate
            .run_fresh("return 1 + 1;", Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(ok, serde_json::json!(2));
    }
}
