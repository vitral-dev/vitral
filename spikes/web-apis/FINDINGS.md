# web-APIs spike: web-standard APIs on the engine's embedder

**Question.** Can the engine's `deno_core =0.412.0` embedder (`src/isolate.rs`) get fetch, URL, TextEncoder/Decoder,
WebCrypto, AbortController, Headers/Request/Response, streams, Blob/FormData, timers, structuredClone and atob/btoa by
composing Deno's extension crates, without `deno_runtime`, and what does it cost?

**Verdict: composition works (YES, with caveats); exposing `fetch` does not yet.** Of 33 names probed, 30 are present and
Buffer, process, Deno are absent; 4/4 SDK bundles make a real request through the SDK. The guard matrix has 51 rows:
40 enforcement PASS, 3 positive controls, 5 raw-crate observations (no verdict), 1 SKIP, 2 FAIL (both with an
environment proxy, avoided by removing the variables). **Feasibility matrix, not a security review. `fetch` is not ready
to expose:** the response cap, timeout and scheme filter are JavaScript wrappers that were not attacked; the proxy defence
is `remove_var` at startup; `deno_permissions` cannot express CIDR ranges; TLS was not exercised. See "Outbound guard".

## Method and machine
Harness in this directory (`README.md`). Release builds, target directory outside the repository (`$CARGO_TARGET_DIR`).
8 cores (`nproc`), 16002 MiB RAM (`free -m`), `rustc 1.100.0`, Linux 6.12.113, shared host (other load unknown). Timings are
the median of three passes (30 runs per pass for `startup`, 21 for `cold`); raw lines are in `results/*.jsonl`. Every
number below comes from those files, regenerated for this revision; the ones from `size` carry their shell command.

## Version set
The release train matching deno_core 0.412.0 resolved unchanged: deno_core 0.412.0 (one copy, `cargo tree -i deno_core`), v8 150.4.0,
deno_web 0.290.0, deno_webidl 0.259.0, deno_fetch 0.283.0, deno_crypto 0.273.0, deno_permissions 0.118.0, deno_tls 0.246.0,
deno_features 0.56.0, deno_net 0.251.0, deno_error 0.7.1. Extra direct deps: http 1.6.0, hyper-util 0.1.21,
sys_traits 0.1.29 (features `real`, `libc`, otherwise `RealSys: EnvHomeDir` fails). `deno_fs`, `deno_io` come in transitively.
`size` (one run, 8 cores, registry cache warm, includes fetching the V8 archive): 79 s for a from-scratch release build.
The spike lock has 477 packages (including the spike); the engine lock has 486. 122 crate names in the spike lock are not in
the engine lock. The spike lock has rustls (1 entry) and aws-lc-sys (2) and no native-tls; the engine lock has native-tls (1)
and neither of the others, so composing the crates into the engine adds a second TLS stack.

## Composition: what the glue had to do
1. The crates ship their JS as `lazy_loaded_js` and install no globals; `deno_runtime` normally does that. `js/web_glue.js`
   (224 lines) defines the lazy global getters with `core.defineGlobalProperties`.
2. `deno_fetch/26_fetch.js` loads `ext:deno_telemetry/{telemetry,util}.ts` on first call. The crate is not in the train,
   so a no-op extension of the same name stands in (25 lines, `js/telemetry.ts`, `js/util.ts`).
3. `deno_fetch/22_http_client.js` loads `ext:deno_net/02_tls.js`, so the `deno_net` extension is registered. Its TCP/UDP/QUIC
   ops are then in the op table; they are only reachable through `Deno.core`, which the harness deletes (not attacked).
4. `op_fetch` needs a `PermissionsContainer` in `OpState`: built net-only from `deno_permissions` (no callback API; the
   permissions are allow/deny descriptor lists, with no CIDR rule, so they cannot express "deny private ranges").
5. `deno_web`'s timers throw "Illegal invocation" unless `this` is `globalThis` (fixed in the glue).
6. `JsRuntime::new` needs a tokio context (V8 delayed tasks); the engine already enters one.
7. Isolates sharing a thread must be dropped last-in first-out (V8 fatal otherwise). The engine uses one thread per isolate.
8. The engine's `BAN_JS` and `RESET_JS` (Date, Math.random, globals reset) are not applied in the spike.

Binary size (`size`): `bare` is a minimal deno_core binary with the engine's isolate setup only, not the engine; same profile.

