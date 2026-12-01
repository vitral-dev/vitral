# Data browser

Read-only pages over the `vitral_read` views. The console and the OSS dashboard share this HTTP contract. Neither one writes SQL: the engine whitelists identifiers and binds every value.

## Package UI

The screen lives in `@vitral-dev/data-browser`. `./core` is the TypeScript contract with no dependencies. `./react` is `DataBrowser` and takes a read adapter, UI slots, and an optional `writeAdapter`. `./styles.css` maps the grid onto shadcn semantic variables. The package does not depend on the console, Next, or the engine binary. Write controls render only when the app passes `writeAdapter` and `deriveCapabilities` allows the mode. Without that adapter the screen stays view-only. Mode and pending edits are not URL state. `WRITES_BACKED_BY_ENGINE` is true: `./core` builds a write batch when the catalog reports `capabilities.writes` and the app context allows it. The core does not call HTTP itself. The React screen calls `writeAdapter.writes` on Apply and, when `audit` is set, reads field names for the Activity tab.

The routes are mounted when `VITRAL_ADMIN_TOKEN` is set (16 characters or more). The dashboard session cookie is not implemented yet.

There is no `OFFSET`. Filters are AND only. `POST /admin/data/tables/{table}/writes` is mounted with the other data routes, and it stays **403** `writes_disabled` until `VITRAL_DATA_BROWSER_WRITES` is on. A browser write goes through the direct mutation path (schema, indexes, quotas, `tenantId` immutability). It does not run scene functions. See [Write contract](#write-contract).

## Execution

Each rows, row, and exact-count request runs in one transaction:

```sql
BEGIN READ ONLY;
SET LOCAL statement_timeout = '5s';  -- count 3s, one row 2s
SET LOCAL lock_timeout = '1s';
SET LOCAL ROLE "<database>_vitral_browser";
SET LOCAL search_path = "<read schema>";
-- bound parameters only
COMMIT;
```

`SQLSTATE 57014` (statement timeout) or `55P03` (lock timeout) on a page or a single row is **504** `query_timeout`. The same timeouts on an exact count are **200** with `{ "value": null, "exact": false, "capped": false }`. The same timeouts on the engine-role name lookup (`EXISTS` on `documents`) and on a catalog or count estimate are **504** `query_timeout`.

The browser role is `<database>_vitral_browser`: `NOLOGIN NOINHERIT NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS`. The engine creates it on first use (`ensure_browser`), inserts it into `sql_readers` with `tenants` NULL and `allowed_ips` `'{}'`, grants `SELECT` on the read schema, and runs `GRANT <role> TO current_user WITH INHERIT FALSE, SET TRUE`. That grant is what lets a non-superuser `CREATEROLE` engine `SET ROLE` on PostgreSQL 16 and 17: creating the role only records an admin membership with `SET` false. The role has no door comment, so the SQL door does not admit it. It is hidden from `vitral sql readers list` and `GET /admin/sql-readers`. Creating, revoking, or changing the IPs of the short name `vitral_browser` or of that exact role name is **400**, even before the role exists. A database name longer than 48 bytes makes `<database>_vitral_browser` longer than 63 bytes (Postgres's identifier limit). The data browser then returns **400** `invalid_request`.

Sorting by `id` (with or without `tenantId`, and with no other filters) is two steps in one transaction. First the engine reads the page of ids from `vitral_browser_keys` in the engine schema (`table_name`, `id`, `tenant_id`, `version` of `documents`, no data columns). The page query selects only `k.id`. That view is not `security_barrier` and has no `access_filter`, so the planner can use `documents_pkey` or `documents_tenant_id`. Then it reads the cells of those ids from the `security_barrier` read view (`id = ANY($1)`). Any other sort or filter reads that read view only. The 5 s timeout bounds it.

`_documents` does not use that two-step page. An id is not unique across tables, so an id-sorted page of `_documents` reads the read view directly. That scan, the exact count, `GET` of one row, and the keys-page SQL for the name `_documents` each add `NOT starts_with(<table column>, '_auth')` and `<>` for each exact reserved auth name (`auth_sessions`, `auth_refresh_tokens`, `auth_passwords`, `auth_verified_emails`, `auth_challenges`, `auth_signing_keys`, `auth_rate_limits`, `auth_audit`, `auth_issuer`, `auth_users`, `auth_accounts`, `auth_oauth_requests`, `auth_totp`, `auth_backup_codes`, `auth_mfa_challenges`, `auth_passkeys`, and `auth_passkey_challenges`). `table_policy` hides that same set. `vitral_read._documents` is not changed, so a SQL reader of that view still sees document rows whose table name starts with `_auth` or equals one of those names. A catalog estimate of `_documents` still uses `pg_class.reltuples` and can include those rows. An exact count does not. The engine tables themselves are not document rows; see [auth-area.md](auth-area.md).

That keys view is the exception to the outside-SQL rule in [sql-read.md](sql-read.md): the browser role, and no other role, has `USAGE` on the engine schema and `SELECT` on `vitral_browser_keys` only. It does not have `SELECT` on `documents` or any other engine table. No outside reader gets the grant. Cell values still come only from the `vitral_read` views, and only SQL the engine builds reads the keys view. The row in `sql_readers` has `tenants` NULL, so the role already sees every tenant. The keys view would keep returning ids and tenant ids of every tenant if that row were later scoped: add the filter to the view before scoping the role.

Downgrading past the engine that added `version` to `vitral_browser_keys` needs a manual step. An older `ensure_browser` runs `CREATE OR REPLACE VIEW` with the three columns `table_name`, `id`, and `tenant_id`. Postgres refuses that (`cannot drop columns from view`), and every `/admin/data/*` request then returns **500**. In the engine schema (the schema `current_schema()` returned when the view was created, usually `public`, the schema that holds `documents`), run `DROP VIEW vitral_browser_keys` before starting the older engine. Do not drop or replace `vitral_read._documents`.

The catalog (`GET /admin/data/tables`) runs as the engine role. It returns names and estimates only. Undeclared names in the catalog come from a loose index scan capped at 1,000. Opening one undeclared table does not use that list: the engine role runs `EXISTS (SELECT 1 FROM documents WHERE table_name = $1)` (names only, same as the catalog), so a table past the 1,000th name can still be browsed. Estimates use `pg_stats` on `documents.table_name` and `pg_class.reltuples`.

At most `VITRAL_DATA_BROWSER_CONCURRENCY` browse requests run at once (default 2, clamped to 1–64). Writes use a separate semaphore, `VITRAL_DATA_BROWSER_WRITE_CONCURRENCY` (default 1, same clamp). A request that waits longer than 2 seconds gets **429** `busy` with `retryAfter` 1 and a `Retry-After: 1` header. Read request bodies are at most 64 KiB; a larger body is **400** `invalid_request`. The write body limit is 1 MiB, checked before the JSON is parsed. Responses send `Cache-Control: no-store` and no CORS headers. A **500** body is `{ "error": { "code": "internal", "message": "internal error" } }` and does not include the cause. `commit_pending` is also 500. It includes `results` and says the change may already have been applied. A failed `COMMIT` is **500** `internal`, and whether that write landed is also unknown.

## Authentication

The read routes accept the admin token or a non-revoked `vak_` key (`data:read`, `data:write`, or `auth:admin`). Every other `/admin` route still accepts only the admin token ([admin.md](admin.md)). The engine is the authority: clients may pre-check, but a request is valid only if the engine accepts it.

| Credential | Reads data | Writes data | `/admin/env`, logs, keys, admin-keys, export, sql-readers | `_auth` |
|---|---|---|---|---|
| `vak_` `data:read` | Yes | No. While writes are off the route is 403 `writes_disabled`. While they are on, this scope is 403 `read_only_key` | No | This key does not see it |
| `vak_` `data:write` | Yes | Yes, when `VITRAL_DATA_BROWSER_WRITES` is on | No | This key does not see it and will not write it |
| `vak_` `auth:admin` | No: document tables are **404** `unknown_table`, `/admin/data/audit` is **403** `forbidden` | No. 403 `writes_disabled` or `read_only_key`, like `data:read` | No (`/admin/auth/*` only, see [auth-admin.md](auth-admin.md)) | Redacted view (`_auth.users`, `_auth.sessions`) when native auth is requested. No writes |
| `VITRAL_ADMIN_TOKEN` | Yes | Yes, when `VITRAL_DATA_BROWSER_WRITES` is on | Yes | Redacted view when native auth is requested. Writes are 403 `protected_table` |

- Without `VITRAL_ADMIN_TOKEN` (or with fewer than 16 characters) the routes are not mounted: **404**, same as the other `/admin` routes.
- `Authorization: Bearer <VITRAL_ADMIN_TOKEN>` or `Authorization: Bearer <vak_…>`. The scheme is the exact prefix `Bearer `. A missing, wrong, or revoked credential is **401** `unauthorized`. The admin token is compared as the SHA-256 of both sides, in constant time. A `vak_` is loaded by the SHA-256 of the secret and that digest is compared in constant time. Unknown, wrong, and revoked are the same 401. Revocation is visible on the next request: the row is not cached, and the process does not need a restart.
- `data:read` and `data:write` both allow the document read routes. `auth:admin` allows only the redacted view and its reveal. A `vtk_` server key and a JWT are **401** here. A `vak_` is **401** on `POST /api/query` and `POST /api/mutation`, because it is not a row of `api_keys`.
- A browser-looking Bearer request, or a cookie request without the CSRF header, is **403** `forbidden`. The browser check runs after the credential is accepted.
- No CORS. `Cache-Control: no-store`.
- Optional `X-Vitral-Actor` is logged (`actor=`) and copied into `admin_audit.actor`. It is not checked. The verified caller is separate: `credential=admin` for the admin token, or `credential=key:<id>` for a `vak_`. The audit row stores that caller (`key_kind`, `key_id`, `key_name`), not the header.

Mint and revoke keys with `vitral admin-keys` or `/admin/admin-keys` (admin token only). The plaintext is returned once. `admin_keys` keeps the SHA-256 and a short prefix.

## Endpoints

`{table}` is URL-encoded. It must be a catalog name, otherwise **404** `unknown_table`. A table without `defineTable` is read through `_documents` with a bound `table = $n` predicate, and is listed with `declared: false`.

| Method and path | Body | Result |
|---|---|---|
| `GET /admin/data/tables` | — | Catalog |
| `POST /admin/data/tables/{table}/rows` | `RowsRequest` | One keyset page |
| `GET /admin/data/tables/{table}/rows/{id}` | — | One full row, no truncation, cap 4 MiB |
| `POST /admin/data/tables/{table}/count` | `CountRequest` | Estimated or capped exact count |
| `POST /admin/data/tables/{table}/writes` | `WriteRequest` | One batch. See [Write contract](#write-contract) |
| `POST /admin/data/tables/{table}/reveal` | `{"id","column"}` | `{"cell": "<full email>"}`. Only `_auth.users` and `email`. See [Redacted view](#redacted-view) |
| `GET /admin/data/audit` | — | Audit page. See [Audit](#audit) |

`POST /admin/data/tables/{table}/export.csv` is not part of this contract yet.

Request bodies are at most 64 KiB. The response is capped by the page size and by truncation.

## Types

`sqlType` is `text`, `numeric`, `boolean`, or `jsonb` (see [sql-read.md](sql-read.md)). `kind` is a display hint from the validator: `string`, `id`, `number`, `int64`, `boolean`, `literal`, `union`, `array`, `object`, `record`, `any`, `null`, or `system` (`id`, `tenantId`, `table`, `_doc`).

```json
{
  "name": "ownerId",
  "sqlType": "text",
  "kind": "id",
  "refTable": "users",
  "optional": false,
  "system": false,
  "sortable": true,
  "filterOps": ["eq", "neq", "gt", "gte", "lt", "lte", "in", "contains", "starts_with", "is_null", "not_null"],
  "hiddenByDefault": false
}
```

`refTable` is present only for `v.id("users")`. `sortable` is false for `jsonb`. `hiddenByDefault` is true for `_doc` on a declared table.

`GET /admin/data/tables` returns:

```json
{
  "tables": [{
    "name": "deals",
    "declared": true,
    "strict": true,
    "columns": [],
    "indexes": [{ "name": "by_owner", "fields": ["ownerId"] }],
    "estimatedRows": 340,
    "access": "normal"
  }],
  "skipped": [],
  "serverTime": "2026-11-12T00:00:00Z",
  "capabilities": { "writes": false, "writeOps": [], "version": true }
}
```

`strict` and `estimatedRows` are `null` when the table is not declared or the estimate is unknown. `skipped` is the list `plan_views` already returns (names longer than 63 bytes), with hidden names removed. A name that `table_policy` classifies as hidden is omitted from `tables` and does not appear in `skipped`, including a declared `_auth…` name longer than 63 bytes. Estimates are rough: every table shares one heap, so the UI shows them as "≈".

`access` is `hidden`, `read_only`, `redacted`, or `normal`. This engine omits `hidden` (a read of that name is **404** `unknown_table`). `members` is `read_only` even when it has no `defineTable`. So is every other table a loaded function names for authorization. `access: { member: { table } }` protects that string. `"member"`, `"admin"` and `{ role }` protect `members`, which is what they read when no other table is named. The set is taken from the registry on each catalog and each write. It is not cached. A reload that changes the loaded functions changes the set on the next check, including the check inside the write transaction. Matching is exact (`==`): `Team`, `members `, and a different Unicode form of the same letters are other tables. A `ctx.auth.requireMember(tenant, { table })` that appears only inside a handler is not part of the loaded access config, so that table stays writable. So is every table whose `defineTable` passes `protected: true` (the org library declares `orgs`, `orgs_invitations`, `orgs_audit`): it is `read_only` and every write is **403** `protected_table`, for a `data:write` key and for the admin token. A later `defineTable` of the same name without the flag does not drop it. `_documents` is `read_only` in the catalog so the UI locks writes. A write to that name is still **400** `invalid_request` (`cannot write to _documents`), not **403** `protected_table`, unless a loaded function names `_documents` itself as its authorization table (then the write is **403** `protected_table`). A name that starts with `_auth` (case-sensitive: `_auth`, `_auth.passwords`, `_authSessions`) is hidden, even when a function names it as its authorization table; `_auth.users` and `_auth.sessions` are the only exceptions. `redacted` is emitted for exactly two names, `_auth.users` and `_auth.sessions`, checked before the hidden prefix; every other `_auth*` name stays hidden. See [Redacted view](#redacted-view). Everything else is `normal`.

`capabilities.writes` is true only while `VITRAL_DATA_BROWSER_WRITES` is on (`1`, `true`, `on`, or `yes`). Then `writeOps` is `patch`, `insert`, `delete`, `replace`. Otherwise `writes` is false and `writeOps` is empty. `version` is true because `GET` of one row returns `version`. Older engines omit `access` and `capabilities`.

## Rows

```json
{
  "filters": [],
  "sort": { "column": "id", "dir": "asc" },
  "tenantId": "acme",
  "limit": 100,
  "cursor": "<opaque>",
  "columns": ["id", "title"]
}
```

| Field | Rule |
|---|---|
| `filters` | AND only. Default `[]`. At most 10 |
| `sort` | Default `{ "column": "id", "dir": "asc" }`. `id` is always the tiebreaker, in the same direction. `jsonb` cannot be sorted |
| `tenantId` | Shorthand for `tenantId eq`. Index-backed. Combined with `filters` with AND |
| `limit` | `50`, `100` (default), `250`, or `500`. Anything else is **400** |
| `cursor` | Opaque. Omit it for the first page. It is not a signed credential |
| `columns` | Projection. Default: every column that is not `hiddenByDefault`. Unknown or repeated names are **400** |

The response:

```json
{
  "columns": ["title", "amount", "meta", "notes"],
  "rows": [{
    "id": "s01h…",
    "cells": [
      "hello",
      { "t": "num", "v": "9007199254740993" },
      { "t": "json", "v": { "n": 1 } },
      { "t": "trunc", "preview": "abcd", "bytes": 48000, "sqlType": "text" }
    ]
  }],
  "nextCursor": null,
  "elapsedMs": 12
}
```

`nextCursor` is `null` when the page is the last one. The query reads `limit + 1` rows and returns at most `limit`.

### Cells

| JSON | When |
|---|---|
| `null` | SQL NULL, and jsonb `'null'` |
| `"…"` | text at most 10 240 bytes. `id` is the full value and is never truncated |
| `true` / `false` | boolean |
| `{ "t": "num", "v": "<decimal>" }` | numeric. `v` is a string so int64 is not rounded |
| `{ "t": "json", "v": <any> }` | jsonb whose text form is at most 10 240 bytes |
| `{ "t": "trunc", "preview", "bytes", "sqlType" }` | text other than `id`, or jsonb, over 10 240 bytes. `preview` is the first 10 240 characters. `bytes` is the size of the value as text |
| `{ "t": "masked", "kind": "email", "preview" }` | Only in the redacted view (`_auth.users.email`). `preview` is `a•••@e•••.com` (`mask_email`, the same rule as the UI's `partialEmail`; `contract/fixtures/mask-email.json` pins both). `preview` is absent when the address has no email shape |

`GET …/rows/{id}` returns the full row (`values` is the document, `bytes` is its size, `version` is the integer stored on the row) up to 4 MiB. `version` and the document are one statement: the read view is joined to `vitral_browser_keys` on `id` and `table_name`, and the select list ends with `k.version`. Above 4 MiB: **413** `row_too_large`. Unknown id: **404** `row_not_found`. On `_documents` the same id in more than one table is **400** `invalid_request`: the id is not unique there. That join matches `k.table_name` to the row's `table` column, so the extra row is still visible. A declared table, and an undeclared table read with its own name, filter to one `table_name`, so the primary key keeps the id unique.

## Filters

The column must be a view column, exact match. It is quoted only after that check. Values are always `$n` parameters. `neq` is `IS DISTINCT FROM`, so a NULL cell is distinct from the value.

| sqlType | Operators | Bound SQL |
|---|---|---|
| `text` | `eq` `neq` `gt` `gte` `lt` `lte` `in` `contains` `starts_with` `is_null` `not_null` | `c = $1`; `c IS DISTINCT FROM $1`; `c = ANY($1::text[])`; `contains` is `c ILIKE '%' \|\| $1 \|\| '%' ESCAPE '\'`; `starts_with` is `c LIKE $1 \|\| '%' ESCAPE '\'` |
| `numeric` | `eq` `neq` `gt` `gte` `lt` `lte` `in` `is_null` `not_null` | `c = $1::numeric`. The value is a JSON number or a string matching `^-?\d+(\.\d+)?([eE][-+]?\d+)?$`. Send int64 as a string |
| `boolean` | `is_true` `is_false` `is_null` `not_null` | `c IS TRUE`, `c IS FALSE`, `c IS NULL`, `c IS NOT NULL` |
| `jsonb` | `is_null` `not_null` | `c IS NULL OR c = 'null'::jsonb`, and the negation |

`in` takes an array of at most 100 items. `is_null`, `not_null`, `is_true`, and `is_false` take no value. A value longer than 1 KiB (1024 bytes, each `in` item included) is `value_too_long`.

`contains` and `starts_with` escape `\`, `%`, and `_` in the value before binding, so the wildcards are only the ones the engine adds.

Sortable columns are `text`, `numeric`, and `boolean`. NULLs sort `NULLS LAST` on `asc` and `NULLS FIRST` on `desc`. The next page is a keyset on `(sort value, id)`, not an offset. Sorting by `id` (the default), with or without `tenantId`, is index-backed. Any other sort reads the whole table and can hit the statement timeout.

A text sort value stored in the cursor is at most 8192 bytes. If the row that would open the next page has a longer value, the response is **422** `sort_value_too_long`. The server defines that condition. It is not `cursor_invalid`. Numeric and boolean sort values are not capped. `id` is never truncated.

## Count

```json
{ "filters": [], "tenantId": "acme", "mode": "estimate" }
```

`mode` is `estimate` or `exact`.

```json
{ "value": 100000, "exact": true, "capped": true }
```

| Mode | Behavior |
|---|---|
| `estimate` without filters and without `tenantId` | Rough catalog estimate. `exact` is false |
| `estimate` with filters or with `tenantId` | No estimate. `value` is null. `tenantId` counts as a filter |
| `exact` | `count(*)` over a subquery capped at 100 001 rows. `value` is at most 100 000. `capped` is true when the cap was hit. On timeout, `value` is null |

## Cursor

Not signed. It carries no authority. It is base64url (no padding) of:

```json
{ "v": 1, "t": "<table>", "s": ["<column>", "asc"], "f": "<16 hex>", "k": "<sort value>", "id": "<last id>" }
```

`f` is the first 16 lowercase hex characters of SHA-256 over the canonical JSON of `{ "filters", "tenantId" }` (keys sorted, `tenantId` null when omitted, filter `value` null when omitted). `k` is a string, a boolean, or `null`. A numeric sort value is the decimal string, so `9007199254740993` does not become a JSON number.

On read, `t`, `s`, and `f` must match this request or the response is **400** `cursor_mismatch`. `k` is checked again against the column's `sqlType` and bound as a parameter. When the sort column is `id`, `k` is that same id. If it differs, the response is **400** `cursor_invalid`. A cursor that is empty, not base64url JSON, the wrong version, or bigger than 32 KiB (32768 bytes) is **400** `cursor_invalid`. 32 KiB fits an 8192-byte sort value after JSON escaping and base64url. The request body limit stays 64 KiB.

## Errors

```json
{ "error": { "code": "unknown_column", "message": "unknown column: secret", "retryAfter": 1 } }
```

`retryAfter` is only set for `busy` (seconds). That response also sends the header `Retry-After: 1`. `message` is not a stable API. Translate by `code`.

| HTTP | `code` |
|---|---|
| 400 | `invalid_request`, `unknown_column`, `operator_not_allowed`, `too_many_filters`, `value_too_long`, `cursor_invalid`, `cursor_mismatch`, `schema_violation`, `immutable_field`, `too_many_ops` |
| 401 | `unauthorized` |
| 403 | `forbidden`, `read_only_key`, `writes_disabled`, `protected_table` |
| 404 | `unknown_table`, `row_not_found`, `not_enabled` |
| 409 | `version_conflict`, `already_exists`, `conflict_retry` |
| 413 | `row_too_large` |
| 422 | `sort_value_too_long` |
| 429 | `busy` |
| 500 | `commit_pending` |
| 504 | `query_timeout` |

Anything else is **500** `{ "error": { "code": "internal", "message": "internal error" } }`. The cause stays in the engine log. Filter values are not logged and are not stored in audit. `commit_pending` includes `results` and says the change may already have been applied. A failed `COMMIT` is `internal`, and whether that write landed is also unknown.

## Limits

| Limit | Value |
|---|---|
| Filters | 10 |
| Value | 1 KiB (1024 bytes) |
| `in` list | 100 items |
| Page sizes | 50, 100, 250, 500 |
| Truncation | 10 240 bytes |
| Cursor | 32 KiB (32768 bytes). Fits an 8192-byte sort value after JSON escaping and base64url |
| Sort value in the cursor | 8192 bytes. Longer text is **422** `sort_value_too_long` |
| Exact count | 100 000 (`LIMIT 100001` in the subquery) |
| Full row | 4 MiB |
| Request body (reads) | 64 KiB |
| Write batch | 500 operations, body 1 MiB. See [Write contract](#write-contract) |
| Database name | 48 bytes, so `<database>_vitral_browser` fits in 63. Longer is **400** `invalid_request` |

## Redacted view

Auth admin adds two tables that are not documents: `_auth.users` and `_auth.sessions`. The engine builds them from its `auth_*` tables with its own role, in a read-only transaction, and selects only the columns below. No hash, PHC, ciphertext, token, code, passkey public key, credential id, refresh row, challenge, or signing key is ever selected.

- **Who.** An `auth:admin` key or the admin token, and only when `auth.config.json` requests native auth (`native.applicationID`). A `data:*` key gets **404** `unknown_table` for these names, the same as a hidden table, and does not see them in the catalog. The design reserves this view for an owner or admin: factor and session inventory is account-security data.
- **Catalog.** Both entries are appended after the document tables, with `access: "redacted"`, `declared: false`, `strict: null`, `indexes: []`, `estimatedRows: null`. An `auth:admin` key sees only these two entries.
- **`_auth.users` columns:** `id`, `email` (masked cell, the first verified address), `emailCount`, `passwordKind` (`argon2id`, `scrypt`, `other`, or null), `providers` (json array), `totp` (`pending`, `active`, or null), `backupCodesLeft`, `passkeyCount`, `activeSessions`, `disabledAt`, `importedAt`, `lastSignInAt`. A user is any id in `auth_verified_emails`, `auth_passwords`, `auth_accounts`, or `auth_users`.
- **`_auth.sessions` columns:** `id`, `userId`, `createdAt`, `expiresAt`, `revokedAt`, `lastUsedAt` (latest `last_used` of its refresh rows), `state` (`active`, `revoked`, or `expired`).
- **Rows.** Sort only on `id` (asc or desc). Filters: only `eq` on `id`, and on `userId` for sessions, with a string, once per column. Any other filter, any other sort, or a `tenantId` is **400** `invalid_request`. `columns` may pick a subset. The cursor is this view's own opaque base64url; a cursor from another sort or filter is **400** `cursor_mismatch`.
- **Row.** `GET …/rows/{id}` returns `values` with the masked preview string (not a cell), `tenantId: ""`, `bytes: 0`, and `version: 0`. A redacted row is never editable.
- **A `userId` with `@`.** The admin rule ([auth-admin.md](auth-admin.md#a-userid-that-contains-)) applies here too. The `_auth.users` `id` cell and the `_auth.sessions` `userId` cell of such an id are `{ "t": "masked", "kind": "email", "preview" }` (`•••` when the id is not email-shaped), and `values` in `GET …/rows/{id}` carry that preview. The row id of such a user (`rows[].id`, the cursor, and `id` in `GET …/rows/{id}`) is an opaque handle (`~u.…`), stable for one id and one `VITRAL_MASTER_KEY`. It is the same value as `userRef` in the `/admin/auth/*` responses, so either side can open the user the other one lists. The `eq` filters on `id` and `userId`, `GET …/rows/{id}`, and reveal accept either the handle or the raw id. Reveal still serves only `email`: a reveal of the masked `id` or `userId` cell is **400** `invalid_request`.
- **Count.** Exact in both modes, capped at 100 000 like the other exact counts.
- **Writes.** **403** `protected_table` for the admin token. An `auth:admin` key is **403** `read_only_key` first (or `writes_disabled` while the switch is off).
- **Reveal.** `POST /admin/data/tables/_auth.users/reveal` with `{"id": "<userId>", "column": "email"}` returns `{"cell": "<first verified address>"}` (`null` when the user has none). Any other table, column, or field is **400** `invalid_request`; an unknown user is **404** `row_not_found`. The engine writes `auth_audit` `admin_action` `{actor, key_id?, action: "reveal_email", count, via: "data_browser"}` **before** it answers. If that insert fails the answer is 500 and no address is returned. Every reveal response, including axum's **405** for a wrong method, carries `Cache-Control: no-store`. The UI's optional `adapter.reveal({table,id,column})` maps to this route. There is no rate limit on reveal; the audit trail is the control.

`ui/data-browser` renders these tables view-only: masked cells and `canReveal` already exist there.

## Shared fixtures

`ui/data-browser/contract/fixtures/*.json` is the shared request and response corpus. The Rust types deserialize every request fixture and round-trip every response fixture. `@vitral-dev/data-browser` (`ui/data-browser`) reads the same files. `bun test` in that directory checks the guards. Install first with `bun install --frozen-lockfile` (`ui/data-browser/bun.lock`). The React tests need that install. The core guards do not import React.

## Package

`@vitral-dev/data-browser` (`ui/data-browser`) is the TypeScript core for this contract. It also carries client-only behavior the engine does not serve. The catalog's `capabilities.writes` is true only when the engine has the write switch on. Older engines omit `capabilities` and `access`, and the helper stays view-only in that case too. `WRITES_BACKED_BY_ENGINE` is true. `deriveCapabilities` enables edits only when `capabilities.writes` is true and the app context allows them. The React screen renders those controls when the app passes `writeAdapter` (`writes`, optional `audit`). `./core` builds the batch, the review diff, and the compensating undo. The engine assigns insert ids and rejects a client `id`, so undo of a delete does not re-insert the same id. `undoOf` is not a field of the write body; the route stores `undo_of` as null until it reads that value. Decimal fields stay decimal text in the tray and become JSON numbers on the wire: `int64` within ±(2^53−1), and `number` only when the decimal round-trips through IEEE-754. A stored value is numeric only when hydration recorded it in `decimals`. Masking, including emails, will be applied by the console server before the response. A top-level field whose value contains a mask at any depth is masked too, and Edit as JSON, duplicate, and undo do not write that mask text back. The masked cell (`{t:"masked"}`) is an engine cell only in the redacted view; document tables return the cells documented above. The URL codec stores `table`, `sort`, `f`, `tenant`, `row`, `size`, `tab`, and `pane`. It does not store mode or pending edits.

## Write contract

`POST /admin/data/tables/{table}/writes` is mounted when `VITRAL_ADMIN_TOKEN` is set. It returns **403** `writes_disabled` unless `VITRAL_DATA_BROWSER_WRITES` is on. The admin token or a non-revoked `vak_` with `data:write` may call it. A `data:read` key is **403** `read_only_key`. The switch is checked before the scope, so a read key also sees `writes_disabled` while the switch is off. Inside the write transaction the engine runs `SELECT id FROM admin_keys WHERE id = $1 AND revoked_at IS NULL FOR SHARE` for a `vak_`. A revoke that commits first rolls the write back (**401**). The admin token has no key row, so it skips that lock.

A browser write does not run scene functions, jobs, or `ctx.auth`. It does run schema checks, indexes, search, vector sync, quotas, and `tenantId` immutability. Subscribers wake the same way they do for any other commit.

The pure check in `src/databrowse_write.rs` still returns **404** `unknown_table` for a hidden name and **400** `invalid_request` for `_documents`. The HTTP route returns **403** `protected_table` for hidden names (`_auth*`) and for every protected table (`members`, each authorization table from the loaded access config, and each `defineTable(…, { protected: true })`), even when the batch is otherwise invalid. `_documents` stays **400** `invalid_request` (`cannot write to _documents`), not **403** `protected_table`, unless that name is itself an authorization table. That check runs after the body-size check and after JSON parsing. The route reads the registry for that request. The direct write path checks the same policy again on the registry locked inside the transaction, so a reload between the two cannot leave a protected table writable.

`POST /admin/data/tables/{table}/writes`

```json
{ "ops": [
  { "op": "patch", "id": "deal-1", "expectedVersion": 7, "set": { "status": "lost" }, "unset": ["note"] },
  { "op": "insert", "document": { "tenantId": "acme", "title": "new" } },
  { "op": "delete", "id": "deal-old", "expectedVersion": 3 },
  { "op": "delete", "id": "deal-gone" },
  { "op": "replace", "id": "deal-rep", "expectedVersion": 2, "document": { "title": "reemplazo", "status": "open" } }
]}
```

At most 500 operations. The body is at most 1 MiB. Read bodies stay at 64 KiB. The browser does not create tables or change schema.

```json
{
  "results": [
    { "id": "deal-1", "version": 8 },
    { "id": "deal-new", "version": 1 },
    { "id": "deal-old", "version": 3 },
    { "id": "deal-gone", "version": 4 },
    { "id": "deal-rep", "version": 3 }
  ],
  "commit": 4812,
  "auditId": "w2-audit-4812"
}
```

`version` on each result: `1` for an insert; the stored version after a patch or replace (`expectedVersion + 1` when the write lands); the version of the row that was removed for a delete. `auditId` is the id of the first `admin_audit` row in request order. The response `commit` is `commits.num`, the public number subscriptions already see. `admin_audit.commit` stores `commits.id`, written in the same transaction, before the sequencer assigns `num`. `GET /admin/data/audit` joins `commits` and returns `COALESCE(commits.num, admin_audit.commit)` as `commit`.

Checked now, before any database write. This list is the pure check in `validate_write`. The HTTP route returns **403** `protected_table` for a hidden name (`_auth*`) and for every protected table (`members`, each authorization table from the loaded access config, and each `defineTable(…, { protected: true })`) before the list, after the body-size check and JSON parsing. `_documents` stays step 4 (400, not 403) unless a function names it for authorization.

| Order | Condition | Code |
|---|---|---|
| 1 | Body over 1 MiB | 400 `invalid_request` |
| 2 | Hidden table (`_auth*`), even when the batch has more than 500 ops | 404 `unknown_table` |
| 3 | `read_only` or `redacted` (`members`, each authorization table from the loaded access config, even undeclared, and each `defineTable(…, { protected: true })`), even when the batch has more than 500 ops | 403 `protected_table` |
| 4 | `_documents` | 400 `invalid_request` |
| 5 | A NUL byte in an id, a field name, or a JSON string | 400 `invalid_request` |
| 6 | Empty `ops` | 400 `invalid_request` |
| 7 | More than 500 ops | 400 `too_many_ops` |
| 8 | Each op | below |

Per operation:

- An undeclared table accepts `delete` only. `insert`, `patch`, and `replace` are 400 `invalid_request`, before field checks. The direct write path repeats this check.
- `expectedVersion` is required on `patch` and `replace`, optional on `delete`, and must be 1 or more when it is present.
- `id` and `tenantId` are immutable. An insert must not carry `id`. The engine assigns the id with the same ULID generator as `ctx.newId`. The pure check requires `tenantId` as a non-empty string with no control characters, or the code is 400 `schema_violation` with `path` `tenantId`. A whitespace-only `tenantId` passes that pure check. The route, and the direct write path, also require 1–64 characters of `[A-Za-z0-9_.-]`, the same rule as `vitral keys create --tenant`. A value outside that set is 400 `schema_violation` with `path` `tenantId`. A NUL in that string is the earlier `invalid_request`, not `schema_violation`.
- Ids on `patch`, `delete`, and `replace` must be non-empty and must not repeat inside the batch. Two inserts are allowed: the client does not send their ids. A newline inside an id is allowed.
- A patch has to change something: `set`, `unset`, or both. The two lists must not name the same field, and must not name `id` or `tenantId`. A bad field name (empty, longer than 63 bytes, or a control character) is `schema_violation`. Dots and spaces are allowed: they are JSON keys.
- `replace` is 400 `invalid_request` when the table has a vector index, before the other replace field checks. The flag comes from the registry, not from a hard-coded table name.
- Full `check_schema` runs inside the write. A failure is 400 `schema_violation`. `path` is the field name taken from the validator message (`missing field`, `undeclared field`, or `table.field:`).

The route also returns codes the pure check does not: 403 `read_only_key`, 403 `writes_disabled`, 403 `protected_table` for hidden tables (`_auth*`) and for every protected table (`members`, each authorization table from the loaded access config, and each `defineTable(…, { protected: true })`), 409 `version_conflict` (`opIndex`, `currentVersion`), 409 `already_exists` (a duplicate id, including SQLSTATE `23505`), 409 `conflict_retry` after eight serialization retries, 504 `query_timeout` (`57014` or `55P03` from statements in the write transaction, `statement_timeout` 5s and `lock_timeout` 1s). A `lock_timeout` while `write_commit` waits on the tenant advisory lock is **500** `internal`: that wait uses the shared mutation path, which does not map `55P03` to `query_timeout`. Ops are locked in id order so two batches do not deadlock. A batch is all or nothing: one bad op writes nothing, leaves no audit row, and leaves no commit.

If the transaction committed and assigning `commits.num` then failed, the response is **500** `commit_pending` with `results`, `auditId`, and the message `the change may already have been applied`. The rows may already be visible. A normal **500** stays `{ "error": { "code": "internal", "message": "internal error" } }` and does not include Postgres or sqlx text.

`schema_violation` carries `path`. `version_conflict` carries `opIndex` and `currentVersion`. The other write errors omit those fields. `message` stays Spanish and is not a stable API.

### Audit

Each op inserts one `admin_audit` row in the same transaction, before `COMMIT`. Columns: `id`, `at`, `key_kind` (`admin_token` or `vak`), `key_id`, `key_name`, `actor`, `action` (`insert`, `patch`, `replace`, `delete`), `table_name`, `doc_id`, `tenant_id`, `version_before`, `version_after`, `commit` (`commits.id`), `fields` (field names only, never values), `undo_of` (null until a later undo). Insert field names are the keys the client sent, not the generated id. Patch names are `set` keys plus `unset` names. Replace names are the document keys. Delete stores an empty list. `version_before` / `version_after` are null/1 for an insert, the previous version and the new one for a patch or replace, and the removed version/null for a delete.

`X-Vitral-Actor` is copied into `actor` after control characters and whitespace become `_` and the text is cut at 80 characters. It is not authenticated. A missing header stores null. A value that is not visible ASCII (including any non-ASCII character) also stores null, because the header is read with `to_str`. `at` is `now()` at the start of the write transaction, not the commit time.

`GET /admin/data/audit` accepts the admin token or a non-revoked `vak_` with a data scope (`data:read` is enough). An `auth:admin` key is **403** `forbidden`: this audit is about documents; the auth audit is `GET /admin/auth/audit`. The credential is checked before the query string is parsed, so a request with no credential does not get the parser's plain-text 400. Query params: `table`, `docId`, `limit` (default 50, maximum 100), `cursor`. Pages are keyset `(at, id)` descending. The cursor is opaque base64url of the microsecond timestamp, a newline, and the id. The response is `{ "rows": [ … ], "nextCursor": "…" }` and never includes document values. Rows older than 90 days are deleted by the hourly sweeper.
