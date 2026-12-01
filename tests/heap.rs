// A pooled isolate runs thousands of calls with different arguments without filling the heap.
// Previously every call was a different script (the arguments were embedded in the code) and V8 kept
// per-script data: with 32 MiB it failed with "out of memory" around call 700.
use std::time::Duration;

use vitral::isolate::Isolate;
use serde_json::json;

#[tokio::test]
async fn thousands_of_calls_with_different_args_do_not_exhaust_heap() {
    // This test binary has only this test: changing the environment here does not affect others.
    unsafe { std::env::set_var("VITRAL_ISOLATE_HEAP_MB", "32") };
    let filler: String = (0..800).map(|i| format!("function f{i}(a) {{ return a + {i}; }}\n")).collect();
    let scenes = format!("{filler}\nquery(\"q\", {{ args: {{}}, handler: async (_ctx, args) => args.n }});\n");
    let iso = Isolate::new();
    for n in 0..3000 {
        let src = vitral::script::build(&scenes, true, "q", &json!({"n": n, "t": format!("x{n}")}), "query", 0, None);
        if let Err(err) = iso.run_fresh(&src, Duration::from_secs(5)).await {
            panic!("failed on call {n}: {err}");
        }
    }
}