| | bare | web build | delta |
|---|---|---|---|
| unstripped | 67,654,136 B | 95,443,472 B | +27.8 MB (+41%) |
| stripped | 50,476,824 B | 72,050,552 B | +21.6 MB (+43%) |

The engine binary already links hyper, reqwest and tokio, so its real delta is smaller than this: treat +21.6 MB as an upper bound.

## Startup (`startup`, create a `JsRuntime`, 128 MiB heap cap, same thread)
| variant | create p50 / p95 ms | V8 heap used MiB, as created / after GC | RSS per isolate, 8 alive, MiB | drop ms |
|---|---|---|---|---|
| bare (engine today) | 4.9 / 5.2 | 1.25 / 0.85 | 3.0 | 0.3 |
| web, lazy globals | 7.2 / 7.8 | 1.85 / 1.20 | 3.2 | 0.3 |
| web, all globals touched | 19.3 / 19.9 | 3.41 / 2.55 | 4.1 | 0.5 |
| web + V8 snapshot (all but deno_crypto pre-evaluated) | 2.8 / 3.0 | 1.84 / 1.75 | 0.5 | 0.2 |

The "as created" heap is not like-for-like: a snapshot-booted isolate starts collected and the others have not run a GC.
The "after GC" column (median of 5 extra creates each, forced with `low_memory_notification`) is the comparable one. The
snapshot is 1.9 MiB, built in 64 ms in a child process (V8 aborts if a snapshot-building process then creates normal isolates).
It cannot contain `deno_crypto` (its JS creates cppgc objects while loading: panic at `deno_core cppgc.rs:84`); that script is
passed via `residual_lazy_js_sources`, read from the cargo registry by the harness. The RSS per isolate with 8 alive was not
investigated. The RSS delta per single create (0.5 to 1.0 MiB, `rss_delta_kb`) does not track the V8 heap, so V8 heap is the
per-isolate memory figure here.

## Cold evaluation of the SDK bundles (`cold`, fresh isolate each, no code cache)
| bundle | bytes | eval p50 / p95 ms | heap used / total MiB | after GC used / total | re-eval p50 | RSS Δ MiB | cap hit |
|---|---|---|---|---|---|---|---|
| resend | 212,769 | 4.9 / 5.3 | 2.4 / 4.5 | 1.8 / 2.7 | 3.2 | 1.5 | 0/63 |
| stripe | 779,320 | 7.5 / 7.8 | 4.0 / 6.2 | 3.3 / 4.0 | 6.0 | 2.5 | 0/63 |
| cloudflare | 2,522,108 | 25.5 / 32.7 | 12.2 / 16.1 | 8.8 / 10.1 | 27.4 | 5.6 | 0/63 |
| openai | 1,096,111 | 46.0 / 51.0 | 6.3 / 8.3 | 5.0 / 5.8 | 34.9 | 3.7 | 0/63 |

The re-eval (the same bundle a second time in the same isolate) is a repeat of the work, not a warm-call figure.
Bundling is attempted only for these four SDKs. SDKs that import Node built-ins would need shims to be bundled for this tier;
others were not assessed.

## SDK smoke (`sdk-smoke`, loopback mock, loopback allowed only in this subcommand)
| SDK | result | request seen by the mock | eval / first request ms |
|---|---|---|---|
| stripe 23.2.0 | PASS | `GET /v1/balance`, bearer key | 9 / 22 |
| openai 7.67.0 | PASS | `GET /v1/models`, bearer key | 44 / 13 |
| resend 6.41.0 | PASS | `POST /emails`, 77 B body, bearer key | 5 / 16 |
| cloudflare 7.3.0 | PASS | `GET /accounts`, bearer token | 30 / 33 |

No missing API was reported. Use of web APIs in the four bundles (`size`, matching lines summed over the bundles; number of
bundles with a match in brackets): streams 87 (3), FormData 33 (3), AbortController/Signal 14 (3), crypto 28 (3),
Blob/Text coders 40 (4), Headers/URL 79 (4). Patterns are in `results/size.jsonl`.

## Outbound guard (`guard`)
**Feasibility matrix, not a security review. `fetch` is not ready to expose:** the response cap, timeout and scheme filter are
JavaScript wrappers around `fetch` and were exercised only with ordinary requests (no attempt to reach the unwrapped `fetch`
or the raw ops); the proxy defence is `remove_var` at startup, which also turns off every proxy an operator configured
through those variables, for the whole process; `deno_permissions` cannot express CIDR ranges, so address rules live only in the
resolver and request hooks; TLS is unexercised (the one https row was skipped). A PASS means the named hook refused, limited or handled this input as required
once, not that the guard is complete.

