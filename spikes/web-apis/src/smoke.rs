//! `sdk-smoke`: each bundle is evaluated, its client is pointed at a loopback mock server run by
//! the harness, and one real request goes through the SDK and the web APIs. Loopback is allowed
//! only here (the engine's `allow_loopback` switch), never in the other subcommands.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::json;

use crate::guard;
use crate::mock::{Mock, Reply};
use crate::report::{self, ms};
use crate::web::{self, Web, WebOpts};

struct Case {
    sdk: &'static str,
    /// Async JS body; `PORT` is replaced with the mock's port. Returns a JSON string.
    script: &'static str,
    method: &'static str,
    path: &'static str,
    /// Substring the `authorization` (or `x-auth-key`) header must contain.
    auth: &'static str,
    reply: &'static str,
}

const CASES: &[Case] = &[
    Case {
        sdk: "stripe",
        script: r#"const m = globalThis.__sdk_stripe; const Stripe = m.default ?? m.Stripe;
            const s = new Stripe("sk_test_dummy", { host: "127.0.0.1", port: PORT, protocol: "http", httpClient: Stripe.createFetchHttpClient(), maxNetworkRetries: 0 });
            const r = await s.balance.retrieve(); return { object: r.object, amount: r.available[0].amount };"#,
        method: "GET",
        path: "/v1/balance",
        auth: "sk_test_dummy",
        reply: r#"{"object":"balance","available":[{"amount":100,"currency":"usd"}],"pending":[],"livemode":false}"#,
    },
    Case {
        sdk: "openai",
        script: r#"const m = globalThis.__sdk_openai; const OpenAI = m.default ?? m.OpenAI;
            const c = new OpenAI({ apiKey: "sk-dummy", baseURL: "http://127.0.0.1:PORT/v1", maxRetries: 0 });
            const page = await c.models.list(); return { object: page.object ?? "page", n: page.data?.length };"#,
        method: "GET",
        path: "/v1/models",
        auth: "sk-dummy",
        reply: r#"{"object":"list","data":[{"id":"m1","object":"model","created":1,"owned_by":"x"}]}"#,
    },
    Case {
        sdk: "resend",
        script: r#"const m = globalThis.__sdk_resend; const Resend = m.Resend ?? m.default;
            const c = new Resend("re_dummy", { baseUrl: "http://127.0.0.1:PORT" });
            const r = await c.emails.send({ from: "a@example.com", to: "b@example.com", subject: "s", html: "<p>x</p>" });
            return { id: r.data?.id, error: r.error };"#,
        method: "POST",
        path: "/emails",
        auth: "re_dummy",
        reply: r#"{"id":"em_1"}"#,
    },
    Case {
        sdk: "cloudflare",
        script: r#"const m = globalThis.__sdk_cloudflare; const Cloudflare = m.default ?? m.Cloudflare;
            const c = new Cloudflare({ apiToken: "cf_dummy", baseURL: "http://127.0.0.1:PORT", maxRetries: 0 });
            const page = await c.accounts.list(); return { n: page.result?.length ?? page.getPaginatedItems?.().length };"#,
        method: "GET",
        path: "/accounts",
        auth: "cf_dummy",
        reply: r#"{"result":[],"success":true,"errors":[],"messages":[],"result_info":{"page":1,"per_page":20,"count":0,"total_count":0}}"#,
    },
];

fn bundles_dir() -> PathBuf {
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/bundles/out"))
}

pub fn run() {
    guard::allow_loopback(true);
    let tokio = web::tokio_rt();
    let _enter = tokio.enter();
    let mut rows = vec![];
    for case in CASES {
        let path = bundles_dir().join(format!("{}.js", case.sdk));
        let (pass, detail, eval_ms, call_ms) = match std::fs::read_to_string(&path) {
            Err(e) => (false, format!("bundle missing: {e}"), 0.0, 0.0),
            Ok(source) => tokio.block_on(smoke_one(case, source)),
        };
        rows.push(vec![
            case.sdk.into(),
            if pass { "PASS" } else { "FAIL" }.into(),
            format!("{eval_ms:.0}"),
            format!("{call_ms:.0}"),
            detail.clone(),
        ]);
        report::record(
            "sdk-smoke",
            json!({"sdk": case.sdk, "pass": pass, "eval_ms": eval_ms, "call_ms": call_ms, "detail": detail}),
        );
    }
    report::table(&["sdk", "result", "eval ms", "request ms", "detail"], &rows);
}

async fn smoke_one(case: &Case, source: String) -> (bool, String, f64, f64) {
    let reply = case.reply;
    let mock = Mock::start(move |_, _| Reply::json(reply));
    let mut web = Web::new(&WebOpts::default());
    let t = Instant::now();
    if let Err(e) = web.rt.execute_script("bundle.js", source) {
        return (
            false,
            format!("eval: {}", first_line(&e.to_string())),
            ms(t.elapsed()),
            0.0,
        );
    }
    let eval_ms = ms(t.elapsed());
    let script = format!(
        "(async () => {{ try {{ {} }} catch (e) {{ return {{ threw: String(e && e.name) + ': ' + String(e && e.message) + ' | cause: ' + String(e && e.cause && (e.cause.message ?? e.cause)) + ' | stack: ' + String((e && e.cause && e.cause.stack || e && e.stack || '').split('\\n').slice(0, 5).join(' << ')) }}; }} }})().then(v => JSON.stringify(v))",
        case.script
            .replace("PORT", &mock.addr.port().to_string())
            .replace("return {", "return { ok: true,"),
    );
    let t = Instant::now();
    let out = web
        .eval_async("smoke.js", script, Duration::from_secs(15))
        .await;
    let call_ms = ms(t.elapsed());
    let out = match out {
        Ok(s) => s,
        Err(e) => return (false, format!("run: {}", first_line(&e)), eval_ms, call_ms),
    };
    if out.contains("\"threw\"") {
        return (false, format!("sdk call failed: {out}"), eval_ms, call_ms);
    }
    let seen = mock.requests();
    let Some(req) = seen.iter().find(|r| r.path.starts_with(case.path)) else {
        return (
            false,
            format!(
                "mock never saw {} (saw {:?}); js: {out}",
                case.path,
                seen.iter().map(|r| &r.path).collect::<Vec<_>>()
            ),
            eval_ms,
            call_ms,
        );
    };
    let auth = req
        .header("authorization")
        .or_else(|| req.header("x-auth-key"))
        .unwrap_or("");
    let ok = req.method == case.method && auth.contains(case.auth);
    let ua = req.header("user-agent").unwrap_or("-");
    (
        ok,
        format!(
            "{} {} auth={} body={}B ua={} js={out}",
            req.method,
            req.path,
            if auth.contains(case.auth) {
                "ok"
            } else {
                "MISSING"
            },
            req.body.len(),
            ua
        ),
        eval_ms,
        call_ms,
    )
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").chars().take(300).collect()
}
