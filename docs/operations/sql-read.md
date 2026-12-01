# Read-only SQL access

Reporting and analysis tools (Metabase, Looker Studio, Power BI, Grafana, a spreadsheet, an AI that
writes SQL) read Vitral's data over a normal Postgres connection. They do not write: writes still
go through mutations only.

## Create a reader

```bash
vitral sql harden --print | psql -v ON_ERROR_STOP=1 -d "$DATABASE"   # once, as a Postgres superuser
vitral sql readers create metabase                         # sees every tenant
vitral sql readers create agencia1 --tenant acme --tenant beta --connections 2
vitral sql readers create looker --ip 203.0.113.0/24 --ip 198.51.100.7   # with a list of allowed networks
vitral sql harden --check                                  # 0 if this database is hardened, 3 if not
```

On a self-hosted Compose install the first Postgres init already runs `deploy/postgres/00-app-role.sh`
and `deploy/postgres/harden.sql` (the same text as `vitral sql harden --print`). The engine connects
as `vitral_app`, a non-superuser login role; the cluster superuser remains `vitral`. If the volume
already existed without those scripts, run harden once as the superuser, for example:
`docker compose -f deploy/docker-compose.yml --env-file deploy/.env exec postgres psql -U vitral -d vitral -v ON_ERROR_STOP=1 -f /docker-entrypoint-initdb.d/01-harden.sql`.
`vitral sql readers create` cannot apply the script itself when the engine role is not a superuser.
If the engine role is not a superuser, a superuser must run the script on `template1` and
on each existing application database. Until then, `create` returns an error and does not create the
role (`Unhardened`, HTTP 409). Existing readers on a not-yet-hardened database stay up; the
engine watcher still cuts their sessions if they take an advisory lock or run past the time
limits.

It prints the host, the port, the database, the user and the schema, and the password on stdout.
The password is shown **only once**: it is not stored anywhere. The user is `<database>_<name>`
(roles belong to the whole Postgres server, and several deployments can share one server). The name
is 1 to 32 characters from `[a-z0-9_]` and starts with a letter.

- `--tenant T` (repeatable): the reader only sees the rows of those tenants, in every view.
- `--connections N` (1–100, default 5): simultaneous connections for that user.
- `--ip NET` (repeatable, up to 32): the reader's list of allowed networks (`1.2.3.4` counts as
  `1.2.3.4/32`). The engine stores the list; Postgres does not check it. On self-host, a direct
  connection to Postgres is decided by `pg_hba.conf`, not by this list.

The first `create` creates the schema for the views. It needs `DATABASE_URL` and `SCENES_DIR`, like
`vitral codegen`.

```bash
vitral sql readers list             # role, tenants (* = all), creation date and whether the role exists
vitral sql readers allow looker --ip 203.0.113.0/24   # replaces its networks; with no --ip the list is empty
vitral sql readers revoke metabase  # accepts the short name or the role name
```

`allow` does not change the password.

The same through the admin API, with `VITRAL_ADMIN_TOKEN`:

| Route | What it does |
|---|---|
| `GET /admin/sql-readers` | `{ readers: [{ role, tenants, allowedIps, createdAt, roleExists }] }` |
| `POST /admin/sql-readers` | `{ name, tenants?, allowedIps?, connections? }` → 201 with `password` (only once), `role`, `database`, `schema`. 409 if it already exists, 400 if something is invalid |
| `PUT /admin/sql-readers/{name}/allowed-ips` | `{ allowedIps: [...] }`; `[]` empties the list |
| `DELETE /admin/sql-readers/{name}` | Revokes. 404 if it does not exist |

`revoke` cuts access immediately: the views stop returning rows to the reader, its privileges are
removed, the role is dropped and its sessions are closed (if the engine's role is able to; if not,
they no longer see any rows). To change the password or the tenants, revoke and create again.

The data browser uses a hidden role, `<database>_vitral_browser`. It is `NOLOGIN`, it has no door
comment, and `sql_readers.tenants` is NULL. `vitral sql readers list` and `GET /admin/sql-readers`
omit that exact role. A reader whose name only ends in `_vitral_browser` stays listed. `create`,
`revoke`, and `allow` (and the matching admin routes) refuse the short name `vitral_browser` and
that exact role name with **400**, even when the role does not exist yet. It is not a BI login.
It is the only role with `USAGE` on the engine schema and `SELECT` on `vitral_browser_keys`. A
database name longer than 48 bytes makes that role name longer than 63 bytes. See
[data-browser.md](data-browser.md) and Security below.

## Connect a tool

In Metabase, Looker Studio or Power BI choose **PostgreSQL** and use the values that `create`
printed. The schema is `vitral_read`. The user already has it as its `search_path`, so
`SELECT * FROM tasks` works without the prefix.

## What is visible

One view per table with `defineTable`, plus `_documents`:

| view | columns |
|---|---|
| `<table>` | `id`, `tenantId`, one column per declared field, `_doc` (the whole document, jsonb) |
| `_documents` | `table`, `id`, `tenantId`, `_doc`. Every table, including those without `defineTable` |

