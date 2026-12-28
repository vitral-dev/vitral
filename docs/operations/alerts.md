# Alerts

The engine evaluates its own rules against the metrics it already collects (`/metrics`) and notifies
by webhook, by email or in the log. No Prometheus or Alertmanager is needed. Alerts are **off by
default**.

## Turning them on

```sh
VITRAL_ALERTS=1                       # nothing runs without this
VITRAL_ALERTS_INTERVAL_SECS=15        # how often a snapshot is taken (default 15)
VITRAL_ALERT_REPEAT_SECS=3600         # reminder while an alert keeps firing (default 1 h)
VITRAL_ALERT_DEPLOYMENT=agency-x      # name shown in notifications (default current_database())
```

`VITRAL_ALERTS`, `VITRAL_ALERT_LOG` and `VITRAL_ALERTS_SHARED` accept `1`, `true`, `on`, `yes`, `si`
or `sí` (case-insensitive) as "on"; any other non-empty value is "off". For the two interval
variables, `0` or a value that does not parse falls back to the default. If `current_database()`
cannot be read, the deployment name is `vitral`.

Every `VITRAL_ALERTS_INTERVAL_SECS` the engine takes a snapshot and compares it with the previous
one. The first snapshot after start-up is only a baseline. Quantiles come from the difference
between histogram buckets, so they describe the window, not everything since start-up. A rule
**fires** when its condition holds for `forSecs` in a row and **resolves** when it stops holding for
`clearSecs`. A notification goes out when a rule fires, when it resolves and every
`VITRAL_ALERT_REPEAT_SECS` while it keeps firing. A `POST /metrics` (which resets every metric to
zero) makes the engine skip that window and restarts any pending `forSecs` count; alerts that are
already firing stay firing. A tenant that goes quiet counts as not breaching (value 0).

The snapshot uses its own one-connection Postgres pool, so it never waits behind clients: a single
query per round with a 4 s `statement_timeout`, a 5 s acquire timeout and a 5 s overall timeout. The
file-system reads (`statvfs` on `FILE_ROOT` for `disk_free`, and the mtime of
`VITRAL_ALERT_BACKUP_FILE` for `backup_stale`) run together under a single 5 s timeout, so a hang
loses both. If the database or those reads do not answer in time, the affected rules **stay as they
were** (they neither fire nor resolve) until the next good snapshot: a database that is down does
not "resolve" a full disk.

## Rules

