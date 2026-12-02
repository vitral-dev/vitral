# Node actions

**Experimental, and development only.** A file that starts with `"use node"` is bundled by the CLI
into a Node module, deployed with `POST /admin/deploy` and run by the engine on a Node worker. It
needs `VITRAL_NODE=spawn-unsafe`, so today it is a local-development feature. With `VITRAL_NODE`
unset, which is the default, the engine never starts Node, nothing changes for an existing
deployment, and a deploy that carries a Node module is refused (see [Deploying](#deploying)).

Not there yet: the `sidecar` mode (and with it an outbound guard that is enforced rather than
advisory), the web tier (`"use web"`), a per-deployment rate limit on outbound requests,
`ctx.auth.requireMember` (call a query that does it instead, see [`ctx`](#ctx)) and a journal for
what a Node action calls (it runs once instead, see [Calling](#calling)).

## What `"use node"` is for

A file whose first statement is `"use node"` holds actions that run in a separate Node.js process
(Node 22 or newer), not in V8 inside the engine. That is for npm SDKs that need Node's built-ins:
`node:net`, `node:crypto`, `node:stream`, `http`, a real `fetch`. The code is bundled into one ES module
on the developer's machine; the engine never runs `npm install`.

Such an action is an **export** of the file: `export const sendMail = { args, access, returns?, handler }`.
The export name is the action's name, as a client and `ctx.scheduler.runAt` call it. `handler(ctx,
args)` has `ctx.runQuery`, `ctx.runMutation`, `ctx.runAction` and `ctx.auth` (see [`ctx`](#ctx)).
There is no `ctx.fetch`: Node's own `fetch` and `http` are the network.

```ts
"use node";
import nodemailer from "nodemailer";

export const sendMail = {
  args: { tenantId: { t: "string" }, to: { t: "string" } },
  access: "member",
  returns: { t: "object", fields: { sent: { t: "boolean" } } },
  handler: async (ctx, args) => {
    // …
    return { sent: true };
  },
};
```

`args` and `returns` are validators in the JSON form the strict `v.*` builders produce
(`{ t: "string" }`, `{ t: "optional", inner: … }`), and `access` is any of the modes of
[access](operations/access.md), `{ custom }` included (the handler then checks the caller with
`ctx.auth`). An export that is not an object with a `handler` function is not an action. Each action
is exported by name from exactly one `"use node"` file: `export default`, and a name two files both
export, fail the bundle (`vitral deploy`) instead of leaving the action out. `NodeActionCtx` in
[`scenes/vitral.d.ts`](../scenes/vitral.d.ts) types the `ctx` of the handler.

## `ctx`

Everything a Node action does in the engine runs **as its caller** (the identity of the call that
started it), with that caller's tenant limits. A job, a cron or a migration is `system`. What the
action cannot reach from here, it cannot reach by changing its arguments: the engine holds the
caller, and the worker only asks.

| | |
|---|---|
| `ctx.auth` | The same surface as a strict action's: `await ctx.auth.getUserIdentity()` (the claims of a JWT, else `null`; a copy each time), `ctx.auth.kind` (`"user"`, `"server"`, `"anonymous"` or `"system"`) and `ctx.auth.serverKey()` (`{ tenantId }`, `null` for a project-wide key; `null` when no key called). The object is frozen. There is no `requireMember`, as in a strict action. |
| `ctx.runMutation(name, args)` | Commits the mutation as the caller. A public mutation passes its own `access` gate, an `internalMutation` is callable. Unchanged by this section: it has the tenant's mutation permit and no journal (below). |
| `ctx.runQuery(name, args)` | Runs a query as the caller: a public query passes its own `access` gate (a job runs as `system` and passes any), an `internalQuery` is callable, and the arguments are checked first. A strict action has no `ctx.runQuery`: this is new with Node. It spends the tenant's query permit. In a client's call it reads from the client query pool (`VITRAL_QUERY_POOL_SIZE`), like `/api/query`, so what it reads cannot hold up mutations; a job reads from the main pool. |
| `ctx.runAction(name, args)` | Runs another action, strict or Node, as the caller, through the same router a client's call uses. Its `access` gate runs first for a public one (a job passes), an `internalAction` is callable, and a public action that declares no `access` or an `httpAction` is refused. It spends the tenant's action permit. |

**Who the caller is.** The engine holds it for the invocation (the `identity` the call came with: a
user's claims, a `vtk_` key, nobody for a job). Nothing about it goes into the worker's
environment. At the start of an invocation the worker sends one `auth` callback and builds `ctx.auth`
from the answer, so `kind` and `serverKey()` are synchronous as in a strict action. A `ctx` kept
past its invocation, and a callback sent after it ended, find nothing: see
[Invocation ids](#invocation-ids-and-stale-callbacks).

**Errors.** A failed call rejects with the error's message, as it does in a strict action's
`runMutation`: a gate refusal (`no access`, `not authenticated`), a validation error, a `returns`
mismatch, a limit (`429` text). An engine failure (a database or isolate error) is the text
`internal error` here, not its detail, and the detail goes to the engine's log. `server busy`
passes as it is: if the action lets it through unchanged, the call answers 503 and may be retried.

**`runAction`.**

- *Depth.* An action called by a client or a job is level 0. It can call a level 1, which can call
  level 2, up to level 4, which cannot call one more: the call fails with `ctx.runAction: actions can
  call other actions 4 levels deep at most`. A recursive chain stops there.
- *Workers.* A nested Node action runs on **another** worker: the one that called it stays busy
  until it returns. A nested call never waits for a worker: if every one is taken it fails with
  `server busy` at once, so a full pool of actions all waiting for one more cannot deadlock. With
  `VITRAL_NODE_WORKERS=1` an action cannot call another Node action. A nested *strict* action
  takes an action isolate and waits for one as any call does (`server busy` if none frees up).
- *Open calls.* One invocation can have 4 `ctx.runAction` calls open at once (a `Promise.all` over
  more fails the extra ones, `ctx.runAction: at most 4 actions can run at once in one call`).
- *Time.* A nested call has the limit of a client's call, 30 s, and never runs past the end of the
  outer one: it gets the shorter of the two. Inside a job (120 s) each nested call is still capped
  at 30 s.
- *Session.* A nested call does not check the caller's session or token expiry again. A session
  revoked, or a token expired, while the action runs does not stop the calls it makes before it
  ends, which is bounded by the action's limit (the same as in a strict action).
- *Journal.* Nothing nested is journaled. A Node action runs once and has no stable key to derive a
  step from, so a nested strict action is a plain call too: its own `ctx.runMutation` calls commit
  directly, as the Node action's do, and it is not replayed or retried.
- *Client caps.* A call tree that a client started stays inside the client caps
  (`VITRAL_ACTION_CLIENT_CONCURRENCY`, `VITRAL_ACTION_CLIENT_NODE_CONCURRENCY`), which leave room
  for jobs and crons. The client's own call holds one slot; each nested Node action also takes one
  of the Node slots, and each nested strict action one of the global ones, and holds it until it
  ends. With none free the nested call fails with `server busy` at once. The default Node cap is
  half of the workers, so a client's Node action can call another Node action only with 4 workers
  or more (or a higher `VITRAL_ACTION_CLIENT_NODE_CONCURRENCY`). A job's or a cron's tree has no
  such cap and can use the whole pool.

**Access for a handler with `{ custom }`.** Without `requireMember`, check the caller with
`ctx.auth`, or call a query that does, as the caller:

```ts
"use node";
export const refund = {
  args: { tenantId: { t: "string" }, orderId: { t: "string" } },
  access: { custom: "membership is checked by the orders:mine query" },
  handler: async (ctx, args) => {
    // `orders:mine` has access "member": it throws unless the caller belongs to args.tenantId.
    const order = await ctx.runQuery("orders:mine", { tenantId: args.tenantId, orderId: args.orderId });
    // …
  },
};
```

The check must be a **public** query with a gate (as `orders:mine` is) or `ctx.auth`: an
`internalQuery` skips the gate, so a `custom` action that only calls one checks nothing, and a key
scoped to one tenant can read another's rows through any internal function. This is the same as in
strict code.

## Deploying

A file is a Node file if its **first statement** is the directive `"use node"` (comments may come
before it). `vitral deploy` and `vitral dev` bundle those files apart from the rest:

- One ES module for `platform: "node"`, with npm packages bundled in and the `node:*` built-ins
  left external. The module's exports are the actions. Up to 4 MiB.
- The other files are the strict script, as before. A strict file cannot import a `"use node"`
  file: the CLI refuses it with the importing file and line. Call such an action by name with
  `ctx.runAction`, or schedule it.

The deploy body carries the module on the app unit, `{"name": "app", "js": "…", "node": {"js": "<module>"}}`
(see [admin](operations/admin.md#post-admindeploy)). The engine loads the module in a worker to read
what it exports, registers each export as a public `action` (it is listed with `runtime: "node"`
in `GET /admin/functions`, and `api.d.ts` has it like any action) and stores the module once, by its
SHA-256, in `node_artifacts`. The stored bundle keeps the exports, so an engine restarted without Node
still boots, and only a call to a Node action fails. A name that a scene already uses, or an invalid
declaration, makes the deploy `invalid_bundle`.

This works in push mode only (`VITRAL_SCENES_SOURCE=push`, development): an engine that loads
`SCENES_DIR` concatenates the `.ts` files as they are and cannot carry a Node module, so it
**refuses to start** on a file that begins with `"use node"` and says which one (it would otherwise
load it as strict code, and its actions would never run in Node). The same goes for
`vitral access check` on such a directory. A component's server entry cannot be a `"use node"` file
or import one (the CLI refuses it, naming the file): Node actions belong to the app unit, in its
scenes directory.

With Node off (`VITRAL_NODE` unset, or `sidecar`, which is not implemented), a deploy or a
`/admin/codegen` dry run that carries a module is refused: **409** `node_runtime_unavailable`, and
nothing changes.

## Calling

A Node action runs where its caller asks, through the one dispatcher (`actions::dispatch`):

- `POST /api/action` runs it synchronously as the caller, after the `access` gate and the
  arguments check, and validates the result against `returns`. See [HTTP API](architecture.md#http-api).
  The call is stored nowhere and not retried.
- `ctx.scheduler.runAt` with an `idempotencyKey` and `cronJobs()` run it as a job, as `system`, with
  no durable steps: its `ctx.runMutation` calls commit directly. **A Node job runs once**: a failure
  is final (the job is `failed`, never queued again), and one found `running` after a crash is
  marked `failed` too, because it may already have acted outside the engine. A strict action keeps
  its journal and retries.

With Node off, a call answers 503 `node_runtime_unavailable` (a job records the same text as its
error); the log says what the operator can do. A `"use web"` action would answer "not supported yet": that tier does not exist.

## Modes

`VITRAL_NODE` selects how Node is started. Any other value, including a plain `spawn`, is a startup
error.

| `VITRAL_NODE` | Meaning |
|---|---|
| unset (or empty) | No Node. The engine starts either way. |
| `sidecar` | The production form: a separate runner program connects to the engine, in its own container or under its own OS user. Parsed today; it is not implemented, so the engine runs as if Node were off (and says so). |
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
| `VITRAL_NODE_EGRESS_DEBUG` | unset | Any non-empty value: the egress proxy logs the destination host (nothing else) of each request, allowed or refused. |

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
| | `analyze` | Answered with the action exports: `[{name, access, args, returns}]`, each as plain JSON (`args` defaults to `{}`, the rest to `null`). |
| | `invoke {id, name, args, env}` | Calls `handler(ctx, args)`. `env` is the app's variables: they are `process.env` for this call, replacing everything, and are emptied after it. |
| | `reply {seq, ok, value or error}` | The answer to a `call`. |
| worker → engine | `ready` | Once, at start. The worker refuses to start on Node older than 22. |
| | `log {id, level, message}` | A console line. |
| | `call {id, seq, op, payload}` | `op` is `query`, `mutation` or `action`; `payload` is `{name, args}`. `op: "auth"` (`payload` `{}`) asks who is calling, once, before the handler runs; the answer is `{kind, identity, server}`. |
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

`actions::dispatch` looks the function up in the registry and, for a Node action, calls
`actions::run_node`. It takes the pool (`NodePool`, which the engine builds once from `NodeConfig` at
startup, only when `VITRAL_NODE` is set), the live module (its hash and source), the app's variables
and their version, and the same inputs `actions::run` takes. `NodePool::analyze` is what a deploy
uses to read a module's exports: it runs the module's top level on a worker of its own that is not
kept for calls.

**Pool.** At most `VITRAL_NODE_WORKERS` processes, started on demand. A call that finds every
worker busy waits for one until its deadline and then fails with `server busy`. The deadline also
covers starting and loading a worker and the call itself, and is the same limit as a strict
action's (120 seconds, or 30 for a client's call and for an `httpAction`).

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

**Callbacks.** The engine side of an invocation is one `ActionHost` (`src/node/host.rs`), built by
`actions::run_node` from the caller's identity, the tenant's limits and the call's deadline. It is
the invocation context: it lives for the invocation, the worker channel hands it a frame only if
the frame carries the live invocation id, and the pool takes the id away when the call ends.

`ctx.runMutation` is numbered like a strict action's: step `n` of the invocation would have the
key `<idempotencyKey>:<n>` and the step number is taken when the engine reads the call frame,
before anything is awaited, and frames are read in the order the worker sent them. So the numbers
follow the order in which the action made its calls (including under `Promise.all`), not the
order they finish in. Today a Node action has no owner (see [Calling](#calling)), so no step is
stored or replayed and the mutation commits directly, and a new one does not wait for the tenant's
mutation permit: it fails with the limit's text. `ctx.runQuery`, `ctx.runAction` and
`ctx.auth` take no step number.

At most 16 callbacks of an invocation are answered at a time. While 16 are pending the engine reads
nothing else from the worker (a result or a log line waits behind them), so an action cannot pile
up callbacks and their arguments in the engine.

`console.*` goes to the call's log (levels `debug`, `log`, `info`, `warn` and `error`; any other
level is logged as `log`; lines are cut and capped like those of a strict action).

**Errors.** An error thrown by the action is the caller's, like a strict action's. A timeout reads
`timed out`. Failing to start or load Node is an internal error, so the client sees "internal
error" and the details go to the log. Arguments too large to send to the worker are the caller's
error. `server busy` keeps its class, as a retryable 503 on a route, when the pool had no slot in
time, when the deadline passed before the worker was started and loaded, or when a query, a
mutation or an action answered `server busy` and the action let it through unchanged.

## Secrets

`sidecar` is the target design and is not implemented yet; its column says what it will guarantee.

| | `sidecar` (target) | `spawn-unsafe` |
|---|---|---|
| `VITRAL_MASTER_KEY`, database URL, admin token | Will never be reachable: another container or OS user, and not in the worker's environment | Not in the worker's environment, but readable by Node code through the engine's OS user |
| The app's own variables | Will be sent with each `invoke`, only the app unit's | Sent with each `invoke`, only the app unit's |
| Variables of an isolated component | Never | Never |

## Outbound network

Node code uses the real `fetch`, `http` and sockets, so the engine's per-request guard does not
apply by itself. `VITRAL_NODE_EGRESS` decides what happens instead:

| Setting | Path | Guard |
|---|---|---|
| `guarded` (default), `spawn-unsafe` | `fetch`, `http` and `https` go through a forward proxy inside the engine | **Advisory.** Every connection that uses the proxy gets the guard of `ctx.fetch`; a raw socket (`node:net`, `node:tls`, `dgram`), `node:http2`, the npm `undici` package, or an agent made with `new http.Agent()` goes around it. Many SDKs build their own keep-alive agent (`agentkeepalive`-based clients, Stripe's), so their traffic may skip the proxy. |
| `guarded`, `sidecar` container (target) | The same proxy, in a container with no other route out | Will be enforced by the network: raw TCP such as SMTP or Postgres is blocked too. Not implemented. |
| `direct` | Straight out | None. For a single-owner self-host that needs SMTP or a database driver. The engine logs a warning at startup. |

**The proxy.** With `guarded`, the engine starts a forward proxy when the Node pool is created. It
listens on `127.0.0.1`, on a port the OS picks, and stops with the pool. Each worker is started with
`HTTP_PROXY`, `HTTPS_PROXY` (and the lowercase names) set to it, an empty `NO_PROXY` (so loopback is
not skipped) and `NODE_USE_ENV_PROXY=1`, which makes `fetch`, `http` and `https` honor them. The worker
talks to the engine over stdin and stdout, so there is no callback address that would have to bypass the proxy.
`direct` sets none of this. The worker's environment is cleared in both cases. In `guarded` mode the
app's own variables cannot change proxy selection: `NO_PROXY` and `no_proxy` stay empty and any `HTTP_PROXY`,
`HTTPS_PROXY` or `NODE_USE_ENV_PROXY` the app defines is dropped (code that sets `process.env` itself can still go around it).

For every request the proxy resolves the host once and refuses it if any address is internal
(private, loopback, link-local such as `169.254.169.254`, IP literals in any spelling, `localhost`
names, IPv4-mapped IPv6): the checks are those of `ctx.fetch` (`src/netguard.rs`). It connects to the
address it checked, not to the name again. Plain HTTP requests are forwarded and HTTPS goes through
`CONNECT`; after the head the proxy only copies bytes (no body is buffered), and it never follows a
redirect: a `3xx` goes back to the client, and the next request comes back through the proxy and is
checked again. What a refusal looks like:

| Status | Meaning |
|---|---|
| 403 | The destination is not allowed, or the name does not resolve (one message for both, as in `ctx.fetch`). |
| 502 | The name lookup or the connection to the checked address failed or timed out (10 s each). |
| 400 | Not a proxy request (origin-form target, `https://` target without `CONNECT`, a bad `CONNECT` target). |
| 408 | The request head took more than 10 s. |
| 431 | The request head is larger than 32 KiB or has more than 100 headers. |
| 503 | More than 256 connections are open. |

The body is a short text and the response has `X-Vitral-Egress: refused`. For plain `http` the code
reaches the program as an ordinary response. For `https` (and for `fetch`, which tunnels everything)
the client only sees that the tunnel failed, for example `fetch failed`. A connection with no traffic
for 60 s is closed, and so is a request head that takes more than 10 s. Bodies, headers and credentials are
never logged; the destination host is logged only with `VITRAL_NODE_EGRESS_DEBUG`.

**Node versions.** Guarded mode needs a Node that honors `NODE_USE_ENV_PROXY` for `http` and `https`: 22.21 or newer (the worker checks for the `--use-env-proxy` flag). On an older Node the
variable is ignored and requests would go out directly, so a guarded worker refuses to start there,
with a message that says to upgrade Node or set `VITRAL_NODE_EGRESS=direct`. There is no fallback
agent. The worker imports `node:http` and `node:https` before it clears `process.env` for the first
call, because their global agents read the proxy variables when they are created.

**What it is not.** The proxy is not a sandbox. Node code can open a socket itself, or build an agent
without the proxy, and nothing stops it in `spawn-unsafe`. Through `CONNECT` (needed for TLS) a worker
can also send any `Host` header to any public IP and port, as it could over a raw socket. The address of the proxy and
`VITRAL_NODE_EGRESS` are the hook for the container form, where the network enforces what the proxy
only requests. Outbound requests of Node actions are not rate limited per deployment yet: the
`fetch` rate of `ctx.fetch` is per tenant, and the proxy cannot see the tenant.

Node is not a sandbox. Isolation comes from the operating system or the container, not from a flag
in the worker.
