# Configuration

## Environment variables

With the defaults, **only `DATABASE_URL` is required**. Everything else is optional: tuning, or
features that ship turned off (alerts, metrics, scheduled backups, admin API). Numbers are per
process. For most numeric variables, an empty value, `0` or a value that does not parse uses the
default; the exceptions are noted in their row. An invalid backup, limits, alerts or file-bucket
configuration, or a `VITRAL_MASTER_KEY` that is malformed, missing or wrong while `env_vars` has
rows, prevents start-up.

### Basics

| variable | default | what it does |
|---|---|---|
| `DATABASE_URL` | — (required) | The engine's Postgres (`postgres://user:password@host:port/db`). |
| `PORT` | `8787` | HTTP/WS port. `0` picks a random free port. |
| `VITRAL_BIND` | `127.0.0.1` | Address the engine binds. The container image and the Compose files set `0.0.0.0` so the published port is reachable inside the network namespace. |
| `VITRAL_ACCESS` | `warn` | What happens when a public function omits `access`. `warn` logs a warning and still runs it; `enforce` refuses to start. The production Compose file sets `enforce`. See [access.md](operations/access.md#vitral_access). |
| `SCENES_DIR` | `./scenes` | Directory with the scenes (TypeScript), `auth.config.json` (end-user auth) and `limits.json`. |
| `VITRAL_SCENES_SOURCE` | `dir` | Where the scene code comes from. `dir`: the `.ts` files of `SCENES_DIR`, loaded once at start-up. `push` (**development only**): the latest bundle sent with `POST /admin/deploy`, stored in Postgres; it starts with no functions if there is none, and a deploy swaps the code without a restart. `auth.config.json` and `limits.json` still come from `SCENES_DIR` in both modes. Any other value prevents start-up. See [operations/admin.md](operations/admin.md#development-deploy). |
| `FILE_ROOT` | `./data/files` | Where `ctx.storage` files are kept (`incoming/` for uploads in progress). With `VITRAL_FILES_S3_BUCKET` only `incoming/` stays there and the bytes go to the bucket. |
| `VITRAL_SHUTDOWN_SECS` | `10` | On SIGTERM, how long to wait for in-flight calls. `0` closes without waiting. |

### Database (pools and timeouts)

| variable | default | what it does |
|---|---|---|
| `DATABASE_POOL_SIZE` | `8` (1–256) | Connections for mutations and general work. |
| `VITRAL_QUERY_POOL_SIZE` | `8` (1–256) | Separate pool for client queries. |
| `VITRAL_JOB_POOL_SIZE` | `16` (1–256) | Separate pool for the job and cron workers. |
| `VITRAL_FANOUT_POOL_SIZE` | same as `VITRAL_FANOUT_CONCURRENCY` (1–256) | Separate pool for the subscription fan-out. |
| `VITRAL_DB_ACQUIRE_TIMEOUT_MS` | `5000` | How long a task waits for a connection before failing. |
| `VITRAL_STATEMENT_TIMEOUT_MS` | `30000` | `statement_timeout` of the engine's connections. |
| `VITRAL_IDLE_TX_TIMEOUT_MS` | `120000` | `idle_in_transaction_session_timeout` of the engine's connections. |

With the defaults the four pools add up to 48 connections per process, plus 6 for background work
(sequencer, `LISTEN`, log writer, quota counter) and 1 more with `VITRAL_ALERTS=1`: up to 55. With
several replicas, add them all up for Postgres's `max_connections`.

### Isolates (V8)

| variable | default | what it does |
|---|---|---|
| `VITRAL_ISOLATES` | `4` (minimum 2) | Warm isolates for queries and mutations. |
| `VITRAL_ACTION_ISOLATES` | `VITRAL_JOB_WORKERS + VITRAL_CRON_WORKERS` (65) | Isolates for action and httpAction bodies. |
| `VITRAL_FANOUT_ISOLATES` | the fan-out concurrency (16) | Isolates for the subscription fan-out. |
| `VITRAL_MAX_EXTRA_ISOLATES` | `32` | Extra (cold) isolate threads that may exist at once. Beyond that, calls wait or get "server busy" (503). |
| `VITRAL_ISOLATE_WAIT_MS` | `2000` | How long to wait for a warm isolate before opening an extra one. |
| `VITRAL_ISOLATE_QUEUE_MS` | `2500` | Total wait for an isolate when no more extra ones fit. |
| `VITRAL_ISOLATE_HEAP_MB` | `128` | Max heap per isolate. Near the cap the execution is cut ("out of memory") and the isolate is recreated. |
| `VITRAL_WARM_SCENES` | `64` | Warm scenes per isolate (one per tenant, LRU). |

### Jobs and crons

| variable | default | what it does |
|---|---|---|
| `VITRAL_JOB_WORKERS` | `64` | Workers claiming jobs at once. Most of the time they wait on `fetch`, without CPU or a connection. |
| `VITRAL_CRON_WORKERS` | `1` | Workers that only run cron turns. |
| `VITRAL_JOB_MUTATIONS` | `16` | Job mutations at once (a low-priority lane, separate from clients'). |
| `VITRAL_JOB_MIN` | `1` | Floor of job mutations under pressure (high CPU or clients waiting for an isolate). Capped at `VITRAL_JOB_MUTATIONS / 4` (at least 1): with 16, the floor is at most 4. |
| `VITRAL_JOB_CPU_HIGH` | `80` (%) | Above this CPU, or with any client waiting for an isolate, jobs drop to the floor (`VITRAL_JOB_MIN`). |
| `VITRAL_JOB_CPU_LOW` | `60` (%) | Above this CPU (and no clients waiting), jobs use a quarter of the lane (never less than the floor). Below it, the whole lane. |
| `VITRAL_JOB_RETENTION_DAYS` | `7` | `done` and `failed` jobs are deleted after this. |
| `VITRAL_EFFECTS_RETENTION_DAYS` | off | Stored action steps (`effects`, `fetch` responses included, 2xx too) older than this are deleted once their job is no longer `pending` or `running`. Unset or `0`: kept forever, as before. See [docs/operations/effects.md](operations/effects.md). |
| `VITRAL_EFFECTS_REDACT_SECRETS` | off | `1`: the copy of a `fetch` response kept in `effects` has credential fields (`access_token`, `client_secret`…) as `"[redacted]"` and no `set-cookie`. |

### Subscriptions, WebSocket and HTTP

| variable | default | what it does |
|---|---|---|
| `VITRAL_FANOUT_CONCURRENCY` | `16` | Subscription groups the fan-out re-runs at once. Never exceeds `VITRAL_FANOUT_POOL_SIZE`. |
| `VITRAL_WS_MAX_SUBSCRIPTIONS` | `256` | Subscriptions per WS connection. |
| `VITRAL_WS_MAX_INFLIGHT` | `16` | Mutations in flight at once per WS connection. |
| `VITRAL_WS_MAX_QUEUE` | `1024` | Outgoing messages pending per connection. With more than this waiting, the connection is closed (slow client, code 1008). |
| `VITRAL_WS_KEY_RECHECK_SECS` | `30` | How often a WS connection re-checks that its server key is still valid. |
| `VITRAL_WS_AUTH_TIMEOUT_SECS` | `10` | Seconds a new WS connection has to send an `authenticate` that succeeds. Otherwise it is closed with code 1008 (`not authenticated`). |
| `VITRAL_HTTP_ROUTE_CONCURRENCY` | `8` | httpActions at once per route. Beyond that, 429 without running. |

The HTTP API body cap (1 MiB), the WebSocket `authenticate` rate (10 per minute per connection) and
the httpAction timeout (30 s) are fixed.

### Auth client IP

Rate-limit windows, argon2 parameters, and audit retention are constants in the binary
(see [docs/operations/auth-area.md](operations/auth-area.md)). Only the trusted proxy is
configuration. Unset means the TCP peer is the client: a forwarded header is not a key.

| variable | default | what it does |
|---|---|---|
| `VITRAL_TRUSTED_PROXIES` | unset | Comma-separated IPs or CIDRs allowed to name the client. Invalid: no forwarded header is read. |
| `VITRAL_TRUSTED_PROXY_HEADER` | unset | One header name (for example `X-Forwarded-For`). Read only when the TCP peer is in `VITRAL_TRUSTED_PROXIES`. The client is the rightmost address across all lines of that header. |

Both must be set to split users who share a proxy. With only the proxy list, the peer is still
the key, so everyone behind that proxy is one IP bucket.

`POST /auth/password/*`, the OAuth routes, `POST /auth/email/magic`,
`POST /auth/email/magic/complete`, `POST /auth/email/otp`,
`POST /auth/email/otp/complete`, the TOTP routes that verify a code
(`POST /auth/totp/enroll/complete`, `POST /auth/totp/verify`,
`POST /auth/totp/backup/regenerate`, `POST /auth/totp/remove`), and the passkey
routes that spend the `passkey` scope (`POST /auth/passkey/register/start`,
`POST /auth/passkey/register/complete`,
`POST /auth/passkey/authenticate/start`, `POST /auth/passkey/authenticate/complete`,
`POST /auth/passkey/list`, `POST /auth/passkey/rename`, `POST /auth/passkey/remove`)
are the routes that
apply this. The server is started
with connect info, so those handlers see the TCP peer. They walk every header line
(`HeaderMap::iter`). Repeated `X-Forwarded-For` lines stay separate; the client is the
rightmost address of the last matching line. `HeaderMap::get` would return only the first
line. `VITRAL_TRUSTED_PROXIES` and `VITRAL_TRUSTED_PROXY_HEADER` are read once at boot and
kept on the engine.

`native.createUser` and `native.sendEmail` in `auth.config.json` are `module:function`
strings: one colon, and each side non-empty ASCII letters, digits, `_`, or `-`.
`deny_unknown_fields` still applies. A missing callback does not stop boot. A password route
that needs the callback fails the request when it is missing, or when `createUser` is not an
`internalMutation`, or when `sendEmail` is not an `internalAction`. Magic-link and email OTP
start need `sendEmail` as an `internalAction` and do not call `createUser`. Security notices use
`sendEmail` too, but a change or a sign-in goes ahead without one, and `new_device` needs a
`device` argument
([auth area](operations/auth-area.md#security-notices)). `native.methods`
stores `password`, `google`, `github`, `claude`, `magic`, `otp`, `totp`, and `passkey` the same way: the
string is kept and each route checks its own name. Password routes need `password`. Email routes
need `magic` or `otp`. Enroll, removal, and backup regeneration need `totp`. Passkey
register, list, rename, remove, and passwordless authenticate need `passkey`. Optional
`native.rpID` is a WebAuthn RP ID: a hostname, with no scheme, port, or path. The JSON
name is `rpID` (`rpId` is rejected by `deny_unknown_fields`). Optional `native.rpName`
is the display name; when it is absent the name is `Vitral`. A missing or invalid
`rpID` does not fail parse and does not stop boot. The passkey routes then answer
`passkey is not configured`. A user who
already has an active TOTP factor must still verify it on sign-in if `totp` is later
removed from the list. See
[docs/operations/auth-area.md](operations/auth-area.md).

### OAuth (Google, GitHub and Claude)

Client id, client secret, and redirect URI are environment variables. They are not fields
of `auth.config.json`. `deny_unknown_fields` still applies there. The values are read once
at boot and kept on the engine. Do not commit a secret, and do not put one in a fixture or
a log. A provider whose variables are all unset stays off. If the method is enabled, boot
logs `vitral: oauth {provider}: missing configuration; the route stays closed` and does not
echo the value. A partial or malformed set (empty, whitespace, a non-https redirect that is
not http to `localhost`, `127.0.0.1`, or `[::1]`, userinfo, a fragment, or a bad endpoint
override) closes that provider even when the method is off. Boot logs
`vitral: oauth {provider}: invalid configuration; the route stays closed` and the process
still starts. The route then answers `oauth is not configured`.

| variable | default | what it does |
|---|---|---|
| `VITRAL_OAUTH_GOOGLE_CLIENT_ID` | unset | Google client id. Required together with the secret and the redirect URI. |
| `VITRAL_OAUTH_GOOGLE_CLIENT_SECRET` | unset | Google client secret. Not stored in the repo and not written to logs. |
| `VITRAL_OAUTH_GOOGLE_REDIRECT_URI` | unset | Redirect URI sent on the authorize URL and on the token request. |
| `VITRAL_OAUTH_GOOGLE_AUTHORIZE_URL` | `https://accounts.google.com/o/oauth2/v2/auth` | Optional override. Same URL rules as the redirect. |
| `VITRAL_OAUTH_GOOGLE_TOKEN_URL` | `https://oauth2.googleapis.com/token` | Optional override. |
| `VITRAL_OAUTH_GOOGLE_JWKS_URL` | `https://www.googleapis.com/oauth2/v3/certs` | Optional override. The `id_token` is verified locally against this set. |
| `VITRAL_OAUTH_GITHUB_CLIENT_ID` | unset | GitHub client id. Required together with the secret and the redirect URI. |
| `VITRAL_OAUTH_GITHUB_CLIENT_SECRET` | unset | GitHub client secret. Not stored in the repo and not written to logs. |
| `VITRAL_OAUTH_GITHUB_REDIRECT_URI` | unset | Redirect URI sent on the authorize URL and on the token request. |
| `VITRAL_OAUTH_GITHUB_AUTHORIZE_URL` | `https://github.com/login/oauth/authorize` | Optional override. |
| `VITRAL_OAUTH_GITHUB_TOKEN_URL` | `https://github.com/login/oauth/access_token` | Optional override. |
| `VITRAL_OAUTH_GITHUB_USER_URL` | `https://api.github.com/user` | Optional override. |
| `VITRAL_OAUTH_GITHUB_EMAILS_URL` | `https://api.github.com/user/emails` | Optional override. |
| `VITRAL_OAUTH_CLAUDE_CLIENT_ID` | unset | Claude client id. Required together with the secret and the redirect URI. Setup is in [sign-in-with-claude.md](operations/sign-in-with-claude.md). |
| `VITRAL_OAUTH_CLAUDE_CLIENT_SECRET` | unset | Claude client secret. Not stored in the repo and not written to logs. |
| `VITRAL_OAUTH_CLAUDE_REDIRECT_URI` | unset | Redirect URI sent on the authorize URL and on the token request. |
| `VITRAL_OAUTH_CLAUDE_AUTHORIZE_URL` | `https://auth.claude.com/oauth/authorize` | Optional override. |
| `VITRAL_OAUTH_CLAUDE_TOKEN_URL` | `https://auth.claude.com/v1/oauth/token` | Optional override. |
| `VITRAL_OAUTH_CLAUDE_JWKS_URL` | `https://identity.anthropic.com/users/jwks.json` | Optional override. The `id_token` is verified locally against this set. The issuer is fixed: `https://identity.anthropic.com/users`. |
| `VITRAL_BOT_PROTECTION_SECRET` | unset | Secret of the bot verifier (Turnstile or the one in `verifyUrl`). Read only when `auth.config.json` has `native.botProtection`; then, without it, sign-up and recovery are rejected ([auth-area.md](operations/auth-area.md#bot-protection)). Not written to logs. |

A credential is 1–512 bytes with no whitespace and no controls. A URL is at most 2048
bytes, `https`, or `http` only to loopback, with no userinfo and no fragment. The scope of
Google and of Claude is `openid email profile`. GitHub's scope is `read:user user:email`. The routes and
the link rules are in [docs/operations/auth-area.md](operations/auth-area.md).

### Files in a bucket (R2)

More in [docs/operations/files.md](operations/files.md). Without `VITRAL_FILES_S3_BUCKET`
everything stays in `FILE_ROOT`.

| variable | default | what it does |
|---|---|---|
| `VITRAL_FILES_S3_BUCKET` | — (bytes on disk) | S3-compatible bucket (R2, MinIO…) for `ctx.storage` bytes. |
| `VITRAL_FILES_S3_ENDPOINT` | — (required with a bucket) | Service URL (e.g. `https://<account>.r2.cloudflarestorage.com`). Path-style. |
| `VITRAL_FILES_S3_REGION` | `auto` | SigV4 signing region. |
| `VITRAL_FILES_S3_PREFIX` | `files/` | Key prefix: one per deployment (e.g. `app1/files/`). |
| `VITRAL_FILES_S3_ACCESS_KEY_ID` | — (required with a bucket) | S3 credential. |
| `VITRAL_FILES_S3_SECRET_ACCESS_KEY` | — (required with a bucket) | S3 credential. |

### Import

| variable | default | what it does |
|---|---|---|
| `VITRAL_IMPORT_MAX_ENTRIES` | `10000` | Max entries in a `vitral import` ZIP. |
| `VITRAL_IMPORT_MAX_BYTES` | `1073741824` (1 GiB) | Max uncompressed bytes of an import. |

### Scene variables (`process.env`)

More in [docs/operations/env.md](operations/env.md).

| variable | default | what it does |
|---|---|---|
| `VITRAL_ENV_<NAME>` | — | Shows up as `process.env.NAME` in queries, mutations, actions and httpActions. The table (`vitral env set`) takes precedence. |
| `VITRAL_MASTER_KEY` | — | Key (64 hex chars or base64 of 32 bytes; `vitral env keygen`) that encrypts the `env_vars` table and, when native auth is on, the ES256 signing private key. Needed for `vitral env set`, the admin API, and `vitral auth rotate-key`. Once `env_vars` has rows, **every process that serves scenes** needs the same key: if it is missing or wrong, it does not start. If native auth is configured and the key is unset, the process still starts and native auth stays off. A malformed key still fails start-up. Keep it apart from the backups. |
| `VITRAL_ADMIN_TOKEN` | — (off) | With 16 characters or more, enables `/admin/env`, `/admin/logs`, and `/admin/data/*` (`Authorization: Bearer …`). Without it, those routes do not exist. The public development value `vitral-dev-admin-token-do-not-use` is refused at start-up unless `VITRAL_BIND` is a loopback address. |
| `VITRAL_DATA_BROWSER_CONCURRENCY` | `2` | How many `/admin/data/*` read requests may run at once. `0` or an invalid value uses the default. Values above 64 are clamped to 64. A request that waits longer than 2 seconds gets 429 `busy`. |
| `VITRAL_DATA_BROWSER_WRITES` | off | `1`, `true`, `on`, or `yes` turns on `POST /admin/data/tables/{table}/writes`. Anything else, including an unset variable, leaves it **403** `writes_disabled`. The catalog reports `capabilities.writes` from the same switch. |
| `VITRAL_DATA_BROWSER_WRITE_CONCURRENCY` | `1` | How many data-browser writes may run at once. Separate from the read semaphore. `0` or an invalid value uses the default. Values above 64 are clamped to 64. A wait longer than 2 seconds is 429 `busy`. |

### Function logs

More in [docs/operations/logs.md](operations/logs.md).

| variable | default | what it does |
|---|---|---|
| `VITRAL_LOGS` | on | `off` (or `0`/`false`/`no`) stops capturing `console.*`. |
| `VITRAL_LOG_RETENTION_HOURS` | `168` (7 days) | Lines older than this are deleted. `0` counts as 1 hour. |
| `VITRAL_LOG_MAX_ROWS` | `1000000` | Cap on rows in `function_logs`; the oldest are deleted first. `0` counts as 1. |
| `VITRAL_CLIENT_LOG_LINES` | off | `1` also sends the lines to the client (`logLines` over HTTP and WS), meant for development. Not for production. |

### Backups

More in [docs/operations/backups.md](operations/backups.md). `vitral backup run` works without
a cron.

| variable | default | what it does |
|---|---|---|
| `VITRAL_BACKUP_CRON` | — (no scheduled backups) | Cron in UTC (e.g. `0 3 * * *`). Run by the process with the worker, once per turn even with replicas. An invalid cron prevents start-up. |
| `VITRAL_BACKUP_DIR` | `./data/backups` | Local backup directory (preferably a different volume from `FILE_ROOT`). |
| `VITRAL_BACKUP_KEEP` | `7` | Complete backups to keep (local and S3). A value that is not an integer ≥ 1 prevents start-up. |
| `VITRAL_BACKUP_S3_BUCKET` | — (no S3) | S3-compatible bucket (R2, Spaces, MinIO…). With it, each backup is also uploaded. |
| `VITRAL_BACKUP_S3_ENDPOINT` | — (required with a bucket) | Service URL (e.g. `https://<account>.r2.cloudflarestorage.com`). Path-style. |
| `VITRAL_BACKUP_S3_REGION` | `auto` | SigV4 signing region. |
| `VITRAL_BACKUP_S3_PREFIX` | `vitral/` | Key prefix in the bucket. |
| `VITRAL_BACKUP_S3_ACCESS_KEY_ID` | — (required with a bucket) | S3 credential. |
| `VITRAL_BACKUP_S3_SECRET_ACCESS_KEY` | — (required with a bucket) | S3 credential. |
| `VITRAL_PG_DUMP` | `pg_dump` | `pg_dump` binary (client 17 or newer). |
| `VITRAL_PG_RESTORE` | `pg_restore` | `pg_restore` binary. |

### Writes made directly in Postgres (beta)

Off unless `VITRAL_EXTERNAL_WRITES` names tables. Supported only on a Postgres you run yourself,
with the role that owns the engine's objects and has `CREATE` in its schema (not a limited role); managed Postgres services are not
supported for now. More in
[docs/operations/external-writes.md](operations/external-writes.md). Every process on the same
schema must use the same `VITRAL_EXTERNAL_WRITES` and `VITRAL_EXT_*` settings. With it on, `POST
/admin/external-write` (admin token) announces writes the triggers did not see; with it off the
route answers 409 (see [the admin API](operations/admin.md#external-writes-beta)). A writer can
announce them from inside its own transaction with the SQL function `vitral_ext_hint`, which the
install creates and the operator grants to the roles that may call it (see [In the writer's own
transaction](operations/external-writes.md#in-the-writers-own-transaction)). No variable of its
own: the caps below apply to it as to any capture.

| variable | default | what it does |
|---|---|---|
| `VITRAL_EXTERNAL_WRITES` | off | Comma-separated document tables whose rows may be written straight to Postgres and still wake live queries: `orders,imports_*`, or `*` for every table that is not reserved. `off`, empty or unset: nothing is installed (and anything an earlier run installed is removed at start-up). A name with a character other than letters, digits, `_`, `-`, `.` and `*` prevents start-up. |
| `VITRAL_EXT_STMT_ROW_CAP` | `200` | A statement that changes more rows than this is recorded as one coarse change per (table, tenant) instead of one change per row. |
| `VITRAL_EXT_TXN_ROW_CAP` | `500` | A transaction whose row-level changes add up to more than this is collapsed the same way at COMMIT. |
| `VITRAL_EXT_TENANT_CAP` | `64` | A transaction that touches more tenants than this is recorded as table-wide. |
| `VITRAL_EXT_QUARANTINE_AFTER` | `5` | Failed passes in a row on one document before the reconciler sets it aside (`ext_reconcile_skipped`; see [the runbook](operations/external-writes.md#find-quarantined-documents)). A value that is not a positive whole number: the default. |
| `VITRAL_EXT_GLOBAL_MIN_SECS` | `10` | After a table-wide change (or a global one, `TRUNCATE`) re-ran a table's subscribers, the next ones for that table are merged into one re-run this many seconds later, so they can arrive up to this late. `0` delivers every one at once. Only delivery waits: mutations still conflict with the change at once. At most `300`: a larger value is clamped to 300, with a warning in the log at start-up. Not a whole number: the default. |
| `VITRAL_EXT_WIDE_LOCK_MIN_MS` | `1000` | A COMMIT of a table-wide raw change (the kind that takes the exclusive scope lock and stops every engine commit while it is held) waits, holding no scope lock, until this many milliseconds have passed since the previous one took the lock, so the wait is at most this long (plus its turn behind other such writers; the writer's `lock_timeout` and `statement_timeout` run during it). Engine commits that touch none of the rows the waiting writer changed never wait for it; one that writes a row the writer inserted, updated or deleted waits for the writer's whole COMMIT, the wait included. A `TRUNCATE`, or any writer that holds a lock on `documents` that blocks the engine's writes, is not made to wait: sleeping with that lock held would stop the engine. The limit is per schema, and it holds a writer that is careless, not one that is hostile. `0` turns the limit off. At most `60000`: a larger value is clamped, with a warning in the log at start-up. Not a whole number: the default. Part of the install, so it is one of the settings every process on the same schema must share. It limits how often the lock is taken, not how long it is held and not the gap between two holds: set `idle_in_transaction_session_timeout` and `statement_timeout` on writer roles (see [how often the scope lock is taken](operations/external-writes.md#how-often-the-scope-lock-is-taken)). |
| `VITRAL_EXT_WATCHDOG_SECS` | `60` | Every this many seconds the engine checks that the capture is still in place: its five triggers exist and are `ENABLE ALWAYS`, a fingerprint is recorded, no role other than the engine's can `CREATE` in its schema, and the capture objects are owned and protected as the install leaves them (reported in `ext_owner_problems`, never repaired; roles that reach every table through `pg_write_all_data` or `pg_maintain` are counted in `ext_owner_warnings`), and that no other session holds the scope lock for long. A broken capture is reinstalled and one global change is announced (see [the watchdog](operations/external-writes.md#the-watchdog), including what a repair costs). A fingerprint that another process installed with other settings is reported, not replaced: every process on the same schema must use the same `VITRAL_EXTERNAL_WRITES` and `VITRAL_EXT_*` settings. `0` turns the checks off. Not a whole number: the default. |

### Per-tenant limits

More in [docs/operations/limits.md](operations/limits.md).

| variable | default | what it does |
|---|---|---|
| `VITRAL_LIMITS` | on | `off` (or `0`/`false`/`no`) turns per-tenant quotas (429) off. |
| `VITRAL_LIMITS_FILE` | `$SCENES_DIR/limits.json` | Quota file. Re-read when it changes. |
| `VITRAL_LIMITS_QUEUE_SECS` | `10` | How often the per-tenant queued-jobs count is refreshed. |
| `VITRAL_LIMITS_STORAGE_SECS` | `3600` | How often per-tenant storage is refreshed. |
| `VITRAL_TENANT_METER_MAX` | `10000` | Tenants metered separately. Beyond that they are lumped into `(otros)`. |

### Metrics and alerts

More in [docs/operations/alerts.md](operations/alerts.md).

| variable | default | what it does |
|---|---|---|
| `VITRAL_METRICS_TOKEN` | — (no `/metrics`) | With 16 characters or more, enables `GET /metrics` (`Authorization: Bearer …`). |
| `VITRAL_ALERTS` | off | `1` turns the rule evaluator on. |
| `VITRAL_ALERTS_INTERVAL_SECS` | `15` | How often rules are evaluated. |
| `VITRAL_ALERT_REPEAT_SECS` | `3600` | Reminder while an alert keeps firing. |
| `VITRAL_ALERT_RULES` | default rules | JSON (or the path to a JSON file) that changes thresholds or turns rules off. |
| `VITRAL_ALERT_DEPLOYMENT` | `current_database()` | Deployment name in notifications. |
| `VITRAL_ALERT_LOG` | on | Writes notifications to stderr. |
| `VITRAL_ALERT_WEBHOOK_URL` | — | Webhook that receives a JSON POST per round of notifications. |
| `VITRAL_ALERT_WEBHOOK_SECRET` | — | HMAC-SHA256 signature for the webhook. With it, the URL must be https (except loopback). |
| `VITRAL_ALERT_EMAIL_URL` | — | Email API (Resend style) for notifications. Requires `VITRAL_ALERT_EMAIL_TO`. |
| `VITRAL_ALERT_EMAIL_TOKEN` | — | Token for that API. With it, the URL must be https (except loopback). |
| `VITRAL_ALERT_EMAIL_TO` | — | Recipients, comma-separated. |
| `VITRAL_ALERT_EMAIL_FROM` | none | Sender, for example `Alerts <alerts@your-domain.com>`. Required with `VITRAL_ALERT_EMAIL_TO`. |
| `VITRAL_ALERT_BACKUP_FILE` | — | File touched when a backup succeeds. The `backup_stale` rule checks its age. `vitral backup` writes it. |
| `VITRAL_DB_CORES` | the engine's cores | Postgres cores for the `db_busy` rule. |
| `VITRAL_ALERTS_SHARED` | only the process with the worker | `1`/`0` forces whether this process evaluates the shared rules (database, disk, backup). |