The column type comes from the field's validator:

| validator | column |
|---|---|
| `v.string()`, `v.id()`, text literals | `text` |
| `v.number()`, `v.int64()`, numeric literals | `numeric` |
| `v.boolean()` | `boolean` |
| `v.optional(x)`, `v.union(x, v.null())` | the type of `x` |
| arrays, objects, `v.record`, `v.any`, unions of different types | `jsonb` |

- A value of another type (a document written before `defineTable` changed) comes out as `NULL` in
  that column. The query does not fail.
- Column names are the field names, unchanged. In SQL, names with uppercase letters go in double
  quotes: `SELECT "createdAt" FROM tasks`.
- Vitral dates are milliseconds (`ctx.now()`): `to_timestamp("at" / 1000)`.
- A table name or field name longer than 63 bytes gets no view or column (a warning is printed when
  the views are created). Neither does a table named `_documents`.

## Security

- A reader from `vitral sql readers` only has `SELECT` on the `vitral_read` views. It cannot read
  `documents`, `api_keys`, `server_secrets`, the `auth_*` tables, or any other engine table. The
  views read `documents` as their owner, the engine's role, and filter by `sql_readers`: a role
  that is not listed there sees no rows. Reserved auth names are not given a view. See
  [auth-area.md](auth-area.md).
- Exception, the data browser only: the engine's own `NOLOGIN` role `<database>_vitral_browser`
  (`/admin/data/*`) also has `USAGE` on the engine schema and `SELECT` on the single view
  `vitral_browser_keys` (`table_name`, `id`, `tenant_id`, `version` of `documents`, no data columns, no
  `access_filter`). Only SQL the engine builds reads that view: the keyset page selects `id`, and
  `GET` of one row reads `version` in the same statement as the cell values. Cell values
  still come from the `vitral_read` views. No other role and no outside reader gets that grant.
  Never grant `documents` or any other engine table. The keys view does not apply
  `sql_readers.tenants`. If that role is ever scoped to tenants, add the filter to the view first:
  otherwise it still returns ids and tenant ids of every tenant. A database name longer than 48
  bytes makes the role name longer than 63 bytes, and the browser returns **400**
  `invalid_request`. See [data-browser.md](data-browser.md).
- The views are `security_barrier`: a function that the reader puts in its `WHERE` does not see the
  rows of other tenants.
- Its sessions default to read-only (`default_transaction_read_only`), with a `statement_timeout` of
  30 s and an `idle_in_transaction_session_timeout` of 60 s. Those are Postgres defaults
  (`USERSET`): the reader can change them in the session. What actually holds is permissions and
  the engine watcher (below). Even if it turns read-only mode off, it has no permission to write,
  cannot `EXECUTE` `lo_create` / `lo_import` / `pg_advisory_lock` (and the other `lo_*` /
  `pg_advisory_*` signatures the engine revokes from `PUBLIC`), and cannot create temporary tables.
- The SQL door only forwards a closed list of startup parameters (`user`,
  `database`, `application_name`, `client_encoding`, `DateStyle`, `TimeZone`, `extra_float_digits`,
  `IntervalStyle`, `search_path`). `options`, `statement_timeout` as a startup key, and anything
  else are rejected with a FATAL that names the parameter.
- The engine process watches reader sessions every 5 s. A reader that holds an advisory lock is
  disconnected and set to `NOLOGIN` (revoke it and create another; it is not re-enabled alone).
  An active query older than 35 s is cancelled, one older than 45 s is disconnected, and a
  transaction idle for more than 65 s is disconnected — even if the reader set its timeouts to 0.
- The password never travels in the SQL: the engine computes the SCRAM-SHA-256 verifier and Postgres
  stores that text.
- A reader without `--tenant` sees the whole deployment, including the `members` table.
  Give each agency or client its own reader with its tenants.

## When the views change

Every start-up compares a fingerprint of the scenes with the one stored on the schema
(`COMMENT ON SCHEMA`). If they match, it runs no schema statement. If they do not match, it rebuilds
all the views in one transaction and gives the readers their privileges back. With no readers there
is no schema and start-up does nothing.

A long query from a reader on a view can hold up that change. The engine waits 5 s, leaves the views
as they were, writes a warning to the log (`read-only SQL views not updated`) and starts anyway. The next start-up, or the next
`vitral sql readers create`, tries again.

## Backups and restore

`sql_readers` and the views are part of the backup. The roles are not: they belong to the Postgres
server, not to the database. After restoring on another server, `vitral sql readers list` shows them
with `role_exists = no`: revoke them and create them again. A restore on the same server leaves
everything as it was (start-up gives back the privileges that `--no-privileges` removed).

## Requirements and limits

- The engine's role needs `CREATEROLE` (to create readers) and `CREATE` on the database (for the
  schema). In the self-host Docker Compose it already has them.
- The views cover the tables with `defineTable`. For the others, use `_documents` with
  `_doc ->> 'field'`.
- There are no columns hidden per reader: the reader sees every field of the rows of its tenants.

