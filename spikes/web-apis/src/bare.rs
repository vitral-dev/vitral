//! Baseline binary: the engine's current isolate setup and nothing else. Its size is the
//! reference for the size of the web-extension build.

#[path = "bare_rt.rs"]
mod bare_rt;

fn main() {
    let tokio = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio");
    let _enter = tokio.enter();
    drop(bare_rt::new_runtime());
    println!("created and dropped without use");
    let (mut runtime, _oom) = bare_rt::new_runtime();
    let value = runtime.execute_script("probe.js", "1 + 1").expect("eval");
    deno_core::scope!(scope, &mut runtime);
    let local = deno_core::v8::Local::new(scope, value);
    println!("bare ok: {}", local.to_rust_string_lossy(scope));
}
