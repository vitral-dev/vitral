# Architecture and reference

## Overview

- A **query** is a registered read. Clients subscribe over WebSocket and get the full result again,
  with a `commit` number, whenever a write touches what the query read.
- A **mutation** is a write. It runs in a transaction with optimistic concurrency control and is
  retried on conflict.
- A **wait** is `ctx.scheduler.runAt` inside a mutation: a row in the `jobs` table, written in the
  same transaction.
- An **action** calls the network with `ctx.fetch` and writes with `ctx.runMutation`; each step is
  recorded so a retry does not repeat it. (A `"use node"` action also has `ctx.runQuery`,
  `ctx.runAction` and `ctx.auth`, and runs once instead.)
- There are files, text search and vector search (the caller brings the vector; the engine never
  calls a model), indexes and pagination, crons, migrations, import/export, user auth (built-in or
  via OIDC JWTs), per-tenant limits, function logs, scheduled backups and built-in alerts.
- A file that starts with `"use node"` is meant to run its actions in a separate Node.js process
  (experimental, local development only, off unless `VITRAL_NODE` is set): see
  [node-actions.md](node-actions.md).
- The scenes load from `SCENES_DIR` once, at start-up (the default). For development only, an
  engine started with `VITRAL_SCENES_SOURCE=push` takes its code from `POST /admin/deploy` and swaps
  it without a restart; see [operations/admin.md](operations/admin.md#development-deploy).

The scene globals and types are in [scenes/vitral.d.ts](../scenes/vitral.d.ts); the reference scenes
are `scenes/board.ts`, `catalog.ts`, `effects.ts`, `files.ts`, `search.ts` and `vectors.ts`. The
tests in `tests/` are the contract.

## Authentication

Nothing runs without a credential. There are two kinds:

- **Server keys** (`vtk_…`), created with `vitral keys create`. Never send them
  from a browser. `/api/*` answers 403 to a key on a request that looks like a browser's, and the
  WebSocket refuses one over a socket opened with an `Origin`. `/http/*` routes do not check this:
  a valid key there is a server caller wherever it comes from. A key can be scoped to one tenant
  (`--tenant T`); then `ctx.auth.requireMember` only lets it through for that tenant.
- **User JWTs**, configured in `auth.config.json` next to the scenes. Without that file there is no
  user auth, only server keys. They come from an OIDC provider (`providers`, below), or from the
  engine's built-in auth (`native`): email and password, Google, GitHub and Claude, magic link and
  email OTP, TOTP with backup codes, and passkeys, with sessions and refresh tokens. The built-in auth
  is described in [operations/auth-area.md](operations/auth-area.md). Its client is `@vitral-dev/auth`:
  an app with a server should use its HttpOnly cookie proxy, so the refresh token never reaches
  JavaScript ([client/auth/README.md](../client/auth/README.md)).

```json
{ "providers": [ { "issuer": "https://clerk.example.com", "applicationID": "vitral",
                   "jwks": "https://clerk.example.com/.well-known/jwks.json" } ],
  "allowedOrigins": ["https://app.example.com"] }
```

`jwks` is an `https://` URL (`http://` only to localhost), or use `jwksJson` inline. The engine
checks the signature, exact `iss`, `aud` = `applicationID`, and `exp`/`nbf` with 60 s of leeway.
Functions see `{ tokenIdentifier: "<iss>|<sub>", subject, issuer, email, name, … }` from
`ctx.auth.getUserIdentity()`; a server key, job or action sees `null`. `ctx.auth.kind` is `user`,
`server`, `anonymous` (an httpAction without credentials) or `system` (job, cron, migration). More
in [docs/operations/auth-area.md](operations/auth-area.md).

## Tenants and access

`tenantId` is a data partition and an isolation boundary that each app chooses. On its own it is
not access control: the caller writes it. Access is the rule a function applies with `ctx.auth`.
The tenant scopes the optimistic-concurrency lock and conflict check (a commit only compares
against commits of its own tenants), search and vector search, files, function logs,
export/import (`--tenant`), per-tenant limits and metrics, and idempotency keys (tenant +
principal + key).

| Use case | `tenantId` | Access |
|---|---|---|
| Agency | the subaccount | one `members` document per user and subaccount: `access: "member"` |
| B2B SaaS | the team or workspace | `members` with a `role`: `access: { role: ["admin"] }` (or `requireMember(tenantId, { role: ["admin"] })` in the handler) |
| Personal app | the user's `tokenIdentifier` | `access: "self"`: the caller's identity must equal `tenantId` (or the `requireSelf` helper below, inside the handler) |
| Single-tenant or internal tool | one fixed value (`"main"`), a constant in the scene, not an argument | any valid credential (a user of the issuer, or a server key); if the issuer lets anyone sign up, use `members` with that value |

Trade-offs: the commit lock and conflict check are per tenant, so one value shared by everybody
puts all writes in a single partition and raises conflicts and retries under write load; a tenant
per user scales better. An agency-wide admin still needs one `members` document per subaccount.
`vitral keys create NAME --tenant T` only accepts `A-Z a-z 0-9 - _ .` (1–64), so a `tokenIdentifier`
does not fit: in a personal app only the whole-project key can bypass the user check. The per-tenant
meter is capped too: a `tenantId` longer than 64 bytes, and any tenant that arrives once
`VITRAL_TENANT_METER_MAX` (10 000) is full, share the `(otros)` counters, with one rate bucket and
one `/metrics` row (see [limits](operations/limits.md)). A `tokenIdentifier` (`<iss>|<sub>`)
easily exceeds 64 bytes, so in a personal app with `limits.json` those users throttle each other
and cannot be told apart in the metrics.

Personal app: `access: "self"` lets through the whole-project key or a user whose `tokenIdentifier`
equals `tenantId`. If a scene needs the same check inside a handler (or under `custom`), copy this
helper into it (it is not engine API). It lets through the whole-project key or a key for that
tenant, like `requireMember`. It is exercised by
`tests/fixtures/personal/app.ts` and `tests/it/personal_app.rs`.

```ts
// vitral:access-helper — in a personal app the tenantId is the caller's tokenIdentifier
async function requireSelf(ctx, tenantId) {
  const key = ctx.auth.serverKey();
  if (key !== null) {
    if (key.tenantId === null || key.tenantId === tenantId) return;
    throw new Error("no access to this tenant");
  }
  const me = await ctx.auth.getUserIdentity();
  if (me === null || me.tokenIdentifier !== tenantId) throw new Error("no access to this tenant");
}
```

### Access lint

`src/access_lint.rs` flags every public `query`, `mutation`, `action` and `httpAction` whose definition has no
`access` key, and, only in a function declared
`access: { custom: … }`, a `tenantId` in the inline `args` with no `requireMember` (or access helper
from the same file). It runs in `cargo test` (`tests/it/access_lint.rs`, over `scenes/`,
`templates/scenes-repo/scenes/` and `templates/dev/scenes/`) and prints a warning to stderr when
`vitral` starts; the warning never stops it from starting. `tests/it/access_repo.rs` checks that the
lint flags exactly what the engine rejects under `VITRAL_ACCESS=enforce`.

- A `custom` function that is meant to have no `requireMember` carries
  `// vitral:public — reason` right before the definition or inside it. A marker without a reason
  is itself a finding. It is only a comment: the runtime does not change, and it does not replace
  `access`.
- A helper that checks access without calling `requireMember` (like `requireSelf`) carries
  `// vitral:access-helper — reason` right before it.
- `internalQuery/Mutation/Action` are ignored.
- It is a text heuristic. It does not see a definition that is not at file top level (inside a
  block, loop or function), a definition object that is not a literal or has a spread (not
  flagged), a computed `access` (its shape is checked at load), `args` that come from a variable or
  a spread (it does read `args: { … }` and `args: v.object({ … })`), a helper in another file, a
  method or a `const f = () => …`, or an `export default query(…)` with the marker above; it counts a
  conditional or late `requireMember`. Passing
  it does not prove the access rule is right: keep a test like `tests/it/scene_access.rs`.

## Clients

The TypeScript client lives in `client/` (package `@vitral-dev/client`, MIT, private, not published).
Inside this repo it is consumed from source; `scripts/sdk/pack.sh` builds it, with
`@vitral-dev/auth`, `@vitral-dev/orgs` and `@vitral-dev/auth-ui`, into tarballs (see
[`scripts/sdk/README.md`](../scripts/sdk/README.md)):

| import | what |
|---|---|
| `client/vitral.ts` | `VitralClient` (browser, WebSocket), `makeApi`, `PaginatedQuery` |
| `client/react.tsx` | `VitralProvider`, `useQuery`, `useMutation`, `usePaginatedQuery`, `useVitralAuth`, `<Authenticated>`, `<Unauthenticated>`, `<AuthLoading>` |
| `client/http.ts` | `VitralHttpClient` and `VitralHttpError` (server side only) |

```tsx
import { VitralClient, makeApi } from "./client/vitral";
import { VitralProvider, useQuery, useMutation } from "./client/react";
import type { Api } from "./generated/api"; // from `vitral codegen`

const client = new VitralClient("wss://api.example.com/");
client.setAuth(async ({ forceRefresh } = { forceRefresh: false }) => getJwtFromYourProvider(forceRefresh));
const api = makeApi<Api>();

function Tasks({ tenantId }: { tenantId: string }) {
  const tasks = useQuery(api.listTasks, { tenantId });          // undefined while loading
  const addTask = useMutation(api.addTask).withOptimisticUpdate((store, args) => {
    const current = store.getQuery(api.listTasks, { tenantId: args.tenantId });
    if (Array.isArray(current)) store.setQuery(api.listTasks, { tenantId: args.tenantId }, [...current, { title: args.title }]);
  });
  // ...
}
// <VitralProvider client={client}><Tasks tenantId="t1" /></VitralProvider>
```

- `makeApi<Api>()` keeps the argument and result types that `vitral codegen` writes in `api.d.ts`
  (`useQuery(api.listTasks, { tenantId: 1 })` is a type error); a name whose type is not a
  `FunctionRef` (for example `unknown`) takes any arguments and returns `any`. The type-level test
  is `client/api-types.check.ts`: `cd client && npx -p typescript tsc -p tsconfig.types.json`.
- With the built-in auth, `auth.attach(client)` from `@vitral-dev/auth` calls `setAuth` for you: see its
  [setup](../client/auth/README.md#setup), which starts with the HttpOnly cookie proxy for apps with a server.
- `client.setAuth(fetchToken)` re-authenticates on every reconnect and before the JWT expires
  (`forceRefresh: true`); `client.clearAuth()` signs out. Changing the identity re-subscribes
  everything. If the token expires anyway (a `token expired` frame: a throttled background tab,
  a laptop that slept), the engine has already dropped every subscription of the connection: the
  client asks for a new token (`forceRefresh: true`) once and re-subscribes everything. A
  subscription's `onError` does not see that frame; a mutation that got it was not run and is
  rejected with `token expired`.
- `fetchToken` returning `null` means "no session": the client sends `token: null` and the socket
  is signed out. A `fetchToken` that throws means "could not get a token" (a network blip while
  refreshing): nothing is sent, the auth state does not change (the previous token keeps working
  until its `exp`, and while refreshing the subscriptions stay live on it), `client.onAuthError`
  gets `could not get the token: <message>` (`TOKEN_FETCH_FAILED`), and the call is retried
  after 0.5 s, doubling up to 30 s, until it returns or `setAuth` is called again.
- Without a credential the client does not reconnect in a loop. When the engine closes the socket
  with 1008 `not authenticated` (no successful `authenticate` in time) and there is no `fetchToken`,
  or the connection's `fetchToken` returned `null`, the client opens no new socket: subscriptions
  wait, and a new mutation is rejected with `not authenticated` without opening one. It connects,
  authenticates and subscribes again on `setAuth(fetchToken)`, or as soon as the same `fetchToken`
  returns a token (asked again with no socket, 0.5 s doubling to 30 s, while something is
  subscribed or queued). With a credential that was only late (a slow or throwing `fetchToken`),
  and after any other close, it reconnects with the usual backoff.
- `new VitralClient(url, { queueWhileDisconnected: true, maxQueued, queueTimeoutMs })` (off by
  default) queues a mutation requested while the socket is down or while authentication is still
  pending, including a slow `fetchToken`. `maxQueued` (default 100) and `queueTimeoutMs` (default
  30 s) apply there too. Queued calls go out in queue order and resolve the original promise. A
  queued optimistic layer stays visible until the mutation is sent and its commit arrives, the
  timeout fires, or the call is rejected. With the option on, each call gets an `idempotencyKey`
  (`randomUUID`, or 128-bit hex from `getRandomValues` when that is missing; if neither exists
  the call sends no key and is not resent) or the caller passes `opts.idempotencyKey`. If that
  server's `authenticated` ack included `idempotency: true`, a sent mutation that gets no answer
  is resent with the same key, up to 3 times, as long as the session did not change; resends go
  out ahead of calls that were never sent, in the original order. Otherwise it is rejected with
  `VitralMutationError` (`code: "disconnected"`, `maybeApplied: true`); `useMutation` callers can
  check `maybeApplied`. An older server ignores the key, so the flag is what stops a resend from
  applying twice. A resend that is still queued when `queueTimeoutMs` fires is rejected the same
  way (`disconnected`, `maybeApplied: true`) and its optimistic layer is removed. Queue full,
  timeout of a call that was never sent, and a session change of a call that was never sent
  reject with `maybeApplied: false` (`queue_full`, `queue_timeout`, `session_changed`). Without the option,
  a disconnect is still a plain `Error("disconnected")` and nothing is retried.
- `useQuery(ref, args | "skip")` is `undefined` while loading. When the query fails (access
  denied, the handler threw, invalid arguments, a tenant limit), it throws a `VitralQueryError`
  (`message`, `fn`) during render, to the nearest React error boundary, as `useQuery`
  does; before, it stayed `undefined` forever, the same as loading. Wrap screens in an error
  boundary (a reset remounts the component and subscribes again). A later result of the same
  query clears the error. Session errors (`NOT_LOGGED_IN`, `not authenticated`, `token expired`,
  `invalid token`, `invalid key`; `isSessionError`) are not thrown: `useVitralAuth` and
  `client.onAuthError` report them, and the query is subscribed again when the credential
  changes. Queries that need a user go under `<Authenticated>` or get `"skip"`.
  `usePaginatedQuery(ref, args, { initialNumItems })` returns
  `{ results, status, loadMore, isLoading }` for a function that takes `paginationOpts` and returns
  `.paginate()`'s `{ page, isDone, continueCursor }`. It fails the same way: a page that fails (the
  first one or one from `loadMore`) throws a `VitralQueryError` during render instead of staying in
  `LoadingFirstPage` or `LoadingMore` forever, and session errors are not thrown.
  `PaginatedQuery` takes the page errors as an optional last argument, `onError(message)`.
- An optimistic layer is removed when the mutation fails or when the queries it touched bring a
  commit ≥ the mutation's.
- The client drops any result whose commit is ≤ the last one applied to that subscription. On
  reconnect it subscribes again and gets the current snapshot (there is no diff replay).
- `client.uploadFile(fileId, token, body)` uploads a reserved file (see
  [docs/operations/files.md](operations/files.md)).

From a server, use `new VitralHttpClient(url, { apiKey })` with `query(path, args)` and
`mutation(path, args, { idempotencyKey })`; errors throw `VitralHttpError` (`statusCode`,
`message`, `errorData`). The key is optional and is sent only on a mutation. `action(path, args)`
calls `POST /api/action` and returns the handler's value; it sends no key and a failed call is not
retried by the client.

### WebSocket protocol

`GET /` upgrades to a WebSocket on the same port. A browser `Origin` outside `allowedOrigins` is
refused (403). Messages are JSON:

| client → server | server → client |
|---|---|
| `{"type":"authenticate","id","token"}` (`token: null` signs out) | `{"type":"authenticated","id","identity","idempotency":true}` |
| `{"type":"subscribe","id","fn","args"}` | `{"type":"result","id","commit","result"}` (again after every relevant commit) |
| `{"type":"unsubscribe","id"}` | — |
| `{"type":"mutation","id","fn","args","idempotencyKey"?}` | `{"type":"mutation_ok","id","commit","result"}` (plus `replayed: true` and `logLines: []` when the key is replayed; plus `logLines` if enabled) |
| | `{"type":"error","id","message"}` (plus `code`, `limit`, `tenantId`, `max`, `retryAfterMs` for [tenant limits](operations/limits.md)) |

Authenticate first: until then `subscribe` and `mutation` get `not authenticated`. A connection that
has not had an `authenticate` succeed within `VITRAL_WS_AUTH_TIMEOUT_SECS` (10 s) of opening is
closed with code 1008 (`not authenticated`); once one succeeds, signing out with `token: null` does
not start that clock again. A message or frame over 1 MiB (the HTTP body limit) closes the socket
without being read. `unsubscribe` is
accepted at any time and gets no reply. Any other `type` gets `unknown message`, and a message
that is not JSON gets `invalid json`. Every `authenticate` (change, sign-out or failure) and an
expired token drop all of the connection's subscriptions. Subscription ids are per connection.
Per-connection caps: 10 `authenticate` per minute, `VITRAL_WS_MAX_SUBSCRIPTIONS` subscriptions and
`VITRAL_WS_MAX_INFLIGHT` mutations in flight. The connection is closed with code 1008
(`queue full`) when more than `VITRAL_WS_MAX_QUEUE` outgoing messages are waiting. A send that does
not finish within 10 s also drops the socket, without a close frame. A socket authenticated with a
server key re-checks for revocation on the first message after `vitral keys revoke` (or after
`VITRAL_WS_KEY_RECHECK_SECS`).

## HTTP API

Same port as the WebSocket. For backends calling the engine.

```bash
curl -s https://api.example.com/api/query \
  -H "Authorization: Bearer $VITRAL_KEY" -H "Content-Type: application/json" \
  -d '{"path":"listTasks","args":{"tenantId":"t1"},"format":"json"}'
```

- `POST /api/query` and `POST /api/mutation`. Body `{"path","args","format":"json"}` (`args`
  defaults to `{}`, `format` to `json`); at most 1 MiB. A mutation may also send `idempotencyKey`
  (1–128 of `[A-Za-z0-9_.:-]`; a bad value is 400 `invalid idempotencyKey`). Header
  `Authorization: Bearer <key or JWT>` (only Bearer). Internal functions (`internalQuery`,
  `internalMutation`, `internalAction`) are not callable.
- Success: `{"status":"success","value":…,"commit":…,"logLines":[]}`. A replay adds
  `"replayed": true` and `logLines` is empty. The same key with a different call is 400
  `idempotencyKey already used with a different call`. See
  [docs/operations/idempotency.md](operations/idempotency.md).
- Error: `{"status":"error","errorMessage":"…","logLines":[]}` (plus `errorData` on a 429).

| status | when |
|---|---|
| 400 | bad JSON, missing `path`, `args` not an object, a `format` other than `json` (`format must be json`), invalid arguments or a function error |
| 401 | missing, invalid or revoked key (`invalid key`; `key or token is required` when user auth is on and there is no Bearer), invalid JWT (`invalid token`) |
| 403 | a browser request (`Origin`, `Sec-Fetch-Mode: cors`/`navigate`, or `Sec-Fetch-Site` other than `none`) that is not a JWT from an `allowedOrigins` origin; also any `OPTIONS` from another origin; a server key (`vtk_`) from a browser is always 403 |
| 404 | function not registered (an internal function included), or an unknown `/api/…` path |
| 405 | a method other than `POST` |
| 413 | body over 1 MiB |
| 429 | a [tenant limit](operations/limits.md), with `Retry-After` |
| 500 | `internal error` (the cause is never shown) |
| 503 | `/api/action` only: `server busy`, or a runtime this engine does not have (`node_runtime_unavailable`) |

The credential is checked before the body is read. CORS depends on the origin, not on the
credential: every response to a request whose `Origin` is in `allowedOrigins` carries
`Access-Control-Allow-Origin` with that exact origin, including 400, 401 and 403 (a server key from
that origin is still 403). An `OPTIONS` preflight from that origin answers 204. Requests without an
allowed `Origin` get no CORS headers.

`POST /api/action` runs a public `action` synchronously and answers with its value, as
`{"status":"success","value":…,"logLines":[]}` (no `commit`: an action is not a transaction, and
`idempotencyKey` is not read). It takes the same body and credential as the other two routes and
checks, in this order: the key or JWT, the tenant's action rate, that the function exists, is public
and is an action (404 `function not registered: …` otherwise, 400 `it is not an action`), its
arguments (400), that it declares `access` (400 `access not declared`, in `warn` too: an action
reaches outside the engine, and none that no client could call before becomes callable by upgrading),
and its `access` gate (400, the same texts as for a mutation). Then the handler runs as its caller,
with the same 30 s cap as an `httpAction`, nothing stored (no job, no durable steps, no retries), and
its value is checked against `returns`. A handler error is 400, like a mutation's. Errors that are
the engine's: 503 `server busy` when no isolate (or Node worker) is free, 503 with
`node_runtime_unavailable` for a `"use node"` action on an engine started without Node (see
[node-actions.md](node-actions.md)), and 429 on a tenant limit. Client calls are capped in flight so
jobs and crons keep isolates and workers: by default half of the action isolates (and of the Node
workers), and a quarter of that per tenant; a call over a cap is `server busy` at once
(`VITRAL_ACTION_CLIENT_CONCURRENCY`, `VITRAL_ACTION_CLIENT_NODE_CONCURRENCY`,
`VITRAL_ACTION_TENANT_CONCURRENCY`).

The same function can also run as a job: `ctx.scheduler.runAt` with an `idempotencyKey` inserts it in
the mutation's transaction, so if that mutation fails the job does not exist, and a worker repeats no
step already done. A job and a client call go through one dispatcher (`actions::dispatch`), which picks
the runtime of the function: strict isolates, or a Node worker for a `"use node"` action. A `"use web"`
action is not supported yet and fails with a clear error.

### HTTP actions

`httpAction({ path | pathPrefix, method, handler })` serves routes under `/http/*` on the same port
(for webhooks). The handler gets the action ctx and `req` (`method`, `path` without `/http`, `url`,
`query`, `headers`, `text()`, `json()`) and returns `{ status, headers, body }` (an object body is
sent as JSON). There are no durable steps or retries. Credentials:

- A Bearer `vtk_` key that is valid arrives as a server caller; one that is not is 401
  `invalid key`. These routes do not look at `Origin` or `Sec-Fetch-*`.
- Any other Bearer token, when user auth is on (`auth.config.json`), must be a valid JWT (it arrives
  as `ctx.auth`) or the request is 401 `invalid token`. With user auth off, that token is ignored
  and the request is anonymous.
- No Bearer token means a public route (`ctx.auth.kind === "anonymous"`; the handler checks webhook
  signatures with `ctx.crypto.hmacSha256(secret, text)` and `ctx.crypto.timingSafeEqual(a, b)`,
  which every function class has; the global `crypto` stays banned).

404 if no route matches, 405 if it exists with another method, 413 over 1 MiB, 429 past
`VITRAL_HTTP_ROUTE_CONCURRENCY` concurrent runs per route or on a
[tenant limit](operations/limits.md), 500 without details if the handler fails, 503
`server busy` when no isolate is free. Runs are capped at 30 s.

### Outbound requests

Every request that user code sends (today `ctx.fetch`) goes through one Rust module,
`src/outbound.rs`, with the address rules in `src/netguard.rs`. Nothing is enforced in JavaScript.
On every hop, including each redirect that is followed:

- Only `http` and `https`. `user:pass@` in the URL is a per-caller option: `ctx.fetch` turns it into an
  `Authorization: Basic` header on the first hop (as it always did) and strips it from the URL; the
  default is to refuse it, and a `Location` that carries it is always refused.
- The host is resolved once and the connection is pinned to the address that was checked, so a DNS
  change between the check and the connect has no effect. If any resolved address is blocked, the
  request is refused. IP literals in any spelling the URL parser normalises (`127.1`, `0x7f.1`,
  `2130706433`, `http://0/`, a trailing dot, bracketed or IPv4-mapped IPv6) are checked as addresses.
  `localhost` and `*.localhost` are refused by name, without asking the resolver. A name that does
  not resolve and a name that resolves to a blocked address get the same message. The client's own
  resolver always fails, so a lookup the pin did not cover can never reach the system resolver.
- Blocked: loopback, private, link-local (including 169.254.169.254), CGNAT, multicast, reserved and
  broadcast IPv4; `0.0.0.0/8`; the IETF and documentation blocks (`192.0.0.0/24`, `192.0.2.0/24`,
  `198.51.100.0/24`, `203.0.113.0/24`, `198.18.0.0/15`, `192.88.99.0/24`); in IPv6 loopback, unspecified,
  unique-local, link-local, site-local, multicast, `100::/64`, `2001::/23` (Teredo, benchmarking, ORCHID),
  `2001:db8::/32`, `3fff::/20`, `5f00::/16`, and IPv4 addresses embedded through IPv4-mapped, compatible,
  NAT64 and 6to4 forms (checked as IPv4). The test and development switch
  `netguard::allow_loopback` lets through loopback only.
- No proxies (the environment's `*_PROXY` variables are ignored), no cookies, no automatic redirects,
  HTTP/1 only, one connection per request.
- `Host` always comes from the URL; `CONNECT`, `TRACE` and `TRACK` are refused in any letter case.
  Headers the caller sets that frame or manage the connection (`Content-Length`, `Transfer-Encoding`,
  `Connection`, `Upgrade`, `TE`, `Keep-Alive`, `Expect`, `Trailer`, `Proxy-*`) are dropped.

Redirects are `follow`, `manual` or `error`. `ctx.fetch` uses `manual`: a 3xx is returned to the
action as it is. When following, `303` becomes a bodiless `GET` (a `HEAD` stays `HEAD`), `301`/`302`
turn a `POST` into a `GET`, `307`/`308` repeat the request, a relative `Location` is resolved against
the current URL, and a missing or invalid `Location` is an error. On a hop to another origin
`Authorization`, `Cookie`, `Cookie2`, `Proxy-Authorization`, `X-Api-Key` and `X-Auth-Token` are
dropped. At most 20 redirects.

Limits: 30 s for the whole request, all hops and the body read included; 10 s to connect; a
response body of at most 1 MiB, enforced from `Content-Length` and again while streaming; a request
body of at most 10 MiB; response headers of at most 64 KiB (hyper also bounds the header parse
itself, to 100 headers). Errors are short and do not include the addresses a name resolved to.
Clients are cached per (host, checked address), at most 256.

Not covered: a deployment that must send traffic through an egress proxy (the guard pins the
address, which a proxy would resolve itself), and any destination filtering by port.

`"use node"` workers use the real `fetch`, `http` and `https`, not `ctx.fetch`. With
`VITRAL_NODE_EGRESS=guarded` (the default) the engine runs a small forward proxy on a loopback port
(`src/node/egress.rs`) and starts each worker with `HTTP_PROXY`/`HTTPS_PROXY` pointing at it. The proxy
runs the same `netguard::check` on every destination and connects to the checked address. That is
advisory: a raw socket or a custom agent goes around it. See [node-actions.md](node-actions.md#outbound-network).

### Web-APIs action runtime (in progress, not yet exposed)

Actions that run npm SDKs (Stripe, OpenAI, Resend, Cloudflare) need the standard web APIs, which the
deterministic isolates above do not have. `src/webrt.rs` is a second kind of isolate for them. It is
built and tested as a self-contained module and is **not reachable from a deployment yet**: nothing
deploys, schedules or routes to it, and it has no `fetch`. A guarded `fetch` (on `src/outbound.rs`) and the
wiring into deploy and the HTTP/WebSocket action path come in later changes.

- **APIs.** `deno_core` plus `deno_webidl`, `deno_web` and `deno_crypto`: `URL`, `URLSearchParams`,
  `TextEncoder`/`TextDecoder`, streams, `Blob`, events, `AbortController`, timers, `atob`/`btoa`,
  `structuredClone`, `performance`, `crypto.subtle`, `getRandomValues`, `randomUUID`, and a `console`.
  There is no `Deno` namespace, no `node:` built-ins, no file system, sockets, subprocess or FFI; a test
  pins the full list of registered ops, so a dependency upgrade cannot add one unnoticed.
- **Not deterministic.** `Date` and `Math.random` are real. `FinalizationRegistry`, `WeakRef` and the
  async `WebAssembly` entry points are removed, because their callbacks run when V8 decides, outside any
  call. `process` has only a frozen `env`.
- **One artifact per isolate.** An isolate evaluates one bundled ES module once and stays warm for that
  (artifact hash, env version); module-level state therefore persists across calls, and both changing
  creates a new runtime. This is accepted for this tier.
- **Calls.** An export is called with one JSON argument and returns JSON, both capped at 1 MiB like the
  action API. The promise is awaited while timers and async ops run, under a wall-clock deadline
  (a watchdog terminates a runaway script) and a 128 MiB heap cap. `console.*` lines are captured with
  the same caps as the strict tier (256 lines, 4 KiB a line, 64 KiB a call).
- **Nothing outlives a call.** When a call ends, however it ends, every timer (`AbortSignal.timeout`
  included) is cleared, resources opened during it are closed, microtasks are drained and the event loop
  is polled; if anything is still pending, or the call timed out or hit the heap cap, the isolate is marked
  not reusable and its owner discards it. The cleanup runs under the same deadline: the watchdog keeps
  terminating script after the deadline until the call is over, and each cleanup round checks the
  deadline and the heap cap before running anything.
- **Bounded WebCrypto.** Key derivation and key generation run on a blocking thread pool where they cannot
  be cancelled, so the parameters that set their cost are capped before `deno_crypto` sees them: PBKDF2
  iterations (100,000), RSA modulus size (4096 bits), derived and generated MAC key length (4096 bits),
  XOF digest output (1 Mbit). Argon2 is not available. `deriveBits` and `deriveKey` output is capped at
  4096 bits, which is below what HKDF-SHA-512 allows (130,560 bits).
- **Crypto internals and threads.** `deno_crypto` keeps the brand symbols of its keys in per-thread state, so
  at most one web runtime may be alive per OS thread: creating a second one on a thread fails with an error
  (the old runtime of an isolate is dropped before its replacement is created). The bootstrap registers the
  isolate's symbols before any user code runs and deletes the internal static methods of `Crypto`,
  `SubtleCrypto` and `CryptoKey` (`importSync`, `exportNodeMaterial`, `fromCloneData`, ...), so
  `structuredClone` of a `CryptoKey` does not produce a key.

### Other endpoints

| route | what |
|---|---|
| `GET /health` | 200 `ok` when the database responds; 503 `no database` when it does not, 503 `shutting down` while shutting down |
| `POST /files/{fileId}`, `GET /files/{id}` | file upload with a reservation token / signed download ([files.md](operations/files.md)) |
| `GET /metrics`, `POST /metrics` | metrics snapshot / reset; only with `VITRAL_METRICS_TOKEN` ([alerts.md](operations/alerts.md)) |
| `/admin/env`, `/admin/env/{name}`, `/admin/logs` | admin API; only with `VITRAL_ADMIN_TOKEN` ([env.md](operations/env.md), [logs.md](operations/logs.md)) |

## Choosing an embedding model

The engine does not generate embeddings: the caller brings the vector. Vitral stores it and searches
it with its HNSW index (cosine distance). The model only decides the dimension that the
`vectorIndex` declares. Some examples:

| Model | Dimensions |
|---|---|
| OpenAI `text-embedding-3-small` | 1536 |
| SentenceTransformers `all-mpnet-base-v2` | 768 |
| `bge-m3` | 1024 |
| `gte-Qwen2-1.5B-instruct` | 1536 |
| `gte-Qwen2-7B-instruct` | 3584, above the engine's maximum: it does not fit without reducing the dimension |

`vectorIndex` accepts 1 to 2000 dimensions, and today every `vectorIndex` in a deployment must share
the same dimension (otherwise the engine does not start). Changing models means changing the
declared dimension and regenerating the existing vectors, because one model's vectors do not work
with another.
