# Scene environment variables (`process.env`)

A scene reads `process.env.NAME` in **queries, mutations, actions and httpActions**
(and at scene top level, when it loads). The value is a `string`, or `undefined` if unset.
`process.env` is frozen: the scene cannot change it. `globalThis.process` does not exist.

## Two sources

| source | how it is set | when it applies |
|---|---|---|
| container | `VITRAL_ENV_FOO=value` (e.g. in your container platform's settings) → `process.env.FOO` | at start-up (changing it restarts the container) |
| `env_vars` table | `vitral env set FOO` or `PUT /admin/env/FOO` | **without a restart**: `NOTIFY vitral_env` to every replica, plus a re-check every 30 s |

**Precedence: the table wins.** The container provides the deployment's values; the table is the
live layer (the CLI today, a dashboard later). `vitral env unset FOO` falls back to the container
value. `vitral env list` shows where each one comes from (`container`, `table` or
`table (overrides container)`).

Only `VITRAL_ENV_*` variables pass through: `DATABASE_URL`, `VITRAL_MASTER_KEY` and the rest of the
engine's variables never reach the scene. A `VITRAL_ENV_*` with an invalid name or value is skipped
with a warning on stderr (`env: K: …; ignored`).

## Encryption

The table stores each value encrypted with ChaCha20-Poly1305 under `VITRAL_MASTER_KEY` (32 bytes as
64 hex characters or base64; the name is used as associated data, so a value copied to another row
does not decrypt). Without the key, `vitral env set` fails
(``missing VITRAL_MASTER_KEY (generate one with `vitral env keygen`)``), and it refuses a key that cannot
decrypt the existing rows. If the table has rows and the engine starts without the key (or with a
different one), **start-up fails** with a clear error (`there are N encrypted variables in env_vars and VITRAL_MASTER_KEY is missing`,
`could not decrypt NAME: did VITRAL_MASTER_KEY change?`): carrying on without
those variables would break scenes silently. A malformed `VITRAL_MASTER_KEY` fails start-up even
with an empty table. The same key wraps the native auth signing private key. If it is unset
and `env_vars` is empty, start-up still succeeds and native auth stays off
([auth-area.md](auth-area.md)). A running replica that cannot re-read keeps the previous version and says so
in the log.

```bash
vitral env keygen            # prints a new key (no DATABASE_URL needed); store it in your container platform's settings and in your secrets manager
```

A Postgres backup carries the table **encrypted**: restoring it requires the same key. Keep the key
apart from the backup.

## CLI

With `DATABASE_URL` (and `VITRAL_MASTER_KEY` to read or write table values):

```bash
vitral env list                       # name, source, updated; never values (no key needed)
vitral env get ACME_API_KEY             # the value the scene sees
printf %s "$VALUE" | vitral env set ACME_API_KEY   # without VALUE it reads stdin (stays out of shell history)
vitral env set LOG_LEVEL debug
vitral env unset ACME_API_KEY           # removes it from the table (no key needed)
```

`set` from stdin strips one trailing `\n` or `\r\n`. `get` needs the key whenever the table has rows,
even to read a container variable. Errors: `NAME is not defined` (`get`) and
`NAME is not in the table (a container VITRAL_ENV_NAME must be removed in the container)` (`unset`).

## Admin API

`VITRAL_ADMIN_TOKEN` (16 characters or more) enables it; without it the routes do not exist (404).
Send it as `Authorization: Bearer <token>`; a wrong token gets 401 with an empty body and
`WWW-Authenticate: Bearer`. Neither a `vtk_` key nor a user JWT is accepted. It uses the same table
as the CLI, so a dashboard can be built on top. The other errors have the shape `{"error": "…"}`.

| route | what it does |
|---|---|
| `GET /admin/env` | `{"vars":[{"name","source","updatedAt"}]}`, without values |
| `GET /admin/env/{name}` | `{"name","value","source"}` (`Cache-Control: no-store`), from this replica's loaded snapshot; 404 `does not exist` if unset |
| `PUT /admin/env/{name}` | body `{"value":"…"}` (up to 1 MiB); 204. Applied on this replica before replying (500 `saved; could not be applied on this replica` if it was saved but could not be installed) |
| `DELETE /admin/env/{name}` | removes it from the table; 204, or 404 `it is not in the table` |

An invalid name is 400.

The same token also covers `/admin/logs` ([logs.md](logs.md)), `/admin/keys`,
`/admin/admin-keys` and `/admin/export` (API keys, data-browser keys, and the `vitral export`
ZIP from the running engine; see [admin.md](admin.md)), `/admin/deploy`, `/admin/codegen` and
`/admin/functions` (the development hot reload; see [admin.md](admin.md#development-deploy)), and `/admin/data/*`
(the data browser; see [data-browser.md](data-browser.md)). A `vak_` key is not accepted on
`/admin/env`, `/admin/logs`, `/admin/keys`, `/admin/admin-keys`, `/admin/export`,
`/admin/sql-readers`, `/admin/deploy`, `/admin/codegen` or `/admin/functions`.
It is accepted on `/admin/data/*` when it is not revoked. `VITRAL_DATA_BROWSER_CONCURRENCY`
(default 2) caps how many browse requests run at once. `POST …/writes` also needs
`VITRAL_DATA_BROWSER_WRITES` (`1`, `true`, `on`, or `yes`; default off). A `data:read` key
is refused with `read_only_key` while that switch is on. Writes use
`VITRAL_DATA_BROWSER_WRITE_CONCURRENCY` (default 1), not the read semaphore.
See [data-browser.md](data-browser.md).

## Limits

512 variables and 512 KiB in total (names + values, container variables included), a name of up to
256 characters that starts with an ASCII letter and contains only ASCII letters, digits and `_`, and
a value of up to 8 KiB. The limits are enforced on `set`.

## Reactivity and determinism

Variables enter the scene code as fixed text per version. A query that reads `process.env` is
deterministic for a given version. When the resulting `process.env` actually changes, each replica
installs the new version, the warm scene is rebuilt and **every live subscription runs again**
(`env_reloads` goes up in `/metrics`). A query that was running with the old version when the change
arrived runs again in the next fan-out.

The registry of functions, indexes and crons comes from loading the scenes at
start-up: a function declared or not depending on a variable does not change until a restart.

## What never happens

- A client never sees variables (only what a scene returns on purpose).
- `vitral export` does not include them (it exports document tables; `env_vars` is not one). The
  explicit way out is `vitral env get`.
- Function logs replace any `process.env` value of 4 bytes or more with `[redacted]`.