Address rules are the pure functions of `src/netguard.rs`, copied. Hostnames go through `Options.resolver` (`GuardResolver`),
which rejects the whole answer if any address is internal; `deno_fetch`'s `PermissionedHttpConnector` then connects to
that same list (`dns.rs:323-336`, read, not captured on the wire). IP literals never reach the resolver, so
`Options.request_builder_hook` checks them. Redirects are followed in JS (`26_fetch.js`), so each hop is a new `op_fetch`
and re-enters both. 51 rows: **40 enforcement PASS, 3 positive controls, 5 raw-crate observations, 1 SKIP, 2 FAIL**
(the `guard` command prints them in separate tables and writes `kind`, `result` and a `pass` that is null for SKIP and raw rows).

**Enforcement rows that passed (40)**
| rows | n | result | enforced by |
|---|---|---|---|
| literals 169.254.169.254, 127.0.0.1:P, [::1], 10.0.0.5, 100.64.0.1, [fd00::1], [fe80::1], [64:ff9b::a00:1], [64:ff9b:1:a9fe:a9:fe00::], [::ffff:127.0.0.1] | 10 | blocked | `request_builder_hook` |
| spellings the URL parser normalises: `http://0/`, 127.1, 0x7f.1, 2130706433, `127.0.0.1.` | 5 | blocked | URL parser, then the hook |
| localhost, `localhost.`, a name for 10.0.0.5, a name for public + private | 4 | blocked | `GuardResolver` |
| 302/307 to metadata and to loopback, 302 to a name for 10.0.0.5 | 5 | blocked; the internal mock saw 0 requests | JS hop, then hook or resolver |
| redirect loop | 1 | error after 20 hops | `26_fetch.js` `redirectCount` |
| DNS rebinding (1st answer allowed, later ones 169.254.169.254) | 3 | 1 lookup per connection; next connection blocked | connector pinning + resolver |
| `Host: 169.254.169.254` override | 1 | the mock asserted `Host == allowed.test:PORT` and got it | `op_fetch` skips Host unless `allow_host` (`lib.rs:535`) |
| 1 MiB cap: exactly 1 MiB passes; 2 MiB announced and 2 MiB chunked rejected | 3 | PASS | **JS glue only** |
| timeout (1 s configured) | 1 | `TimeoutError` at 1002 ms | **JS glue only** (30 s default) |
| file:, data:, blob:, ws:, ftp: | 5 | refused | **JS glue only** |
| env `HTTP_PROXY` after `guard::sanitize_proxy_env()` | 1 | direct | `remove_var` at startup |
| internal service behind the redirects | 1 | 0 requests | all of the above |

**SKIP (1).** https to a public host: the measurement host's resolver returned an address the guard blocks. The TLS path is not exercised.

**FAIL (2), env `HTTP_PROXY` set, nothing removed.**
- The proxy mock received the request (target `http://allowed.test:PORT/ok`); the destination mock received none. The guard
  resolver was still asked once about the destination, but the connection went to the proxy.
- A name that resolves to 10.0.0.5 also reached the proxy: `deno_fetch`'s `CheckDst` is best-effort and treats a resolver error
  as "let the proxy handle it" (`dns.rs:379-383`).
- Stripping the variables avoids both, process-wide. The engine's guarded fetch client (`src/actions.rs`) sets `no_proxy()`, but its
  other reqwest clients (auth, OAuth, backup, alerts) do not and would lose an operator-configured proxy. **No guard design exists yet for a
  deployment that must send traffic through a required egress proxy:** the proxy resolves the destination itself, so
  address pinning does not apply, and `CheckDst` is best-effort.

**Positive controls (3, not guard properties):** redirect to the allowed origin, the allowed origin, and `Host` without an
override (shows the Host assertion can pass).

**Raw-crate observations (5, glue wrapper off, no verdict):** `file:` gives a NetworkError; `data:` is decoded in-process
(200, body read); `blob:` is not found; `ws:` is "scheme not supported"; a 2 MiB chunked response is read in full (2,097,152 B):
`deno_fetch` has no response cap.

