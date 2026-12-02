# Per-tenant limits

Each tenant (sub-account) has caps so a noisy one cannot take service away from the others. They are
**on by default**, with generous values for a normal agency, and can be changed per tenant without a
restart. Limits are counted **per process**: with N replicas, each one counts on its own.

The tenant of a call is the tenant of a scoped server key (`vitral keys create NAME --tenant T`) or,
otherwise, `args.tenantId` (in an httpAction, `?tenantId=`). It is the same tenant used for
metering (`/metrics` → `tenants`). Calls without a tenant all go to `(no tenant)` and share one
cap. A `tenantId` longer than 64 bytes, and tenants beyond the meter cap
(`VITRAL_TENANT_METER_MAX`, 10 000), share the `(otros)` counters (their limits are still looked
up by their real id).

## Caps and defaults

| key in `limits.json` | default | what it limits | when exceeded |
|---|---|---|---|
| `queriesPerSec` / `queriesBurst` | 100/s, burst 200 | queries and new subscriptions | `TooManyRequests` |
| `mutationsPerSec` / `mutationsBurst` | 50/s, burst 100 | client mutations and `ctx.runMutation` from actions (charged to the tenant of its arguments). Scheduled mutation jobs and crons do not use it. | `TooManyRequests`; in an action job the step waits up to 10 s |
| `actionsPerSec` / `actionsBurst` | 20/s, burst 40 | httpActions | `TooManyRequests` (429) |
| `jobsPerSec` / `jobsBurst` | 20/s, burst 100 | jobs scheduled with `ctx.scheduler`, charged to the tenant of the job's arguments | `TooManyRequests`; the whole mutation fails and writes nothing |
| `fetchPerSec` / `fetchBurst` | 20/s, burst 40 | outgoing `fetch` from actions | in jobs it **waits** up to 10 s and then fails; in httpActions it fails at once |
| `subscriptions` | 1000 | live subscriptions at once | `TooManyConcurrent` |
| `connections` | 500 | WebSockets that touched the tenant | `TooManyConcurrent` |
| `jobsQueued` | 10 000 | jobs in the queue (pending and running) | `QueueFull` |
| `documentBytes` | 1 MiB | JSON size of a document on insert or patch | caller error (`document too large: …`), not 429 |
| `storageBytes` | 10 GiB | the tenant's documents + files | `StorageFull` on insert, on `ctx.storage.reserve` and on a patch that grows the document |

A `*PerSec` of `0` turns that rate off, and `0` in a count key (`subscriptions`, `connections`,
`jobsQueued`, `documentBytes`, `storageBytes`) means no cap. A `*Burst` must be ≥ 1 while its rate
is on. Rates are token buckets: the burst is what can be spent at once and the rate is how much
refills per second. Rejecting is cheap: one lock per tenant and some in-memory arithmetic, without
touching the database or an isolate. An httpAction is rejected before its body is read (after the
per-route concurrency check and the credential check).

A connection takes a slot in a tenant's `connections` cap the first time it sends a `subscribe` or
`mutation` for that tenant, and keeps it until the socket closes. `documentBytes` and
`storageBytes` use the document's `tenantId`. Storage is measured with `pg_column_size` of the
documents plus the files' `byte_size`, and only when some `storageBytes` is above 0.

A `jobs`, `jobsQueued` or `storageBytes` limit hit inside a mutation fails it **entirely**, even if
the scene catches the error: nothing is committed. (A `documentBytes` error is an ordinary error the
scene can catch.) If the mutation belongs to a job, the job does not count a failed attempt: it goes
back to the queue for later (`retryAfterMs`, clamped between 1 s and 5 min). In an action job, a
limit on `fetch` or `runMutation` reaches the handler as an error; if it is not caught, the attempt
counts. Scheduling more than `jobsBurst` jobs for one tenant in a single mutation always fails.

`jobsQueued` and `storageBytes` are **soft caps**: they are counted in the database in the background
(the queue every `VITRAL_LIMITS_QUEUE_SECS`, 10 s; storage every `VITRAL_LIMITS_STORAGE_SECS`,
3600 s, because it scans the documents table), so a tenant can go a little over before the count
catches up.

## Outgoing `fetch` (`ctx.fetch`)

Besides the per-tenant rate above, every outgoing request has fixed limits, enforced in the engine
(they are not in `limits.json`):

| what | limit | when exceeded |
|---|---|---|
| whole request (every hop and reading the body) | 30 s | `fetch: timed out` |
| establishing a connection | 10 s | `fetch: could not connect` |
| response body | 1 MiB | the call returns `bodyTooLarge: true` with the status and headers and an empty body |
| response headers (names and values together) | 64 KiB | `fetch: response headers too large` |
| request body | 10 MiB | `fetch: request body exceeds the limit of … bytes`, before connecting |

