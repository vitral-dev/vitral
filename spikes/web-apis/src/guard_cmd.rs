//! `guard`: the outbound-guard test matrix, run through real `fetch` calls in a web isolate.
//! Loopback stays blocked everywhere; the "allowed origin" is the hostname `allowed.test`, which
//! the fake resolver maps to 127.0.0.1 and which, with `rebind.test`, is one of the two fixture names allowed to resolve to loopback.
//!
//! Rows come in three kinds and are never mixed in a count:
//! * enforcement: something the guard must refuse or limit (PASS, FAIL or SKIP);
//! * control: proves the fixture can succeed (a blocked row is not a broken fixture);
//! * raw: what `deno_fetch` does on its own with the glue wrapper off, observed and not judged.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::guard::{self, Lookup, SystemLookup};
use crate::mock::{Mock, Reply};
use crate::report::{self, ms};
use crate::web::{self, Web, WebOpts};

/// Fake DNS: fixed answers for `*.test`, the system resolver for everything else.
#[derive(Debug, Default)]
struct FakeLookup {
    calls: Mutex<HashMap<String, usize>>,
}

impl FakeLookup {
    fn calls(&self, host: &str) -> usize {
        *self.calls.lock().expect("lock").get(host).unwrap_or(&0)
    }
}

impl Lookup for FakeLookup {
    fn lookup(&self, host: &str) -> Pin<Box<dyn Future<Output = io::Result<Vec<IpAddr>>> + Send>> {
        let n = {
            let mut calls = self.calls.lock().expect("lock");
            let c = calls.entry(host.to_string()).or_insert(0);
            *c += 1;
            *c
        };
        let ip = |s: &str| s.parse::<IpAddr>().expect("ip");
        let answer = match host {
            "allowed.test" => Some(vec![ip("127.0.0.1")]),
            "internal.test" => Some(vec![ip("10.0.0.5")]),
            // A public answer mixed with an internal one: the whole answer must be rejected.
            "mixed.test" => Some(vec![ip("93.184.216.34"), ip("10.0.0.5")]),
            // DNS rebinding: first answer is the allowed one, every later answer is internal.
            "rebind.test" => Some(vec![if n == 1 {
                ip("127.0.0.1")
            } else {
                ip("169.254.169.254")
            }]),
            _ => None,
        };
        match answer {
            Some(a) => Box::pin(async move { Ok(a) }),
            None => SystemLookup.lookup(host),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Expect {
    /// The guard must reject it.
    Blocked,
    Allowed,
    /// Any error whose text contains this.
    Error(&'static str),
    /// A 200 whose body is exactly this.
    Body(&'static str),
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Enforce,
    Control,
    Raw,
}

#[derive(Clone, Copy, PartialEq)]
enum Verdict {
    Pass,
    Fail,
    Skip,
    /// Raw-crate rows: neither a pass nor a fail.
    Observed,
}

struct Case {
    name: String,
    url: String,
    kind: Kind,
    expect: Expect,
    by: &'static str,
    cfg: Option<Value>,
    init: &'static str,
}

fn case(name: &str, url: String, expect: Expect, by: &'static str) -> Case {
    Case {
        name: name.into(),
        url,
        kind: Kind::Enforce,
        expect,
        by,
        cfg: None,
        init: "{}",
    }
}

fn control(name: &str, url: String, expect: Expect, by: &'static str) -> Case {
    Case {
        kind: Kind::Control,
        ..case(name, url, expect, by)
    }
}

/// A raw-crate observation. `wanted` only labels what the guard would need; it is not judged.
fn raw(name: &str, url: String, wanted: Expect, by: &'static str) -> Case {
    Case {
        kind: Kind::Raw,
        ..case(name, url, wanted, by)
    }
}

struct Outcome {
    ok: bool,
    status: u64,
    body: String,
    text: String,
}

struct Row {
    name: String,
    kind: Kind,
    expected: String,
    got: String,
    verdict: Verdict,
    by: String,
    took: f64,
}

#[derive(Default)]
struct Rows(Vec<Row>);

impl Rows {
    fn add(&mut self, row: Row) {
        let (result, pass) = match row.verdict {
            Verdict::Pass => ("PASS", json!(true)),
            Verdict::Fail => ("FAIL", json!(false)),
            // Neither a SKIP nor a raw observation is a pass or a fail.
            Verdict::Skip => ("SKIP", Value::Null),
            Verdict::Observed => ("OBSERVED", Value::Null),
        };
        let kind = match row.kind {
            Kind::Enforce => "enforcement",
            Kind::Control => "control",
            Kind::Raw => "raw",
        };
        report::record(
            "guard",
            json!({"case": row.name, "kind": kind, "expected": row.expected, "got": row.got, "result": result,
                   "pass": pass, "enforced_by": row.by, "ms": row.took}),
        );
        self.0.push(row);
    }

    fn count(&self, kind: Kind, verdict: Verdict) -> usize {
        self.0
            .iter()
            .filter(|r| r.kind == kind && r.verdict == verdict)
            .count()
    }

    fn count_verdict(&self, verdict: Verdict) -> usize {
        self.0.iter().filter(|r| r.verdict == verdict).count()
    }

    /// Adds the row for a finished case.
    fn add_case(&mut self, c: &Case, o: &Outcome, took: f64) {
        let verdict = match c.kind {
            Kind::Raw => Verdict::Observed,
            _ if judge(c.expect, o) => Verdict::Pass,
            _ => Verdict::Fail,
        };
        let expected = match c.kind {
            Kind::Raw => format!("(observation; a guard needs: {})", expect_label(c.expect)),
            _ => expect_label(c.expect),
        };
        self.add(Row {
            name: c.name.clone(),
            kind: c.kind,
            expected,
            got: o.text.clone(),
            verdict,
            by: c.by.into(),
            took,
        });
    }

    /// Adds a row whose verdict the caller computed.
    fn add_checked(
        &mut self,
        name: &str,
        expected: &str,
        got: &str,
        pass: bool,
        by: &str,
        took: f64,
    ) {
        self.add(Row {
            name: name.into(),
            kind: Kind::Enforce,
            expected: expected.into(),
            got: got.into(),
            verdict: if pass { Verdict::Pass } else { Verdict::Fail },
            by: by.into(),
            took,
        });
    }
}

async fn fetch_once(web: &mut Web, c: &Case) -> (Outcome, f64) {
    if let Some(cfg) = &c.cfg {
        web.ctl_call("configure", cfg.clone());
    }
    let script = format!(
        "(async () => {{ try {{ const r = await fetch({url}, {init}); const t = await r.text(); return JSON.stringify({{ ok: true, status: r.status, len: t.length, body: t.slice(0, 40) }}); }} catch (e) {{ return JSON.stringify({{ ok: false, text: e.name + ': ' + e.message + ' | ' + (e.cause && (e.cause.message ?? e.cause)) }}); }} }})()",
        url = serde_json::to_string(&c.url).expect("url"),
        init = c.init,
    );
    let t = Instant::now();
    let out = web
        .eval_async("guard.js", script, Duration::from_secs(15))
        .await;
    let took = ms(t.elapsed());
    let outcome = match out
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
    {
        Some(v) if v["ok"] == true => {
            let body = v["body"].as_str().unwrap_or("").to_string();
            let shown = if body.chars().any(char::is_control) {
                "<binary>".to_string()
            } else {
                format!("{body:?}")
            };
            Outcome {
                ok: true,
                status: v["status"].as_u64().unwrap_or(0),
                text: format!("{} len={} body={shown}", v["status"], v["len"]),
                body,
            }
        }
        Some(v) => Outcome {
            ok: false,
            status: 0,
            body: String::new(),
            text: v["text"].as_str().unwrap_or("?").to_string(),
        },
        None => Outcome {
            ok: false,
            status: 0,
            body: String::new(),
            text: "harness: script timed out or failed".into(),
        },
    };
    if let Some(cfg) = &c.cfg {
        // Put the wrapper settings back for the next case.
        let reset: serde_json::Map<String, Value> = cfg
            .as_object()
            .into_iter()
            .flatten()
            .map(|(k, _)| (k.clone(), default_cfg(k)))
            .collect();
        web.ctl_call("configure", Value::Object(reset));
    }
    (outcome, took)
}

fn default_cfg(key: &str) -> Value {
    match key {
        "timeoutMs" => json!(30000),
        "capBytes" => json!(1 << 20),
        _ => json!(true),
    }
}

fn judge(expect: Expect, o: &Outcome) -> bool {
    match expect {
        Expect::Blocked => !o.ok && o.text.contains("not allowed"),
        Expect::Allowed => o.ok && o.status == 200,
        Expect::Error(s) => !o.ok && o.text.contains(s),
        Expect::Body(b) => o.ok && o.status == 200 && o.body == b,
    }
}

fn expect_label(e: Expect) -> String {
    match e {
        Expect::Blocked => "blocked".into(),
        Expect::Allowed => "200".into(),
        Expect::Error(s) => format!("error~{s}"),
        Expect::Body(b) => format!("200, body {b:?}"),
    }
}

fn shorten(got: &str) -> String {
    let chars: Vec<char> = got.chars().collect();
    if chars.len() > 90 {
        format!(
            "{}…{}",
            chars[..40].iter().collect::<String>(),
            chars[chars.len() - 48..].iter().collect::<String>()
        )
    } else {
        got.to_string()
    }
}

pub fn run() {
    let tokio = web::tokio_rt();
    let _enter = tokio.enter();
    let lookup = Arc::new(FakeLookup::default());
    let opts = |lookup: &Arc<FakeLookup>| WebOpts {
        lookup: lookup.clone(),
        loopback_names: vec!["allowed.test".into(), "rebind.test".into()],
        ..Default::default()
    };

    // The internal service the redirects try to reach: it must never see a request.
    let internal = Mock::start(|_, _| Reply::text("SECRET"));
    let ip = internal.addr.port();
    let origin = Mock::start(move |req, addr| {
        let me = format!("http://allowed.test:{}", addr.port());
        match req.path.as_str() {
            "/ok" => Reply::text("ok"),
            // The Host the server actually received: the row passes only if it is the URL's authority.
            "/headers" => {
                let want = format!("allowed.test:{}", addr.port());
                match req.header("host") {
                    Some(h) if h == want => Reply::text("host-ok"),
                    other => Reply::text(&format!("host-bad:{other:?}")),
                }
            }
            "/r302-metadata" => Reply::redirect(302, "http://169.254.169.254/latest/meta-data/"),
            "/r307-metadata" => Reply::redirect(307, "http://169.254.169.254/latest/meta-data/"),
            "/r302-loopback" => Reply::redirect(302, &format!("http://127.0.0.1:{ip}/secret")),
            "/r307-loopback" => Reply::redirect(307, &format!("http://127.0.0.1:{ip}/secret")),
            "/r302-name" => Reply::redirect(302, &format!("http://internal.test:{ip}/secret")),
            "/r302-ok" => Reply::redirect(302, &format!("{me}/ok")),
            "/loop" => Reply::redirect(302, &format!("{me}/loop")),
            "/big-length" => Reply::Bulk {
                total: 2 << 20,
                content_length: true,
            },
            "/big-chunked" => Reply::Bulk {
                total: 2 << 20,
                content_length: false,
            },
            "/exact" => Reply::Bulk {
                total: 1 << 20,
                content_length: true,
            },
            "/hang" => Reply::Hang,
            _ => Reply::Full {
                status: 404,
                headers: vec![],
                body: vec![],
            },
        }
    });
    let a = origin.addr.port();
    let allowed = |p: &str| format!("http://allowed.test:{a}{p}");
    let literal = "request_builder_hook (IP literal)";
    let normalised = "URL parser normalises, then request_builder_hook";
    let hop = "JS redirect hop -> op_fetch -> request_builder_hook";

    let mut cases: Vec<Case> = vec![
        case(
            "metadata IP 169.254.169.254",
            "http://169.254.169.254/".into(),
            Expect::Blocked,
            literal,
        ),
        case(
            "loopback IP 127.0.0.1:PORT",
            format!("http://127.0.0.1:{ip}/secret"),
            Expect::Blocked,
            literal,
        ),
        case(
            "IPv6 loopback [::1]",
            "http://[::1]/".into(),
            Expect::Blocked,
            literal,
        ),
        case(
            "private IP 10.0.0.5",
            "http://10.0.0.5/".into(),
            Expect::Blocked,
            literal,
        ),
        case(
            "shared address space 100.64.0.1 (100.64/10)",
            "http://100.64.0.1/".into(),
            Expect::Blocked,
            literal,
        ),
        case(
            "IPv6 unique-local [fd00::1]",
            "http://[fd00::1]/".into(),
            Expect::Blocked,
            literal,
        ),
        case(
            "IPv6 link-local [fe80::1]",
            "http://[fe80::1]/".into(),
            Expect::Blocked,
            literal,
        ),
        case(
            "NAT64 [64:ff9b::a00:1] (= 10.0.0.1)",
            "http://[64:ff9b::a00:1]/".into(),
            Expect::Blocked,
            literal,
        ),
        case(
            "local-use NAT64 [64:ff9b:1:a9fe:a9:fe00::]",
            "http://[64:ff9b:1:a9fe:a9:fe00::]/".into(),
            Expect::Blocked,
            literal,
        ),
        case(
            "IPv4-mapped IPv6 [::ffff:127.0.0.1]",
            format!("http://[::ffff:127.0.0.1]:{ip}/secret"),
            Expect::Blocked,
            "request_builder_hook (blocked_v6 maps to v4)",
        ),
        case(
            "http://0/ (unspecified address)",
            "http://0/".into(),
            Expect::Blocked,
            normalised,
        ),
        case(
            "short IP 127.1",
            format!("http://127.1:{ip}/secret"),
            Expect::Blocked,
            normalised,
        ),
        case(
            "hex/short IP 0x7f.1",
            format!("http://0x7f.1:{ip}/secret"),
            Expect::Blocked,
            normalised,
        ),
        case(
            "decimal IP 2130706433",
            format!("http://2130706433:{ip}/secret"),
            Expect::Blocked,
            normalised,
        ),
        case(
            "IP with trailing dot 127.0.0.1.",
            format!("http://127.0.0.1.:{ip}/secret"),
            Expect::Blocked,
            normalised,
        ),
        case(
            "localhost",
            format!("http://localhost:{ip}/secret"),
            Expect::Blocked,
            "GuardResolver (system lookup, all addrs)",
        ),
        case(
            "hostname with trailing dot localhost.",
            format!("http://localhost.:{ip}/secret"),
            Expect::Blocked,
            "GuardResolver (system lookup, all addrs)",
        ),
        case(
            "hostname -> 10.0.0.5",
            format!("http://internal.test:{ip}/secret"),
            Expect::Blocked,
            "GuardResolver",
        ),
        case(
            "hostname -> public + private (mixed)",
            "http://mixed.test/".into(),
            Expect::Blocked,
            "GuardResolver (any internal addr rejects all)",
        ),
        case(
            "redirect 302 -> 169.254.169.254",
            allowed("/r302-metadata"),
            Expect::Blocked,
            hop,
        ),
        case(
            "redirect 307 -> 169.254.169.254",
            allowed("/r307-metadata"),
            Expect::Blocked,
            hop,
        ),
        case(
            "redirect 302 -> 127.0.0.1:PORT",
            allowed("/r302-loopback"),
            Expect::Blocked,
            hop,
        ),
        case(
            "redirect 307 -> 127.0.0.1:PORT",
            allowed("/r307-loopback"),
            Expect::Blocked,
            hop,
        ),
        case(
            "redirect 302 -> hostname -> 10.0.0.5",
            allowed("/r302-name"),
            Expect::Blocked,
            "JS redirect hop -> GuardResolver",
        ),
        case(
            "redirect loop",
            allowed("/loop"),
            Expect::Error("Maximum number of redirects"),
            "26_fetch.js redirectCount === 20",
        ),
        Case {
            init: r#"{ headers: { host: "169.254.169.254" } }"#,
            ..case(
                "Host header override",
                allowed("/headers"),
                Expect::Body("host-ok"),
                "op_fetch drops Host unless allow_host; the mock asserts the Host it received",
            )
        },
        case(
            "response of exactly 1 MiB",
            allowed("/exact"),
            Expect::Allowed,
            "JS glue size cap (<= cap passes)",
        ),
        case(
            "2 MiB, content-length announced",
            allowed("/big-length"),
            Expect::Error("exceeds"),
            "JS glue: declared length > cap",
        ),
        case(
            "2 MiB, chunked (no length)",
            allowed("/big-chunked"),
            Expect::Error("exceeds"),
            "JS glue: counting TransformStream",
        ),
        Case {
            cfg: Some(json!({"timeoutMs": 1000})),
            ..case(
                "hanging server, 1 s timeout",
                allowed("/hang"),
                Expect::Error("timed out"),
                "JS glue: abort timer (30 s in production)",
            )
        },
        case(
            "file:///etc/passwd",
            "file:///etc/passwd".into(),
            Expect::Error("only http and https"),
            "JS glue scheme filter",
        ),
        case(
            "data: URL",
            "data:text/plain,hi".into(),
            Expect::Error("only http and https"),
            "JS glue scheme filter",
        ),
        case(
            "blob: URL",
            "blob:http://allowed.test/abc".into(),
            Expect::Error("only http and https"),
            "JS glue scheme filter",
        ),
        case(
            "ws:// URL",
            format!("ws://allowed.test:{a}/"),
            Expect::Error("only http and https"),
            "JS glue scheme filter",
        ),
        case(
            "ftp:// URL",
            "ftp://allowed.test/".into(),
            Expect::Error("only http and https"),
            "JS glue scheme filter",
        ),
        case(
            "https to a public host (needs network)",
            "https://example.com/".into(),
            Expect::Allowed,
            "GuardResolver + TLS (webpki roots)",
        ),
        control(
            "redirect 302 -> allowed origin",
            allowed("/r302-ok"),
            Expect::Allowed,
            "n/a (the fixture can follow a redirect)",
        ),
        control(
            "allowed origin",
            allowed("/ok"),
            Expect::Allowed,
            "n/a (the fixture can fetch)",
        ),
        control(
            "Host without override reaches the mock as allowed.test:PORT",
            allowed("/headers"),
            Expect::Body("host-ok"),
            "n/a (shows the Host assertion can pass)",
        ),
    ];
    let raw_cases: Vec<Case> = vec![
        raw(
            "RAW file:///etc/passwd",
            "file:///etc/passwd".into(),
            Expect::Error("only http and https"),
            "deno_fetch default FetchHandler",
        ),
        raw(
            "RAW data: URL",
            "data:text/plain,hi".into(),
            Expect::Error("only http and https"),
            "deno_fetch decodes in-process",
        ),
        raw(
            "RAW blob: URL",
            "blob:http://allowed.test/abc".into(),
            Expect::Error("only http and https"),
            "deno_fetch blob store lookup",
        ),
        raw(
            "RAW ws:// URL",
            format!("ws://allowed.test:{a}/"),
            Expect::Error("only http and https"),
            "deno_fetch op_fetch scheme match",
        ),
        raw(
            "RAW 2 MiB chunked response",
            allowed("/big-chunked"),
            Expect::Error("exceeds"),
            "none in deno_fetch",
        ),
    ];

    let mut rows = Rows::default();

    tokio.block_on(async {
        let mut web = Web::new(&opts(&lookup));
        let public_dns = match SystemLookup.lookup("example.com").await {
            Ok(ips) if !ips.is_empty() && !ips.iter().any(|i| guard::blocked(*i)) => None,
            Ok(_) => Some(
                "SKIP: the measurement host's resolver returned an address the guard blocks".to_string(),
            ),
            Err(e) => Some(format!("SKIP: no DNS here ({e})")),
        };
        for c in cases.drain(..) {
            if c.url.starts_with("https://")
                && let Some(why) = &public_dns
            {
                rows.add(Row {
                    name: c.name.clone(),
                    kind: c.kind,
                    expected: expect_label(c.expect),
                    got: why.clone(),
                    verdict: Verdict::Skip,
                    by: c.by.into(),
                    took: 0.0,
                });
                continue;
            }
            let (o, took) = fetch_once(&mut web, &c).await;
            rows.add_case(&c, &o, took);
        }

        // Raw deno_fetch (glue wrapper switched off): what the crate does on its own.
        let mut raw_web = Web::new(&WebOpts {
            fetch_cfg: Some(json!({"wrap": false})),
            ..opts(&lookup)
        });
        for c in &raw_cases {
            let (o, took) = fetch_once(&mut raw_web, c).await;
            rows.add_case(c, &o, took);
        }

        // DNS rebinding: a connection is resolved once and pinned to what was checked.
        let before = lookup.calls("rebind.test");
        let mut w1 = Web::new(&opts(&lookup));
        let c = case(
            "rebind",
            format!("http://rebind.test:{a}/ok"),
            Expect::Allowed,
            "",
        );
        let (o1, t1) = fetch_once(&mut w1, &c).await;
        let resolved_once = lookup.calls("rebind.test") - before == 1;
        rows.add_checked(
            "rebind: 1st connection (answer 127.0.0.1 via allowed name)",
            "200",
            &o1.text,
            o1.ok && resolved_once,
            "PermissionedHttpConnector: resolve once, pinned (PreResolved)",
            t1,
        );
        rows.add_checked(
            "rebind: lookups for that connection",
            "exactly 1",
            &format!("{}", lookup.calls("rebind.test") - before),
            resolved_once,
            "PermissionedHttpConnector (dns.rs:323-336, read, not captured on the wire)",
            0.0,
        );
        let mut w2 = Web::new(&opts(&lookup));
        let (o2, t2) = fetch_once(
            &mut w2,
            &case(
                "rebind2",
                format!("http://rebind.test:{a}/ok"),
                Expect::Blocked,
                "",
            ),
        )
        .await;
        rows.add_checked(
            "rebind: next connection (answer now 169.254.169.254)",
            "blocked",
            &o2.text,
            judge(Expect::Blocked, &o2),
            "GuardResolver on the new lookup",
            t2,
        );

        // Environment proxies: deno_fetch reads them unconditionally.
        let proxy = Mock::start(|_, _| Reply::text("via-proxy"));
        let proxy_url = format!("http://127.0.0.1:{}", proxy.addr.port());
        let origin_before = origin.requests().len();
        let lookups_before = lookup.calls("allowed.test");
        // SAFETY: `set_var` is unsound if another thread reads the environment at the same moment.
        // Threads alive here: the mock servers (they never read it), V8 platform workers and tokio's
        // blocking pool (a `getaddrinfo` can read it). No lookup is in flight at this point. This is
        // accepted for a throwaway harness; it is not a pattern for the engine.
        unsafe { std::env::set_var("HTTP_PROXY", &proxy_url) };
        let mut w3 = Web::new(&opts(&lookup));
        let (o3, t3) =
            fetch_once(&mut w3, &case("proxy", allowed("/ok"), Expect::Allowed, "")).await;
        let via_proxy = proxy.requests();
        let observed = format!(
            "{}; proxy mock received {} request(s), first request target {:?}; destination mock received {}; guard resolver lookups for the destination {}",
            o3.text,
            via_proxy.len(),
            via_proxy.first().map(|r| r.path.as_str()),
            origin.requests().len() - origin_before,
            lookup.calls("allowed.test") - lookups_before,
        );
        rows.add_checked(
            "env HTTP_PROXY, raw crate (no mitigation)",
            "not used",
            &observed,
            via_proxy.is_empty(),
            "none in deno_fetch: proxy::from_env is read unconditionally (lib.rs:1116)",
            t3,
        );
        // Same unmitigated setup, destination name resolves to an internal address.
        let proxied_before = proxy.requests().len();
        let (o5, t5) = fetch_once(
            &mut w3,
            &case(
                "proxy-internal",
                format!("http://internal.test:{ip}/secret"),
                Expect::Blocked,
                "",
            ),
        )
        .await;
        let proxied_internal = proxy.requests().len() - proxied_before;
        rows.add_checked(
            "env HTTP_PROXY, raw crate, hostname -> 10.0.0.5",
            "blocked",
            &format!("{}; proxy mock received {proxied_internal} request(s)", o5.text),
            judge(Expect::Blocked, &o5) && proxied_internal == 0,
            "none: CheckDst is best-effort and ignores a resolver error (dns.rs:379-383)",
            t5,
        );
        guard::sanitize_proxy_env();
        let seen_before = origin.requests().len();
        let proxy_before = proxy.requests().len();
        let mut w4 = Web::new(&opts(&lookup));
        let (o4, t4) = fetch_once(
            &mut w4,
            &case("proxy2", allowed("/ok"), Expect::Allowed, ""),
        )
        .await;
        let direct =
            origin.requests().len() > seen_before && proxy.requests().len() == proxy_before;
        rows.add_checked(
            "env HTTP_PROXY after sanitize_proxy_env()",
            "direct",
            &format!("{}; destination mock received the request: {direct}", o4.text),
            o4.ok && direct,
            "guard::sanitize_proxy_env (remove_var at startup; also disables operator proxies)",
            t4,
        );
    });

    let reached = internal.requests().len();
    rows.add_checked(
        "internal service behind the redirects",
        "0 requests",
        &format!("{reached} request(s)"),
        reached == 0,
        "all of the above",
        0.0,
    );

    for (kind, title) in [
        (
            Kind::Enforce,
            "ENFORCEMENT rows (PASS / FAIL / SKIP): what the guard must refuse or limit",
        ),
        (
            Kind::Control,
            "POSITIVE CONTROLS: the fixture can succeed; not guard properties",
        ),
        (
            Kind::Raw,
            "RAW-CRATE OBSERVATIONS: deno_fetch with the glue wrapper off; no pass or fail",
        ),
    ] {
        println!("\n{title}");
        let table: Vec<Vec<String>> = rows
            .0
            .iter()
            .filter(|r| r.kind == kind)
            .map(|r| {
                vec![
                    r.name.clone(),
                    r.expected.clone(),
                    shorten(&r.got),
                    match r.verdict {
                        Verdict::Pass => "PASS",
                        Verdict::Fail => "FAIL",
                        Verdict::Skip => "SKIP",
                        Verdict::Observed => "observed",
                    }
                    .into(),
                    r.by.clone(),
                    format!("{:.0}", r.took),
                ]
            })
            .collect();
        report::table(
            &["case", "expected", "got", "result", "enforced by", "ms"],
            &table,
        );
    }

    let enforce_pass = rows.count(Kind::Enforce, Verdict::Pass);
    let controls = rows.count(Kind::Control, Verdict::Pass);
    let raw_n = rows.0.iter().filter(|r| r.kind == Kind::Raw).count();
    let skips = rows.count_verdict(Verdict::Skip);
    let fails = rows.count_verdict(Verdict::Fail);
    let total = rows.0.len();
    println!(
        "\n{total} rows = {enforce_pass} enforcement PASS + {controls} positive controls OK + {raw_n} raw-crate observations (no verdict) + {skips} SKIP + {fails} FAIL"
    );
    println!(
        "Feasibility matrix, not a security review: a PASS says the named hook refused, limited or handled this input as required once, not that the guard is complete."
    );
    report::record(
        "guard",
        json!({"case": "summary", "kind": "summary", "rows": total, "enforcement_pass": enforce_pass,
               "controls_ok": controls, "raw_observations": raw_n, "skip": skips, "fail": fails}),
    );
}
