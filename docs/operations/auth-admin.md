# Auth admin API

`/admin/auth/*` lists and administers the users of native auth: users,
sessions, revoke, disable, enable, reveal an email, replace a compromised signing key, read the
auth audit, and import. The
routes live in `src/auth_admin.rs`. `auth_admin::ROUTES` is the one list the router mounts
from, and `tests/it_auth/auth_admin_secrets.rs` fails if a listed route has no case there.

No route returns a password hash, a PHC string, a TOTP secret or its ciphertext, a backup
code or its hash, a refresh token or its hash, an MFA token, a challenge, an OAuth state,
verifier or nonce, a passkey credential id or public key, the signing key, or any key
plaintext. Email addresses are masked (`a•••@e•••.com`) everywhere except the two reveal
routes ([reveal-email](#routes) here and the Data Browser reveal in
[data-browser.md](data-browser.md#redacted-view)), and each reveal is audited before it
answers.

## Credential

| Credential | `/admin/auth/*` |
|---|---|
| `VITRAL_ADMIN_TOKEN` | Yes |
| `vak_` with `auth:admin` | Yes |
| `vak_` with `data:read` or `data:write` | **403** `insufficient_scope` |
| `vtk_` (project-wide or `--tenant`) | **401** `unauthorized` |
| A JWT, including a native access token | **401** `unauthorized` |
| A missing, wrong, or revoked credential | **401** `unauthorized` (`WWW-Authenticate: Bearer`) |

- `auth:admin` is a scope of `admin_keys`. A key holds exactly one scope, so a console that
  browses documents and administers users holds two keys. `auth:admin` never grants a
  document write: Data Browser writes still require `data:write`, and the key sees no
  document table. Mint it with `vitral admin-keys create <name> --scope auth:admin` or
  `POST /admin/admin-keys {"name","scope":"auth:admin"}` (admin token only). A `vak_` cannot
  mint keys.
- `admin_keys` has no tenant column, so every `vak_` is project-wide. A key limited to one
  tenant is a `vtk_` and never passes here.
- A browser-looking request (`Origin`, `Sec-Fetch-Mode: cors` or `navigate`, or a
  `Sec-Fetch-Site` other than `none`) is **403** `forbidden`, checked after the credential.
  There is no CORS, and `allowedOrigins` does not apply. Every response carries
  `Cache-Control: no-store`: a layer on the `/admin/auth/*` routes sets it, so it also covers
  axum's **405** for a wrong method on a listed path. A path under `/admin/auth/` that is not in
  `ROUTES` (also a nested one, such as `/admin/auth/users/{userId}/x`) hits a catch-all
  route (`auth_admin::UNKNOWN_ROUTE`, `/admin/auth/{*rest}`) inside the same layer: the same
  empty **404** as the server's fallback, with `no-store`, and no credential check. A listed
  route always wins over the catch-all. A 404 outside `/admin/auth/` is unchanged (with axum
  0.8 it also happens to carry `no-store`, because the layer wraps the default fallback that
  the merge keeps; `/admin/auth/` does not rely on that).
- Without `VITRAL_ADMIN_TOKEN` (or with fewer than 16 characters) the routes are not mounted:
  **404**. The token, `VITRAL_MASTER_KEY` and `VITRAL_AUTH_IMPORT` are read once at boot:
  changing one takes a restart.
- With native auth off (no `native.applicationID`, or no `VITRAL_MASTER_KEY`), every route is
  **400** `native_off` (`native auth is off`), after the credential check.
- There is no other switch for reading, revoking, disabling, or revealing: minting an
  `auth:admin` key is the opt-in. `VITRAL_AUTH_IMPORT` gates only the HTTP import.
- These routes do not use `auth_rate_limits` (those are end-user buckets). The caps are the
  page limits, the single-flight import with its upload bound, and the Data Browser semaphore
  for the redacted view.

## Errors

The body is `{"error":{"code","message"}}`, the Data Browser shape. The message is Spanish
and informative; clients branch on `code`.

| Code | Status | When |
|---|---|---|
| `unauthorized` | 401 | Missing, wrong, revoked, or wrong-family credential |
| `insufficient_scope` | 403 | A `vak_` with a data scope |
| `forbidden` | 403 | Browser-looking request |
| `native_off` | 400 | Native auth is not active |
| `invalid_request` | 400 | A bad `userId` / `sessionId`, an unknown or repeated query parameter, a value out of range, a body other than empty or `{}` |
| `invalid_cursor` | 400 | A malformed users cursor |
| `not_found` | 404 | Unknown user or session |
| `payload_too_large` | 413 | Body over the cap |
| `body_timeout` | 408 | The import body did not arrive within 120 s |
| `import_disabled` | 403 | `VITRAL_AUTH_IMPORT` is off |
| `busy` | 429 | Another HTTP import is running in this process |
| `uploads_busy` | 429 | Two import bodies are already being read in this process; this body was not read |
| `import_running` | 409 | Another import (CLI, HTTP, or another process) holds the run lock |
| `unsupported_format` | 400 | The import header is not v1 |
| `too_many_records` | 400 | More than 100 000 import records |
| `internal` | 500 | `internal error`; the cause stays out of the response and the log line |

`{userId}` and `{sessionId}` are URL-encoded path segments. `{userId}` is the raw id or its
`userRef` handle (below). `userId` is 1–256 characters with no whitespace or control
characters (the session rule). `sessionId` is 1–128 of
`[A-Za-z0-9_-]`.

### A `userId` that contains `@`

An app may use the email address as its user id. No admin response returns such an id raw:
not the users list or detail, not the audit read, not the redacted Data Browser view, and not
the import report. It is one rule in one helper (`auth_admin::user_id_hidden`: the id
contains `@`).

- In JSON, `userId` is `null`, `userIdMasked` holds the email mask (`a•••@e•••.com`, or
  `•••` when the id is not email-shaped), and `userRef` holds the opaque handle described
  below. `userIdMasked` and `userRef` are present only for such an id, in the users list, the
  lookup, the detail, and the audit read. A visible id has no `userRef`: its `userId` already
  works in a path. A client opens any user with `userId ?? userRef`.
- The import report omits `userId` for such an id (see [auth-import.md](auth-import.md#report)).
- A users-list cursor that has to point at such an id carries an opaque handle (`~u.` plus
  base64url of a ChaCha20-Poly1305 ciphertext under a key derived from `VITRAL_MASTER_KEY`),
  not the id. The same handle is the row id of that user in the redacted Data Browser view
  ([data-browser.md](data-browser.md#redacted-view)). The handle is stable for one id and one
  master key; without a master key it is per process.
- Every route that takes a user id accepts either the raw id or the handle:
  `GET /admin/auth/users/{userId}`, its sessions, revoke-all, disable, enable, and
  reveal-email, and `?userId=` on the users list and the audit. One helper
  (`auth_admin::user_input`) opens the handle for all of them. A handle that does not decrypt
  (forged, altered, or from another master key) is treated as a raw id, so it is a **404**
  `not_found` unless a user really has that id. The response does not repeat the raw id.

## Routes

`UserSummary`:

```json
{ "userId": "u1", "email": "a•••@e•••.com", "emailCount": 1, "passwordKind": "scrypt",
  "providers": ["github", "google"], "totp": "active", "backupCodesLeft": 0, "passkeyCount": 1,
  "activeSessions": 2, "disabledAt": null, "importedAt": "…", "lastSignInAt": "…" }
```

- A user is any `user_id` in `auth_verified_emails`, `auth_passwords`, `auth_accounts`, or
  `auth_users`. There is no users table.
- `email` is the first verified address (by `verified_at`, then address), masked; `null` when
  the user has none.
- `passwordKind` is `argon2id`, `scrypt`, `other`, or `null`. The PHC never leaves SQL.
- `totp` is `pending`, `active`, or `null`. `lastSignInAt` is the latest `sign_in_success`
  audit row, so it is bounded by the 90-day audit retention.
- Times are RFC 3339 UTC with milliseconds.

| Method and path | Request | Response | `auth_audit` |
|---|---|---|---|
| `GET /admin/auth/users?limit=50&cursor=&email=&userId=` | `limit` 1–200 (50). `email` (**deprecated**, use the lookup below) is an exact match after the sign-in normalization (trim, lowercase). `userId` is an exact match. | `{users:[UserSummary], nextCursor}`. Order is `user_id COLLATE "C"`. The cursor is opaque base64url of `{"after":"<userId>"}` (a handle for an id with `@`); a concurrent insert before the cursor does not shift the next page. | none; with `email`, `admin_action {action:"lookup_email", found, input:"query", via:"admin_api"}`, written **before** the response |
| `POST /admin/auth/users/lookup` | `{"email": "..."}`, nothing else (4 KiB). Same normalization and exact match. No query string. | `{users:[UserSummary], nextCursor: null}`: at most one user, masked like the list | `admin_action {action:"lookup_email", found, input:"body", via:"admin_api"}` with that user's id (none when not found), written **before** the response. If that insert fails, 500 and no user. `meta` never holds the address. |
| `GET /admin/auth/users/{userId}` | — | UserSummary plus `emails:[{email (masked), verifiedAt}]`, `accounts:[{provider, providerAccountId, linkedAt}]`, `totpDetail:{status, confirmedAt, lastUsedAt}` or `null` (`lastUsedAt` is the start of `last_used_counter`'s 30 s step), `backupCodes:{total, unused}`, `passkeys:[{id, name, rpId, transports, createdAt}]` (no `credential_id`, `public_key`, or `counter`). | none |
| `GET /admin/auth/users/{userId}/sessions?includeRevoked=false` | `includeRevoked` is `true` or `false`. | `{sessions:[{id, createdAt, expiresAt, revokedAt, lastUsedAt, state}]}`, newest first, at most 200. `lastUsedAt` is the latest `last_used` of the session's refresh rows. `state` is `active`, `revoked`, or `expired`. | none |
| `POST /admin/auth/sessions/{sessionId}/revoke` | empty or `{}` | `{revoked: true}`, or `false` if it was already revoked. | `revocation` (when it changed) plus `admin_action {action:"session_revoke"}` |
| `POST /admin/auth/users/{userId}/sessions/revoke` | empty or `{}` | `{revoked: n}` | n × `revocation`, plus `admin_action {action:"sessions_revoke_all", count:n}` |
| `POST /admin/auth/users/{userId}/disable` | empty or `{}` | `{disabledAt, revokedSessions: n}` | n × `revocation`, plus `admin_action {action:"user_disable", count:n}` |
| `POST /admin/auth/users/{userId}/enable` | empty or `{}` | `{disabledAt: null}`. Sessions are not brought back. | `admin_action {action:"user_enable"}` |
| `POST /admin/auth/users/{userId}/reveal-email` | empty or `{}` | `{emails:["ana@x.com", …]}` in `verified_at` order | `admin_action {action:"reveal_email", count:n, via:"admin_api"}`, written **before** the response. If that insert fails, 500 and no address. |
| `POST /admin/auth/keys/emergency-rotate` | empty or `{}` | `{kid, previousKid, revokedSessions: n}`. See [Emergency key rotation](#emergency-key-rotation). | n × `revocation {reason:"emergency_rotation"}`, `admin_action {action:"keys_emergency_rotate", count:n}`, and `key_rotation {mode:"emergency", count:n, kid, previous_kid}` with the actor |
| `GET /admin/auth/audit?userId=&event=&before=&limit=100` | `event` is one of `sign_in_success`, `sign_in_failure`, `password_change`, `factor_add`, `factor_remove`, `revocation`, `key_rotation`, `admin_action`, `import`. `before` is a row id. `limit` 1–500 (100). | `{events:[{id, at, event, userId, sessionId, meta}], nextBefore}`, newest first. `meta` was sanitized when written. | none |
| `POST /admin/auth/import?dryRun=true\|false` | JSONL ([auth-import.md](auth-import.md)) | The import report | `import` (live runs only) |

A route on a user that is in none of the four tables is **404** `not_found` (revoke-all,
disable, enable, and reveal check this before writing).

**Email lookup.** Looking up an address confirms whether it belongs to a user, so it is
audited like a reveal. Prefer `POST /admin/auth/users/lookup`: the address travels in the
body, not in the URL that proxies and access logs keep. `GET /admin/auth/users?email=` still
works for compatibility, writes the same audit row (`input: "query"`), and is deprecated.
`GET /admin/auth/users/lookup` is the detail of a user whose id is literally `lookup` (the
static route would otherwise hide it).

## Audit actions

Every write route appends `auth_audit` `admin_action` through `auth_audit::append`, in the
same transaction as the change. `meta`:

| Key | Value |
|---|---|
| `actor` | `admin_token`, or `vak` for an `auth:admin` key |
| `key_id` | the `admin_keys.id` (ULID) of that key; absent for the admin token |
| `action` | `session_revoke`, `sessions_revoke_all`, `user_disable`, `user_enable`, `reveal_email`, `lookup_email`, `keys_emergency_rotate` |
| `count` | sessions revoked, or addresses revealed |
| `via` | `admin_api` or `data_browser` (reveal and lookup only) |
| `found` | lookup only: whether a user has that verified address |
| `input` | lookup only: `body` (`POST …/users/lookup`) or `query` (deprecated `GET …/users?email=`) |

`meta` holds no key name (a name of only digits would fail the audit rule) and no
`X-Vitral-Actor` (unverified, may contain `@`). The HTTP log line has the credential label
and the route, not user ids or session ids.

## Disable

One transaction:

1. `INSERT INTO auth_users (user_id, disabled_at) VALUES ($1, now()) ON CONFLICT (user_id) DO UPDATE SET disabled_at = coalesce(auth_users.disabled_at, now()) RETURNING disabled_at`. This is an idempotent upsert of a flag row that reports its value, not a silent `DO NOTHING`: a second disable keeps the first time.
2. Revoke every open session of the user (`revoke_all_in`: user class `7243006`, then each
   session in id order). Each revocation writes a `commits` row and deletes that session's
   refresh rows.
3. The `admin_action` row. Commit, then the commits are numbered and the fanout runs.

Live subscriptions of that user get `NOT_LOGGED_IN` on the next push, a refresh of a revoked
session is `invalid refresh` (its row is gone), and password sign-in fails with the same
message as a wrong password.

A sign-in that read the flag just before the disable committed cannot leave a session behind.
Every path that creates a session (password sign-in and verify, email link and code, OAuth,
passkey, TOTP completion) goes through `insert_new_session`, which takes the same per-user
lock (`7243006`) and then reads `disabled_at` again. If the disable committed first, the
insert does not happen and the caller gets `NOT_LOGGED_IN`, with nothing written (a sign-up
rolls back with it). If the insert committed first, the disable waits on that lock and its
session scan then sees and revokes the new session. A refresh does not create a session; it
already fails for a disabled user. So an `enable` never brings back a session from an attempt
that raced the disable.

If numbering the revocation commits fails after the transaction committed (disable and
revoke-all), the change stands: the route logs a warning (the action name only) and answers
200, and the background sequencer numbers the commits, so the fanout still reaches live
subscriptions, a little later.

Enable sets `disabled_at` back to null. It does not restore sessions; the user signs in again.

## Emergency key rotation

`POST /admin/auth/keys/emergency-rotate` is for a leaked signing key. It signs out **every user of
the deployment**. In one transaction it deletes every signing key, creates a new one with no overlap,
revokes every open session, and writes the audit rows. The same operation from the CLI is
`vitral auth rotate-key --emergency`. What it does step by step, and what it does not cover
(services with a cached JWKS, a leaked `VITRAL_MASTER_KEY`), is in
[auth-area.md](auth-area.md#a-compromised-signing-key).

- The credential is the one of every route here: `auth:admin` or the admin token. It holds no
  more power than what `auth:admin` already has over each user's sessions, in one call.
- There is no route for the normal rotation (with overlap): that is `vitral auth rotate-key`.
- Calling it twice rotates twice. A repeat after a lost response is safe: it signs out whoever
  signed in between.
- **500** `internal` with nothing changed when `VITRAL_MASTER_KEY` does not open the current key,
  or when sign-ins in progress kept the sessions table busy through every attempt. The cause is in
  the engine's log.
- If numbering the revocation commits fails after the transaction committed, it answers 200 and the
  background sequencer does it, as in [Disable](#disable). Old tokens are rejected either way.

## Import over HTTP

`POST /admin/auth/import?dryRun=true|false` requires `auth:admin` (or the admin token) **and**
`VITRAL_AUTH_IMPORT` on (`1`, `true`, `on`, or `yes`; default off). Otherwise **403**
`import_disabled`. The switch is there because a stolen `auth:admin` key could otherwise
create password users for addresses nobody has registered yet (pre-account takeover). The
CLI (`vitral auth import`) needs database access and has no switch.

- `dryRun` is required; missing or any other value is **400**.
- The body is the JSONL file, at most 16 MiB (**413** `payload_too_large`). It must arrive
  within 120 s (`IMPORT_BODY_TIMEOUT`), or **408** `body_timeout` and nothing runs.
- At most `MAX_IMPORT_UPLOADS` (2) import bodies are read at once per process. The permit is
  taken before the first byte is read and released when the read ends (complete, too large,
  timed out, or the client went away). When both are taken, **429** `uploads_busy` with
  `no-store`, and the body is not read. A `Content-Length` over 16 MiB is still **413** first,
  without a permit.
- The body is read **before** the process slot is taken, so a slow upload does not block
  another import. One HTTP import runs at a time per process (**429** `busy`, checked after
  the body is read). Every import, from the CLI or HTTP, in any process, also takes the
  session-level advisory lock `7243009` keyed on the schema; if it is held, **409**
  `import_running` (`an import is already running`). Worst-case buffered import bodies per
  process: 2 being read plus 1 running, 3 × 16 MiB = 48 MiB (see
  [auth-import.md](auth-import.md)).
- The run continues in its own task if the client disconnects. The response is the report.
  If the run's `import` audit row cannot be written, the response is still **200** with the
  report and `auditWritten: false` (see [auth-import.md](auth-import.md)).

See [auth-import.md](auth-import.md) for the format, the report, and the guarantees.

## Example

```bash
vitral admin-keys create console-auth --scope auth:admin
curl -sS -H "Authorization: Bearer $VAK" "https://<deployment>/admin/auth/users?limit=20"
curl -sS -X POST -H "Authorization: Bearer $VAK" \
  "https://<deployment>/admin/auth/users/usr_123/disable"
# A leaked signing key: a new key, and every user signed out.
curl -sS -X POST -H "Authorization: Bearer $VAK" \
  "https://<deployment>/admin/auth/keys/emergency-rotate"
```
