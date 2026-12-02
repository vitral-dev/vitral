//! `apis`: which web globals exist in the composed isolate.

use serde_json::json;

use crate::report;
use crate::web::{Web, WebOpts};

const NAMES: &[&str] = &[
    "fetch",
    "Request",
    "Response",
    "Headers",
    "URL",
    "URLSearchParams",
    "TextEncoder",
    "TextDecoder",
    "crypto",
    "crypto.subtle",
    "crypto.getRandomValues",
    "crypto.randomUUID",
    "AbortController",
    "AbortSignal",
    "ReadableStream",
    "WritableStream",
    "TransformStream",
    "Blob",
    "File",
    "FormData",
    "setTimeout",
    "setInterval",
    "queueMicrotask",
    "structuredClone",
    "atob",
    "btoa",
    "EventTarget",
    "Event",
    "performance",
    "console",
    "Buffer",
    "process",
    "Deno",
];
/// Names that must be absent in the web tier.
const MUST_BE_ABSENT: &[&str] = &["Buffer", "process", "Deno"];

pub fn run() {
    let tokio = crate::web::tokio_rt();
    let _enter = tokio.enter();
    let mut web = Web::new(&WebOpts::default());
    let probe = format!(
        "JSON.stringify({}.map(n => {{ try {{ return [n, typeof n.split('.').reduce((o, k) => o[k], globalThis)]; }} catch (e) {{ return [n, 'throws']; }} }}))",
        serde_json::to_string(NAMES).expect("names")
    );
    let out = web.eval("apis.js", probe).expect("probe");
    let found: Vec<(String, String)> = serde_json::from_str(&out).expect("probe json");
    let mut rows = vec![];
    let mut bad = 0;
    for (name, ty) in &found {
        let present = ty != "undefined" && ty != "throws";
        let expected_absent = MUST_BE_ABSENT.contains(&name.as_str());
        let ok = present != expected_absent;
        if !ok {
            bad += 1;
        }
        rows.push(vec![
            name.clone(),
            ty.clone(),
            if expected_absent { "absent" } else { "present" }.into(),
            if ok { "ok" } else { "UNEXPECTED" }.into(),
        ]);
        report::record("apis", json!({"name": name, "typeof": ty, "ok": ok}));
    }
    report::table(&["global", "typeof", "expected", "result"], &rows);
    println!("\n{} globals checked, {} unexpected", found.len(), bad);
}