## Cleanup (`cleanup`): a call leaves a timeout, an interval and a fetch to a hanging server
| check | result |
|---|---|
| cancel in place: `cancelAll()` | 0.94 ms; hung socket closed at the mock 3 ms later; 0 pings and only `fetch-err:AbortError` in the next 700 ms; isolate served a new fetch |
| cancel in place: what it does not cancel | only pending async work: globals the call wrote stay (`__ev` survived; clearing them is `RESET_JS`'s job, open below). `AbortSignal.timeout(300)` **fired anyway** after `cancelAll`: `deno_web`'s own timers are not in the glue's tracked set |
| recycle: `drop(JsRuntime)` | 0.48 ms; socket closed 3 ms later; 0 callbacks in 700 ms; replacement isolate 8.4 ms |
| continuation-preserved embedder data | `AsyncVariable` carried a token through microtask, `then`, `await`, timer, fetch and body read (14/14 correct, calls A and B interleaved). A token set from Rust with `scope.set_continuation_preserved_embedder_data` (a `HandleScope` method in v8 150, not an `Isolate` one) was seen by promise, timer and fetch continuations (3/3). Both probes ran in an isolate that keeps `Deno.core` (`keep_deno: true`, not the production setup); the Rust-set token was tested for one call, with no interleaving |
| 128 MiB heap cap with the extensions | runaway allocation terminated and flagged after 105 ms |

## Pool partitioning (`churn`, simulation, not a real pool)
8 isolates, two units (stripe, openai), 20,000 calls, seed 42, 25 ms fixed service time, Poisson arrivals sized from the
service time only (eval cost is not in the utilisation), one bundle per isolate; costs measured in the run (stripe eval
7.8 ms, openai 44.9 ms, isolate create 7.2 ms); a unit switch recycles the isolate.

| mix, utilisation | dispatcher | cold evals | mean latency ms |
|---|---|---|---|
| 50/50, 0.5 | naive / warm-affinity / partition | 10,042 / 72 / 8 | 52 / 28 / 26 |
| 50/50, 0.9 | naive / warm-affinity / partition | 9,998 / 1,567 / 8 | 17,663 / 315 / 49 |
| 90/10 load, partition sized 4/4, 0.9 | warm-affinity / partition | 1,140 / 7 | 88 / 19,693 |

In this model, naive dispatch is unstable at high load, a static split is best when sized right and collapses when the mix
drifts, and warm-affinity (earliest completion, counting load cost) stays bounded. Two units and a fixed service time do not
justify a dispatcher choice for a real pool.

## Fallback
Not implemented and not measured, because the crates composed. The bundles' use of streams, FormData, AbortSignal,
crypto and Blob (counts above) suggests a hand-written `fetch` + `Headers/Request/Response` would have to grow most of it.

## Recommendation
Use the web crates as the base. Cost: +2.3 ms isolate creation (7.2 vs 4.9 ms p50; 2.8 ms with a snapshot that leaves out
`deno_crypto`), up to +21.6 MB stripped binary (upper bound, see above), +0.35 MiB V8 heap after GC (+0.6 MiB as created),
a second TLS stack in the lock, and four pieces of owned glue: global wiring, telemetry stand-in, the fetch wrapper (cap,
timeout, schemes, cancellation) and proxy-env removal. **Do not expose `fetch` to untrusted code yet.** This was a
feasibility matrix, not a security review: the cap, timeout and scheme filter are JS-only and unattacked, the proxy defence
is `remove_var`, `deno_permissions` cannot express CIDR ranges, TLS is unexercised, and there is no design for a required
egress proxy. In the simulated pool above warm-affinity stayed bounded; that is a property of the model, not a choice of dispatcher.

## Not measured / open
- TLS handshake, HTTP/2 and any real https (the https row was SKIP); rustls provider setup was never exercised.
- Attempts to bypass the JS wrappers (cap, timeout, scheme filter, cancellation). `createHttpClient({proxy})` and
  `op_fetch_custom_client` (a client with `allow_host` or its own proxy) and the registered `deno_net`/`deno_fs` ops are
  reachable only through `Deno.core`, which is deleted: listed as open, not attacked.
- `cancelAll` does not see `deno_web`'s own timers (`AbortSignal.timeout`); a guard-grade cancel needs those tracked or a recycle.
- A guard for a required egress proxy; the process-wide effect of removing `*_PROXY` on the engine's other HTTP clients.
- Debug-build numbers; the engine's own release profile (LTO/strip) and the delta against the real engine binary.
- `BAN_JS`/`RESET_JS` interplay: globals surviving `cancelAll`, warm re-use of an isolate with a live fetch client,
  pooled connections and lazy globals.
- Request-body size limits, concurrency limits, many parallel fetches.
- V8 code cache for bundles; snapshot with residual sources wired through a real `build.rs`.
- Pinning was shown by lookup count and by reading `dns.rs`, not by packet capture; the churn model is a simulation.
