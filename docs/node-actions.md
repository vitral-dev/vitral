# Node actions

**Experimental, and not enabled yet.** The pieces below exist in the engine, but nothing calls them:
`"use node"` files are not recognized by deploy, by the CLI or by action dispatch. With `VITRAL_NODE`
unset, which is the default, the engine never starts Node and nothing changes for an existing
deployment.

## What `"use node"` is for

A file whose first statement is `"use node"` holds actions that run in a separate Node.js process
(Node 22 or newer), not in V8 inside the engine. That is for npm SDKs that need Node's built-ins:
`node:net`, `node:crypto`, `node:stream`, `http`, a real `fetch`. The code is bundled into one ES module
on the developer's machine; the engine never runs `npm install`.

Such an action is `{ handler, args?, access? }` like any other: `handler(ctx, args)` with
`ctx.runQuery`, `ctx.runMutation` and `ctx.runAction`. There is no `ctx.fetch`. Node's own `fetch`
and `http` are the network.

## Modes

`VITRAL_NODE` selects how Node is started. Any other value, including a plain `spawn`, is a startup
error.

| `VITRAL_NODE` | Meaning |
|---|---|
| unset (or empty) | No Node. The engine starts either way. |
| `sidecar` | The production form: a separate runner program connects to the engine, in its own container or under its own OS user. Parsed today; using it returns "not implemented yet". |
| `spawn-unsafe` | The engine starts `node` itself, as child processes. **Local development only.** It uses the first `node` on the engine's `PATH`, or the absolute path in `VITRAL_NODE_BIN`. |

Why `spawn-unsafe` is unsafe: the child runs under the engine's own OS user. Node code can read
everything that user can read, which includes the engine's environment (`/proc/<pid>/environ`:
`VITRAL_MASTER_KEY`, `DATABASE_URL`, the admin token) and any file the engine reads. With the master
key and the database URL, it can read every tenant's secrets. Clearing the worker's environment
does not change that. The engine logs a warning when the first worker starts. Do not use this mode
for anything shared. A host without Docker that needs Node actions in production will use the sidecar
as a host service under a separate OS user.

Other settings:

| Variable | Default | Meaning |
|---|---|---|
| `VITRAL_NODE_BIN` | first `node` on `PATH` | `spawn-unsafe` only: absolute path of the `node` to start. |
| `VITRAL_NODE_WORKERS` | `4` | Worker processes, 1 to 64. One invocation at a time per process. |
| `VITRAL_NODE_EGRESS` | `guarded` | `guarded` or `direct`. See [Outbound network](#outbound-network). |

## Workers

The engine owns the worker script, [`runner/worker.mjs`](../runner/worker.mjs), and embeds it in the
binary. A worker is a `node` process started with a **cleared environment**, so the engine's variables are
not in its `process.env`. It runs one invocation at a time, so a timeout can kill it cleanly and its
CPU and memory belong to one call. It is reused warm and is replaced when it times out, leaves
work behind (below), has been sent a stale callback, or has served 500 invocations.

The worker's environment is cleared, so the engine looks `node` up itself, in its own `PATH`, and starts
that absolute path (it logs which one it chose). A `node` older than 22 is refused at start. A worker
leads its own process group: when the engine kills it, processes the action started go with it. On
Linux the worker also dies if the engine does, however that happens.

## Protocol

Frames in both directions on the worker's stdin and stdout: a 4-byte big-endian length, then that
many bytes of UTF-8 JSON, at most 16 MiB. A larger frame is an error and the worker exits.
stdout carries frames and nothing else. `console.*` and writes to `process.stdout` or
`process.stderr` become `log` frames while an invocation is live, and go to the engine's log
otherwise.

| Direction | Frame | Purpose |
|---|---|---|
| engine → worker | `load {artifact, hash}` | The bundled module's source. The worker writes it to a private temp dir (mode `0700`), imports it by file URL and removes the file. One per worker. |
| | `analyze` | Answered with the action exports: `[{name, access}]`. |
| | `invoke {id, name, args, env}` | Calls `handler(ctx, args)`. `env` is the app's variables: they are `process.env` for this call, replacing everything, and are emptied after it. |
| | `reply {seq, ok, value or error}` | The answer to a `call`. |
| worker → engine | `ready` | Once, at start. The worker refuses to start on Node older than 22. |
| | `log {id, level, message}` | A console line. |
| | `call {id, seq, op, payload}` | `op` is `query`, `mutation` or `action`; `payload` is `{name, args}`. |
| | `result {id, ok, value or error, pending}` | The end of the invocation. |

`pending` is true when the invocation left work behind: timers or handles beyond the worker's own, a
callback nobody answered, or an uncaught error or unhandled rejection. The engine recycles such a
worker rather than reuse it. Open keep-alive sockets count too, so an action that used `fetch`
usually leaves its worker to be replaced.

## Invocation ids and stale callbacks

The engine generates a random 128-bit id for each invocation and sends it in `invoke`. The `ctx` of
that call carries it, and every `call`, `log` and `result` the worker sends has it. The engine
accepts a frame only if its id is the invocation live on that worker.

The reason: workers are reused, and a promise nobody awaited, a `setTimeout` or an SDK retry timer
can fire after its invocation returned. Without the check the engine would take that callback for
the next caller on the same worker, which could be a scheduled job running as `system`. With it, the
callback is refused (it gets an error reply), counted, and the worker is recycled. The id is not a
secret from the code it runs with and does not need to be: it stops stale and confused callbacks,
not the deployment's own code.

On a deadline the engine kills the process and returns a timeout error; the worker is gone and the
id with it. Callbacks still being served when the result arrives are dropped with their replies.

## How it plugs in

`actions::run_node` is the one entry point for a Node action; nothing calls it yet. It takes the
pool (`NodePool`, built by the caller from `NodeConfig`), the unit's bundled module (its hash and
source), the unit's env version and variables, and the same inputs `actions::run` takes. The
registry and deploy do not know about Node actions yet, so nothing selects this path.

