//! A runtime configured the way the engine builds its isolates today (`src/isolate.rs`
//! `new_runtime_inner`): one small extension, `heap_limits(0, heap)`, a near-heap-limit callback
//! that terminates execution, and the script that removes `Deno`/`__bootstrap`.
//! Shared by the `bare` binary and the `startup`/`cold` subcommands.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use deno_core::{JsRuntime, RuntimeOptions, extension, op2, v8};

pub const HEAP_BYTES: usize = 128 << 20;

#[op2(fast)]
fn op_noop() {}

extension!(vitral_ext, ops = [op_noop]);

const OPS_JS: &str = r#"(() => {
  delete globalThis.Deno;
  delete globalThis.__bootstrap;
})()"#;

pub fn create_params(heap: usize) -> v8::CreateParams {
    v8::CreateParams::default().heap_limits(0, heap)
}

/// The engine's near-heap-limit policy: stop the script and give V8 headroom to unwind.
pub fn guard_heap(runtime: &mut JsRuntime, heap: usize) -> Arc<AtomicBool> {
    let out_of_memory = Arc::new(AtomicBool::new(false));
    let flag = out_of_memory.clone();
    let handle = runtime.v8_isolate().thread_safe_handle();
    runtime.add_near_heap_limit_callback(move |current, _initial| {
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

pub fn new_runtime() -> (JsRuntime, Arc<AtomicBool>) {
    let mut runtime = JsRuntime::new(RuntimeOptions {
        extensions: vec![vitral_ext::init()],
        create_params: Some(create_params(HEAP_BYTES)),
        ..Default::default()
    });
    let oom = guard_heap(&mut runtime, HEAP_BYTES);
    runtime
        .execute_script("vitral-ops.js", OPS_JS)
        .expect("isolate ops");
    (runtime, oom)
}