A request is refused, before anything is sent, when:

- the URL is not `http` or `https`;
- the destination is an internal address: loopback, private, link-local (including the cloud
  metadata address 169.254.169.254), CGNAT and the other special-purpose ranges, in any spelling of
  the address, and `localhost` / `*.localhost`. The host is resolved once and the connection goes to
  the address that was checked. A name that does not resolve and a name that resolves to an internal
  address give the same error (`fetch: could not resolve the host or it is not allowed`);
- the method is `CONNECT`, `TRACE` or `TRACK` (any letter case).

Two behaviours to know about:

- **`Host` is ignored.** The `Host` header always comes from the URL; a `Host` set in `headers` is
  dropped. (Other headers that frame the request or manage the connection are dropped too:
  `Content-Length`, `Transfer-Encoding`, `Connection`, `Upgrade`, `TE`, `Keep-Alive`, `Expect`,
  `Trailer` and `Proxy-*`. The engine sets the correct ones.)
- **Credentials in the URL** (`https://user:token@api.example.com/`) are sent as an
  `Authorization: Basic` header and removed from the URL, as before. If the call already sets
  `Authorization`, that one is used. Redirects are not followed by `ctx.fetch`, so a `Location` is
  returned to the action as is.

## Changing caps

`limits.json` next to the scenes (or the path in `VITRAL_LIMITS_FILE`):

```json
{
  "enabled": true,
  "default": { "mutationsPerSec": 30 },
  "tenants": {
    "big-agency": { "mutationsPerSec": 200, "mutationsBurst": 400, "storageBytes": 0 },
    "demo": { "subscriptions": 50, "connections": 20 }
  }
}
```

A tenant inherits from `default` whatever it does not set, and `default` inherits from the table
above. An unknown key or an invalid value (for example `default.mutationsBurst must be ≥ 1`)
prevents the engine from starting, even with limits turned off. If the file changes while the engine
runs, it is re-read on the next queue refresh (`VITRAL_LIMITS_QUEUE_SECS`, 10 s) and the log says
`limits: <path> reloaded`; if the new file is invalid, the engine keeps the previous one and logs
`limits: <error>; keeping the previous limits`. Deleting the file goes back to the defaults.

`VITRAL_LIMITS=off` (also `0`, `false` or `no`, case-insensitive) or `"enabled": false` turns every
cap off.

## What the client sees

WebSocket, in the reply to the call:

```json
{ "type": "error", "id": "m2", "message": "tenant limit: mutations per second (50); retry in 120 ms",
  "code": "TooManyRequests", "limit": "mutations", "tenantId": "t1", "max": 50.0, "retryAfterMs": 120 }
```

HTTP (`/api/query`, `/api/mutation` and httpActions): `429 Too Many Requests` with `Retry-After` in
seconds (at least 1) and the usual error body, with the same data in `errorData`:

```json
{ "status": "error", "errorMessage": "tenant limit: …",
  "errorData": { "code": "TooManyRequests", "limit": "mutations", "tenantId": "t1", "max": 50.0, "retryAfterMs": 120 },
  "logLines": [] }
```

The `limit` values are `queries`, `mutations`, `actions`, `jobs`, `fetch`, `subscriptions`,
`connections`, `jobs_queued` and `storage_bytes`. For the non-rate limits `retryAfterMs` is fixed:
1000 for `TooManyConcurrent`, 5000 for `QueueFull` and 3 600 000 for `StorageFull`. A client should
wait `retryAfterMs` (or `Retry-After`) before retrying.

In an httpAction, only the `actionsPerSec` check produces this JSON 429. A `fetch` or `runMutation`
limit inside the handler is thrown into it; if the handler does not catch it, the response is
`500 internal error`. The per-route concurrency cap (`VITRAL_HTTP_ROUTE_CONCURRENCY`) answers a
plain-text 429 `too many requests` without `Retry-After`.

## Metrics and alert

- `/metrics` → `limits`: whether limits are on, the default caps and how many tenants have an
  override.
- `/metrics` → `tenants.top.<tenant>.quota` (the 20 tenants with the most time): `limited`
  (rejections by `limit`), live subscriptions and connections, queued jobs and bytes.
- `counters.limit_rejected` and `counters.limit_waited` (each time a `fetch` or `runMutation` step
  in a job slept waiting for a token).
- Alert `tenant_limited` (warning, watches every tenant, not just the top 20): a tenant is rejected
  for 60 s in a row; it resolves after 10 min without rejections. See [alerts](alerts.md).
- In the log, one line per tenant, counter and minute:
  `limit: tenant "x" exceeded mutations per second (50); rejecting (warning once per minute)`.

## Cost

The test `tests/noisy_tenant.rs` runs a noisy tenant mutating against quiet tenants:
with the caps, the noisy one stays around the configured rate and the quiet ones get no errors.