**Pool.** At most `VITRAL_NODE_WORKERS` processes, started on demand. A call that finds every
worker busy waits for one until its deadline and then fails with `server busy`. The deadline also
covers starting and loading a worker and the call itself, and is the same limit as a strict
action's (120 seconds, or 30 for an `httpAction`).

**Warm reuse and recycling.** A worker is keyed by the artifact hash and the env version of the
unit. A call takes an idle worker with the same key. Otherwise it starts one, first stopping idle
workers of other artifacts (least recently used first) if the pool is full. A worker goes back to
idle only if it finished cleanly, and is replaced when:

- it timed out, died, or broke the protocol;
- it left work behind, or was sent a stale callback (see above);
- it has served 500 invocations;
- the unit's env version moved on while it ran, or a call with a newer version arrived.

If the caller drops the call (a closed connection, a cancelled job), the worker is killed with its
process group, not returned to the pool. An error thrown by the action does not retire the worker.

**Callbacks.** `ctx.runMutation` runs as in a strict action: step `n` of the invocation has the
key `<idempotencyKey>:<n>`, a step that already ran returns its stored result, and a new one waits
for the tenant's mutation permit. The step number is taken when the engine reads the call
frame, before anything is awaited, and frames are read in the order the worker sent them. So the
numbers follow the order in which the action made its calls (including under
`Promise.all`), not the order they finish in, and a retry that makes the same calls in the same
order finds the same effects. An action that makes its calls in a data-dependent order breaks
that, as it does in a strict action.

At most 16 callbacks of an invocation are answered at a time. While 16 are pending the engine reads
nothing else from the worker (a result or a log line waits behind them), so an action cannot pile
up callbacks and their arguments in the engine.

**What works today.** `ctx.runMutation` and `console.*` (levels `debug`, `log`, `info`, `warn` and
`error`; any other level is logged as `log`; lines are cut and capped like those of a strict
action). `ctx.runQuery` and `ctx.runAction` fail with "not supported in node actions yet": an action
does not use the database, in any tier, and a Node action does not get more than that.

**Errors.** An error thrown by the action is the caller's, like a strict action's. A timeout reads
`timed out`. Failing to start or load Node is an internal error, so the client sees "internal
error" and the details go to the log. Arguments too large to send to the worker are the caller's
error. `server busy` keeps its class, as a retryable 503 on a route, when the pool had no slot in
time, when the deadline passed before the worker was started and loaded, or when a mutation
answered `server busy` and the action let it through unchanged.

## Secrets

`sidecar` is the target design and is not implemented yet; its column says what it will guarantee.

| | `sidecar` (target) | `spawn-unsafe` |
|---|---|---|
| `VITRAL_MASTER_KEY`, database URL, admin token | Will never be reachable: another container or OS user, and not in the worker's environment | Not in the worker's environment, but readable by Node code through the engine's OS user |
| The app's own variables | Will be sent with each `invoke`, only the app unit's | Sent with each `invoke`, only the app unit's |
| Variables of an isolated component | Never | Never |

## Outbound network

Node code uses the real `fetch`, `http` and sockets, so the engine's per-request guard does not
apply by itself.

- **`spawn-unsafe`: the guard is not enforced yet.** Workers connect directly. A later change will
  route `fetch`, `http` and `https` through a proxy inside the engine (with `NODE_USE_ENV_PROXY`).
  Even then it is advisory: the proxy only sees connections that choose to use it, and a raw
  socket or a custom agent bypasses it.
- **`sidecar` container (target):** will be enforced by the network. The container's only peer will be the engine, so
  nothing else will be reachable, and raw TCP such as SMTP or Postgres will be blocked.
- `VITRAL_NODE_EGRESS=direct` is for a single-owner self-host that needs SMTP or a database
  driver: no guard at all.

Node is not a sandbox. Isolation comes from the operating system or the container, not from a flag
in the worker.