| rule | severity | default condition | `threshold` in JSON | for / clear | source |
|---|---|---|---|---|---|
| `error_rate` | critical | engine errors / calls > 1 % (≥ 50 calls in the window) | `0.01` (fraction) | 120 s / 120 s | `counters.client_errors / client_calls` |
| `ack_p99` | critical | mutation ack p99 > 300 ms (≥ 20 mutations) | `300` (ms) | 120 s / 120 s | `mutation_total.client` |
| `delivery_p99` | warning | commit → delivery p99 > 1 s (≥ 20 deliveries) | `1000` (ms) | 120 s / 60 s | `delivery` |
| `engine_cpu` | warning | process CPU > 70 % of the cores | `0.7` (fraction) | 300 s / 60 s | `/proc/self/stat` |
| `db_busy` | warning | active Postgres sessions / database cores > 70 % (≈ 1 min average) | `0.7` (fraction) | 300 s / 60 s | `pg_stat_activity` |
| `job_backlog_growing` | warning | due jobs grow > 20/min, slope over a 5 min window (needs ~4 min of history; with ≥ 100 due) | `20` (jobs/min) | 0 / 300 s | `jobs` table |
| `job_lag` | critical | the oldest due job has waited > 60 s | `60000` (ms) | 120 s / 60 s | `jobs` table |
| `job_failed` | warning | some job ran out of retries | `0` (jobs in the window) | 0 / 900 s | `counters.jobs_failed` |
| `cron_failed` | critical | some cron run ran out of retries | `0` (runs in the window) | 0 / 900 s | `counters.crons_failed` |
| `cron_stalled` | critical | a cron is > 300 s late | `300` (s) | 0 / 0 | `crons` table |
| `seq_lock_wait_p99` | warning | numbering lock wait p99 > 50 ms (≥ 20 steps) | `50` (ms) | 120 s / 60 s | `seq.lock_wait` |
| `seq_turn_wait_p99` | warning | numbering turn wait p99 > 250 ms (≥ 20) | `250` (ms) | 120 s / 60 s | `seq.turn_wait` |
| `db_size` | warning | the database is > 50 GiB | `53687091200` (bytes) | 0 / 0 | `pg_database_size` |
| `disk_free` | critical | less than 10 % free on the `FILE_ROOT` disk | `0.1` (free fraction, fires below) | 0 / 0 | `statvfs` |
| `backup_stale` | critical | the file in `VITRAL_ALERT_BACKUP_FILE` is > 26 h old (or missing) | `93600` (s) | 0 / 0 | mtime |
| `tenant_hot_spot` | warning | one tenant uses > 50 % of call time, with ≥ 5 calls/s of its own and at least one other tenant active | `0.5` (fraction) | 300 s / 120 s | `tenants` |
| `tenant_limited` | warning | a tenant is being rejected by its [limits](limits.md) | `0` (rejections in the window) | 60 s / 600 s | sum of `tenants.top.<tenant>.quota.limited` |
| `ext_wide_flood` | warning | more than 30 table-wide changes per minute from [writes made directly in Postgres](external-writes.md#table-wide-changes-arrive-late) | `30` (changes/min) | 120 s / 300 s | `counters.ext_wide_commits` |
| `ext_capture_broken` | critical | the [watchdog](external-writes.md#the-watchdog) found the capture of writes made directly in Postgres broken and reinstalled it, a repair or the announcement after it failed, or its checks failed three rounds in a row, in the window | `0` (events in the window) | 0 / 900 s | `counters.ext_watchdog_repairs + counters.ext_watchdog_failures` |
| `ext_schema_exposed` | critical | some role other than the engine's can `CREATE` in the engine's schema (the capture functions run as the engine role) | `0` (roles) | 0 / 60 s | `counters.ext_schema_create_exposed` |
| `ext_owner_problems` | critical | a capture object (function, staging table, `documents`, `commits`, `schema_state`) is owned by another role, can be called or written by one, runs a trigger function of another role, or a function lost its `SECURITY DEFINER` settings ([ownership check](external-writes.md#turn-it-on)). A role that reaches every table through `pg_write_all_data` or `pg_maintain` is a warning at start-up, never a refusal, and is counted apart in `ext_owner_warnings`, which no alert reads | `0` (problems) | 0 / 60 s | `counters.ext_owner_problems` |
| `auth_sign_in_failures` | warning | more than 50 failed native sign-ins in the last 5 min ([audit](auth-area.md#audit)) | `50` (failures) | 0 / 300 s | `counters.auth_sign_in_failures` |

`auth_sign_in_failures` counts every method (password, email code and link, TOTP and backup code,
passkey): one per `sign_in_failure` row of the auth audit. It fires on the total and says nothing
else: no user, email, address, or tenant is in the counter or in the notification. To see who, read
`GET /admin/auth/audit?event=sign_in_failure` ([auth-admin.md](auth-admin.md#routes)). An attempt
that a [rate limit](auth-area.md#rate-limits) cut off (429) is not counted: one address guessing
passwords stops at 30 an hour, so 50 usually means several addresses. If the engine sees every user
behind one proxy address ([client IP](auth-area.md#client-ip) not set up), they share those 30 and
password failures alone never reach 50: set that up, or lower `threshold`.
The window is of this process, always 5 minutes, and starts empty at start-up. While it keeps
firing there is one reminder per `VITRAL_ALERT_REPEAT_SECS`. It resolves after 5 minutes back under
the threshold.

Tenant rules carry the `tenantId` in the notification. For `tenant_hot_spot`, the "other tenant"
must be a real tenant (`(no tenant)` and `(otros)` do not count), while the denominator is the
busy time of all tenants, including those buckets.

What the engine **cannot see**:

- Real Postgres CPU. `db_busy` is a proxy: sessions executing at the same time versus the
  database's cores (`VITRAL_DB_CORES`, defaults to the engine's cores). It leaves out the alert
  snapshot's own session. For exact CPU use your host's or container
  platform's monitoring (DigitalOcean Monitoring, for example).
- Backups made elsewhere. The engine makes its own (`VITRAL_BACKUP_CRON`, see
  [backups.md](backups.md)): each good one writes `VITRAL_ALERT_BACKUP_FILE` and
  `backup_stale` checks its age. If you back up some other way (your platform's database backups, for example), have your script `touch`
  that file when it succeeds. Without the variable the rule has no data and never fires; if the
  variable is set but the file is missing or unreadable, the rule fires.
- The Postgres disk, if it lives on another volume. `disk_free` measures the `FILE_ROOT` disk.

### Changing thresholds

`VITRAL_ALERT_RULES` holds inline JSON (if the value starts with `{`) or a path to a JSON file:

```json
{ "ack_p99": { "threshold": 250, "forSecs": 60 },
  "db_size": { "threshold": 21474836480 },
  "tenant_hot_spot": { "enabled": false } }
```

Fields: `threshold`, `forSecs`, `clearSecs`, `minSamples`, `enabled`. `threshold` uses the unit of
the "`threshold` in JSON" column (ms, seconds, bytes or a fraction: 0.7 = 70 %), not the unit of the
readable condition. For example, `delivery_p99` at 2 s is `2000`, `job_lag` at 2 min is `120000`
and `backup_stale` at 26 h is `93600`. The engine refuses to start on an unknown rule
(`VITRAL_ALERT_RULES: unknown rule: <id>`), an unknown field
(`VITRAL_ALERT_RULES: <id>: unknown field <field>`), invalid JSON, a negative or non-finite
number or a non-boolean `enabled`, so a typo never silently turns an alert off.

## Notifications

Several channels can be used at once. Each evaluation round sends at most one webhook POST and one
email carrying all of that round's events.

**Log** (on whenever alerts are on; `VITRAL_ALERT_LOG=0` turns it off): one line per alert on
stderr, `alert: {json}`.

**Webhook**: `VITRAL_ALERT_WEBHOOK_URL=https://…`. It sends a `POST` (`Content-Type:
application/json`) with this body:

```json
{ "type": "vitral.alerts", "deployment": "agency-x",
  "alerts": [ { "status": "firing", "rule": "ack_p99", "severity": "critical",
                "deployment": "agency-x", "tenant": null,
                "value": 500.0, "threshold": 300.0, "unit": "ms", "title": "mutation ack p99",
                "summary": "CRITICAL ack_p99: mutation ack p99 = 500 ms (threshold 300 ms)",
                "firingSince": "2026-10-18T19:30:00Z", "at": "2026-10-18T19:30:00Z", "repeat": false } ] }
```

`value` and `threshold` are floating-point numbers (`null` if not finite). Rule titles and summaries
are in English, as the engine emits them. The summary format is
`"<SEVERITY> <rule>[ [tenant X]]: <title> = <value> (threshold <threshold>)"` when firing (`WARNING` or
`CRITICAL`) and `"RESOLVED <rule>…"` when resolved. Units are `ratio`, `ms`, `jobs/min`, `jobs`,
`turns`, `s`, `bytes`, `rejections`, `changes/min`, `events`, `roles`, `problems` and `failures`.

With `VITRAL_ALERT_WEBHOOK_SECRET`, the `x-vitral-signature: sha256=<hex>` header is the
HMAC-SHA256 of the body with that secret. The webhook works with Slack
(through a relay), n8n, Make, GoHighLevel or your own endpoint that sends chat messages.

**Email**: `VITRAL_ALERT_EMAIL_TO=a@x.com,b@x.com` and `VITRAL_ALERT_EMAIL_FROM="Alerts <alerts@x.com>"`,
a sender on a domain you can send from. There is no default sender: `VITRAL_ALERT_EMAIL_TO` without
`VITRAL_ALERT_EMAIL_FROM` prevents start-up. The email is built ready to send (`from`, `to`, `subject`,
`text`, `html`, the shape of the Resend API). The subject is `[Vitral <deployment>] <summary>`, or
`[Vitral <deployment>] <n> firing, <m> resolved: <first summary>…` for several events.

- With `VITRAL_ALERT_EMAIL_URL=https://api.resend.com/emails` (and optionally
  `VITRAL_ALERT_EMAIL_TOKEN=re_…`, sent as `Authorization: Bearer`) it is sent through that API.
  `VITRAL_ALERT_EMAIL_URL` without `VITRAL_ALERT_EMAIL_TO` prevents start-up.
- Without a URL the email goes to the log as `email alert: {json}`, for whoever collects it.

Delivery: each attempt has a 10 s timeout and there is one retry after 2 s (webhook and email
API); a 4xx is not retried. Redirects are not followed (a 3xx does not carry the body or the
signature to another host; it counts as a failure). A failed notification does not stop
evaluation: it is counted in `/metrics` → `alerts.send_errors`, stored in `last_error` (cleared after
a round in which every channel succeeds) and logged as `alerts: could not notify: …`. `sent`
counts events that went out on at least one channel, the log included.

Destination safety: `VITRAL_ALERT_WEBHOOK_URL` and `VITRAL_ALERT_EMAIL_URL` must be `http://` or
`https://`. If `VITRAL_ALERT_WEBHOOK_SECRET` or `VITRAL_ALERT_EMAIL_TOKEN` is set, the matching URL
must be `https://` (`http://` is accepted only to loopback — `localhost`, `127.x`, `[::1]` — for a
relay on the same machine); otherwise the engine does not start. The operator sets the URLs, so
private hosts are allowed (an n8n on the container's network, for example).

## Status

`GET /metrics` (requires `VITRAL_METRICS_TOKEN`, 16 characters or more, as
`Authorization: Bearer …`; without it, or with a shorter one, the route is 404, and a wrong token
is 401) includes:

- `alerts`: `enabled`, `interval_secs`, `notifiers` (`log`, `webhook`, `email`, `email-log`),
  `firing` (`rule`, `tenant`, `value`, `firing_secs`), `last_eval`, `sent`, `send_errors`,
  `last_error`. With alerts off it is just `{"enabled": false}`.
- `tenants`: `{ "tracked": N, "top": { "<tenant>": { … } } }` — the 20 tenants with the most call
  time (`calls`, `by_class` with `query`/`mutation`/`subscribe`/`http`, `errors`, `busy_ms`,
  `quota`). At most `VITRAL_TENANT_METER_MAX` (10 000) tenants are tracked; the rest are lumped
  into `(otros)`, as is any `tenantId` longer than 64 bytes. Calls without a tenant go to
  `(no tenant)`. Time spent re-running subscriptions (the fan-out) is charged to the
  subscription's tenant.
- `counters`: among others `client_calls`, `client_errors`, `job_attempts_failed`, `jobs_failed`,
  `crons_failed`, `cron_tick_errors` and `auth_sign_in_failures`.

`POST /metrics` (same token) resets the metrics and answers 204. It does not reset tenant quota
state.

The tenant of a call is the tenant of a scoped server key or, otherwise, `args.tenantId`. In an
httpAction it is `?tenantId=`. It is used for metering, not for access control.

With several processes, each one evaluates its own process-local rules (errors, latencies, CPU,
tenants, `job_failed`, `cron_failed`, `tenant_limited`, `ext_wide_flood`, `ext_capture_broken`,
`ext_schema_exposed`, `ext_owner_problems`, `auth_sign_in_failures`). The shared rules (`db_busy`, `job_backlog_growing`, `job_lag`,
`cron_stalled`, `db_size`, `disk_free`, `backup_stale`) are evaluated only by the process with the
job worker, so they are not reported twice.
`VITRAL_ALERTS_SHARED=1` or `=0` forces shared evaluation on or off in a process. `cron_stalled`
additionally needs the worker, so `VITRAL_ALERTS_SHARED=1` on a process without one does not enable
it.
