//! The web-tier runtime: `deno_core` + the Deno extension crates (no `deno_runtime`).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use deno_core::{Extension, JsRuntime, PollEventLoopOptions, RuntimeOptions, extension, v8};
use deno_permissions::PermissionsContainer;
use serde_json::Value;

use crate::bare_rt::{HEAP_BYTES, create_params, guard_heap};
use crate::guard::{self, Lookup, SystemLookup};

// `deno_fetch` loads `ext:deno_telemetry/{telemetry,util}.ts` on first use. The real extension
// needs the OpenTelemetry stack; this one is the no-op stand-in.
extension!(deno_telemetry, lazy_loaded_js = [dir "js", "telemetry.ts", "util.ts"]);

extension!(
    vitral_web_glue,
    deps = [deno_webidl, deno_web, deno_crypto, deno_net, deno_fetch],
    esm_entry_point = "ext:vitral_web_glue/web_glue.js",
    esm = [dir "js", "web_glue.js"],
    options = { permissions: PermissionsContainer },
    state = |state, options| {
        state.put(options.permissions);
    },
);

#[derive(Clone)]
pub struct WebOpts {
    pub lookup: Arc<dyn Lookup>,
    pub loopback_names: Vec<String>,
    /// Touch every global once after creation, so lazily loaded scripts are evaluated.
    pub eager: bool,
    /// Keep `Deno` and `__bootstrap` on the global (only for probing `Deno.core`).
    pub keep_deno: bool,
    pub startup_snapshot: Option<&'static [u8]>,
    /// Lazy scripts the snapshot does not contain (`specifier`, source).
    pub residual: &'static [(&'static str, &'static str)],
    /// Overrides for the glue's fetch wrapper (`wrap`, `capBytes`, `timeoutMs`).
    pub fetch_cfg: Option<Value>,
}

impl Default for WebOpts {
    fn default() -> Self {
        Self {
            lookup: Arc::new(SystemLookup),
            loopback_names: vec![],
            eager: false,
            keep_deno: false,
            startup_snapshot: None,
            residual: &[],
            fetch_cfg: None,
        }
    }
}

pub fn extensions(opts: &WebOpts) -> Vec<Extension> {
    vec![
        deno_webidl::deno_webidl::init(),
        deno_web::deno_web::init(
            Arc::new(deno_web::BlobStore::default()),
            None,
            false,
            deno_web::InMemoryBroadcastChannel::default(),
        ),
        deno_crypto::deno_crypto::init(None),
        deno_net::deno_net::init(None, None),
        deno_telemetry::init(),
        deno_fetch::deno_fetch::init(guard::fetch_options(
            opts.lookup.clone(),
            opts.loopback_names.clone(),
        )),
        vitral_web_glue::init(guard::permissions()),
    ]
}

pub struct Web {
    pub rt: JsRuntime,
    pub oom: Arc<AtomicBool>,
    ctl: v8::Global<v8::Value>,
}

const TAKE_CTL: &str = r#"(() => {
  const ctl = globalThis.__vitral_ctl;
  delete globalThis.__vitral_ctl;
  return ctl;
})()"#;
const DROP_DENO: &str = "(() => { delete globalThis.Deno; delete globalThis.__bootstrap; })()";

impl Web {
    pub fn new(opts: &WebOpts) -> Web {
        let mut rt = JsRuntime::new(RuntimeOptions {
            extensions: extensions(opts),
            create_params: Some(create_params(HEAP_BYTES)),
            startup_snapshot: opts.startup_snapshot,
            residual_lazy_js_sources: opts.residual,
            ..Default::default()
        });
        let oom = guard_heap(&mut rt, HEAP_BYTES);
        let ctl = rt
            .execute_script("vitral-ctl.js", TAKE_CTL)
            .expect("take ctl");
        if !opts.keep_deno {
            rt.execute_script("vitral-ops.js", DROP_DENO)
                .expect("drop Deno");
        }
        let mut web = Web { rt, oom, ctl };
        if let Some(cfg) = &opts.fetch_cfg {
            web.ctl_call("configure", cfg.clone());
        }
        if opts.eager {
            web.ctl_call("touchAll", Value::Null);
        }
        web
    }

    /// Calls a method of the control object the glue exposes (`configure`, `cancelAll`, ...).
    pub fn ctl_call(&mut self, method: &str, arg: Value) -> Value {
        deno_core::scope!(scope, &mut self.rt);
        let ctl = v8::Local::new(scope, &self.ctl);
        let ctl = v8::Local::<v8::Object>::try_from(ctl).expect("ctl is an object");
        let key = v8::String::new(scope, method).expect("key");
        let f = ctl.get(scope, key.into()).expect("method");
        let f = v8::Local::<v8::Function>::try_from(f).expect("method is a function");
        let arg = deno_core::serde_v8::to_v8(scope, arg).expect("arg");
        let ret = f.call(scope, ctl.into(), &[arg]).expect("ctl call");
        deno_core::serde_v8::from_v8(scope, ret).unwrap_or(Value::Null)
    }

    /// Runs a classic script and returns its completion value as a string.
    pub fn eval(&mut self, name: &'static str, code: impl Into<String>) -> Result<String, String> {
        let global = self
            .rt
            .execute_script(name, code.into())
            .map_err(|e| e.to_string())?;
        deno_core::scope!(scope, &mut self.rt);
        let local = v8::Local::new(scope, global);
        Ok(local.to_rust_string_lossy(scope))
    }

    /// Runs a script whose completion value is a promise, driving the event loop until it settles.
    pub async fn eval_async(
        &mut self,
        name: &'static str,
        code: impl Into<String>,
        limit: Duration,
    ) -> Result<String, String> {
        let global = self
            .rt
            .execute_script(name, code.into())
            .map_err(|e| e.to_string())?;
        let fut = Box::pin(self.rt.resolve(global));
        let settled = tokio::time::timeout(
            limit,
            self.rt
                .with_event_loop_promise(fut, PollEventLoopOptions::default()),
        )
        .await
        .map_err(|_| format!("timed out after {limit:?}"))?
        .map_err(|e| e.to_string())?;
        deno_core::scope!(scope, &mut self.rt);
        let local = v8::Local::new(scope, settled);
        Ok(local.to_rust_string_lossy(scope))
    }

    /// Drives the event loop until nothing is pending (or `limit` passes).
    pub async fn drain(&mut self, limit: Duration) -> bool {
        tokio::time::timeout(
            limit,
            self.rt.run_event_loop(PollEventLoopOptions::default()),
        )
        .await
        .is_ok()
    }

    pub fn out_of_memory(&self) -> bool {
        self.oom.load(Ordering::SeqCst)
    }

    /// (used, total) V8 heap bytes.
    pub fn heap(&mut self) -> (usize, usize) {
        let s = self.rt.v8_isolate().get_heap_statistics();
        (s.used_heap_size(), s.total_heap_size())
    }

    pub fn force_gc(&mut self) {
        self.rt.v8_isolate().low_memory_notification();
    }
}

/// A current-thread tokio runtime, like the one each engine isolate thread owns.
pub fn tokio_rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
}
