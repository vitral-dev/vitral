# web-APIs spike: web-standard APIs on the engine's `deno_core` embedder

A throwaway measurement harness. It is **not** part of the engine build, **not** a workspace member (the package has its own
empty `[workspace]`) and **not** wired into CI. Results and the verdict are in [`FINDINGS.md`](FINDINGS.md).

## Layout
- `Cargo.toml`, `Cargo.lock`: package `vitral-spike-web-apis`, deps pinned with `=` to the release train for `deno_core 0.412.0`.
- `src/`: the harness (`main.rs` dispatches the subcommands), `bare.rs` is the baseline binary (engine isolate setup only).
- `js/`: the glue that installs the web globals, plus the no-op telemetry stand-in `deno_fetch` insists on.
- `bundles/`: SDK bundles. `build.sh` writes `bundles/out/*.js` for stripe, openai, resend and cloudflare. `bundles/package-lock.json`
  **is committed** on purpose, so the transitive JavaScript versions behind the bundles can be reproduced; keep it out of any ignore list.
- `results/<subcommand>.jsonl`: one JSON line per measurement, appended on every run (delete the files first to regenerate).

## Reproduce
Needs Rust, network for the first `cargo build` (crates and the prebuilt V8 archive) and, for the bundles, Node 22+ with
network for `npm install`. Keep build output out of the repository:

```sh
cd spikes/web-apis
export CARGO_TARGET_DIR="${TMPDIR:-/tmp}/vitral-spike-web-apis-target"

./bundles/build.sh                       # writes bundles/out/{stripe,openai,resend,cloudflare}.js

cargo build --release                    # builds both binaries: vitral-spike-web-apis and bare
H="$CARGO_TARGET_DIR/release/vitral-spike-web-apis"

$H apis                                  # which web globals exist
$H startup                               # isolate creation: bare vs web vs web + V8 snapshot (30 runs each)
$H cold bundles/out/stripe.js --runs 21  # also openai, resend, cloudflare
$H sdk-smoke                             # one real SDK request each against a loopback mock
$H guard                                 # outbound guard matrix: enforcement rows, controls, raw-crate observations
$H cleanup                               # leftover timers/fetch, cancel vs recycle, per-call token
$H churn --isolates 8 --calls 20000 --seed 42   # seeded pool simulation (needs the bundles)
$H size --timed-build                    # binary sizes, lock-file counts, API use in the bundles, clean build time

cargo fmt && cargo clippy --release --all-targets -- -D warnings && cargo test --release
```

`FINDINGS.md` reports the median of three passes of `startup` and `cold` (run each three times). `size` runs the shell
commands it records (see the `command` field in `results/size.jsonl`) from this directory with `bash -c`, and needs `strip`,
`grep`, `sed`, `comm` and, for `--timed-build`, network; the sizes are those of the release build in `$CARGO_TARGET_DIR`.

## Notes
- Mock servers bind `127.0.0.1` on ephemeral ports only. Loopback is allowed only in `sdk-smoke` and `cleanup`, through the
  same kind of test switch the engine's `netguard` has; `guard` keeps it blocked, except for the two fixture names (`allowed.test`, `rebind.test`) that its fake resolver maps to loopback.
- `startup` spawns itself as `snapshot-build` to create the V8 snapshot in a separate process. The snapshot file is written
  next to the binary (inside the target directory, created with `O_EXCL | O_NOFOLLOW`) and removed after it is read; the
  harness also reads `deno_crypto`'s script from the cargo registry for the snapshot's residual table.
- `guard` and the other subcommands remove `*_PROXY` variables at start (which also disables any proxy configured that way);
  `guard` sets `HTTP_PROXY` itself to show why. Its rows are reported in three separate groups (enforcement, positive
  controls, raw-crate observations); only enforcement rows count as evidence about the guard.
- `guard` has one network-dependent row (https to a public host); it reports SKIP when the resolver returns an address the
  guard blocks or no address.
