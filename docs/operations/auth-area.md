# Auth area

Vitral Auth keeps its state in engine tables, not document tables. Scenes cannot define or
read them. The schema creates the tables and the guards. Native auth adds the issuer, one ES256
signing key encrypted at rest, and `GET /auth/.well-known/jwks.json`. Sessions add
refresh tokens, the caller's own session routes, and session liveness. Rate limits add persisted
limits, the audit append helper, and the argon2id pool. Email and password add
sign-up with verification, sign-in, recovery, and password change. OAuth adds Google,
GitHub and Claude. Magic-link and email OTP sign in an email that is already
verified. TOTP and backup codes put `amr` and `auth_time` on the
access token after that second factor. Passkeys add register, authenticate,
list, rename, and remove, with a configurable RP ID and a checked signature counter.
Auth admin adds `/admin/auth/*`, user import, and the redacted Data Browser view.

## Reserved names

A document table name is reserved when either of these is true:

- it starts with `_auth`, case-sensitive (`_auth`, `_auth_sessions`, `_authSessions`,
  `_authentication`; `_Auth` is not reserved)
- or it is exactly one of `auth_sessions`, `auth_refresh_tokens`, `auth_passwords`,
  `auth_verified_emails`, `auth_challenges`, `auth_signing_keys`, `auth_rate_limits`,
  `auth_audit`, `auth_issuer`, `auth_users`, `auth_accounts`, `auth_oauth_requests`,
  `auth_totp`, `auth_backup_codes`, `auth_mfa_challenges`, `auth_passkeys`,
  `auth_passkey_challenges`
- or it is a name reserved for a later table, which does not exist yet.
  That list is currently empty. The slice stays so the next name can be added
  without changing the check.

The prefix `auth_` is not reserved. `auth`, `author`, `auth_session`, `auth_sessions_extra`,
`auth_account`, and `Auth_sessions` are ordinary document names.

Loading a scene that `defineTable`s, indexes, search-indexes, vector-indexes, or migrates a
reserved name fails in both `warn` and `enforce`. The error is
`{name}: reserved name of the _auth area`. A `ctx.db` call
(`get`, `query`, `search`, `vectorSearch`, `insert`, `patch`, `delete`) fails with the same
error, including when the name is computed and including an action that reaches it through
`ctx.runMutation`. The scene still loads if it does not declare the name. `vitral import`
rejects a zip that contains an entry for a reserved name before it writes anything. The zip
is rejected as a whole, even with `--table` pointing at another table.

## Tables

Created with the rest of the engine schema (`schema.sql`, `CREATE TABLE IF NOT EXISTS`,
and `ALTER TABLE … ADD COLUMN IF NOT EXISTS` for columns added after the original schema).
No foreign keys. Native auth reads and writes `auth_issuer`, `auth_signing_keys`, and, on key
rotation, `auth_audit`. Sessions read and write `auth_sessions` and `auth_refresh_tokens`, and
append `auth_audit` on revocation. Rate limits read and write `auth_rate_limits` and append
`auth_audit` through one helper (rotation and revocation use it too). Email and password write
`auth_passwords`, `auth_verified_emails`, and `auth_challenges`, and read `auth_users`
on sign-in and on session liveness. They do not insert an `auth_users` row when they create
a user. OAuth writes `auth_accounts` and `auth_oauth_requests`. It does not store a provider
access token or refresh token. Magic-link and email OTP reuse `auth_challenges` for
sign-in. They read `auth_verified_emails` and `auth_users`. They do not call `createUser`.
TOTP writes `auth_totp`, `auth_backup_codes`, and `auth_mfa_challenges`. It does not
call `createUser` and it does not send mail. Passkeys write `auth_passkeys` and
`auth_passkey_challenges`. They do not call `createUser`, they do not store an
attestation statement, and they do not send mail. Auth admin writes `auth_users` (disable, enable,
and `imported_at` on import) and, through the import, `auth_passwords`,
`auth_verified_emails`, `auth_accounts`, and `auth_totp`. It reads every `auth_*` table for
the admin API and the redacted Data Browser view, and never returns a hash, a PHC, a
ciphertext, a token, a code, or a passkey public key. See
[auth-admin.md](auth-admin.md) and [auth-import.md](auth-import.md).

| table | what it holds |
|---|---|
| `auth_sessions` | `id` (the `sid`), `user_id`, `created_at`, `expires_at`, `revoked_at` (null means active), `device` and `last_seen_at` (both null on a closed session, and on one from before the columns; see [Device and last use](#device-and-last-use)). Index on `expires_at` for the expiry sweep, and the partial index `auth_sessions_device_expires` for clearing the device of expired rows. |
| `auth_refresh_tokens` | `token_hash` (SHA-256, primary key), `session_id`, `state` (`issued`, `redeemed`, `spent`, `dropped`), `created_at`, `redeemed_at`, `successor_hash`, `last_used`. `last_used` is `timestamptz not null default now()`: the inactivity clock, updated when a refresh is presented. Index on `(session_id, last_used)` for the inactivity sweep. |
| `auth_passwords` | `user_id`, `phc` (PHC string: argon2id, or scrypt brought in by import), `updated_at`. |
| `auth_verified_emails` | `email` (lowercase; check `email = lower(email)`), `user_id`, `verified_at`. The address is stored so sign-in can look it up. |
| `auth_challenges` | `id`, `kind` (`verify_email`, `recovery`, `magic`, or `otp`), `email` (lowercase), `user_id`, `email_code_hash`, `browser_secret_hash`, `created_at`, `expires_at`, `consumed_at`, `phc` (nullable text). Lookup is by `id` plus `browser_secret_hash`. `email_code_hash` is not unique (a partial index `where consumed_at is null` only): a short code would collide over the life of the table. `phc` holds the argon2id string from sign-up until verify copies it into `auth_passwords`. It is null on recovery, magic, and otp. The hourly sweep deletes expired unconsumed rows of every kind (`auth_challenges_expires`). An existing database widens `auth_challenges_kind_ok` by dropping and re-adding that named check when its definition does not mention `magic`. |
| `auth_issuer` | One row (`id` boolean primary key, the same singleton shape as `env_version`). `issuer` is the native `iss`. It is inserted once with `ON CONFLICT DO NOTHING` (the same idea as `files_url`). A later custom domain does not change it. It must not contain a vertical bar (that character separates `iss` and `sub` in `tokenIdentifier`). |
| `auth_signing_keys` | `kid`, `public_jwk`, `private_key_ciphertext` (`bytea`), `private_key_nonce` (`bytea`, 12 bytes; added with `ADD COLUMN IF NOT EXISTS` so an older database gains it), `created_at`, `retired_at` (null means current). The private key is encrypted with `VITRAL_MASTER_KEY` (ChaCha20-Poly1305, AAD = `kid`). It is not stored in `server_secrets`. |
| `auth_rate_limits` | one row per `(scope, subject_kind, subject)`. `subject_kind` is `ip` or `account`. The subject is an id or an IP, never a code, a password, a token, or an email. `count` and `window_start` move under advisory lock class `7243007`. Index on `window_start` for the cleanup sweep. |
| `auth_audit` | `id`, `at`, `event`, `user_id`, `session_id`, `meta`. Append-only by convention, except the retention sweep. `meta` carries no secrets. Rows are written only through the audit helper. |
| `auth_users` | `user_id` (primary key), `disabled_at` (nullable), `imported_at` (nullable; added with `ADD COLUMN IF NOT EXISTS` for user import). No row means the user is enabled. A row with `disabled_at` null is also enabled. Password sign-up does not insert a row at user creation. `POST /admin/auth/users/{id}/disable` upserts the row (`ON CONFLICT (user_id) DO UPDATE SET disabled_at = coalesce(…)`, so a second disable keeps the first time) and `/enable` sets `disabled_at` back to null. The import inserts the row with `imported_at = now()`. |
| `auth_accounts` | `provider` (`google`, `github`, or `claude`), `provider_account_id`, `user_id`, `created_at`. Primary key `(provider, provider_account_id)`. No access token and no refresh token. An existing database widens `auth_accounts_provider_ok` by dropping and re-adding that named check when its definition does not mention `claude`. |
| `auth_oauth_requests` | `state_hash` (SHA-256 hex, primary key), `provider`, `verifier_hash`, `nonce_hash`, `created_at`, `expires_at`. The clear state, PKCE verifier, and nonce are not stored. Several rows may be pending at once. `expires_at` is 10 minutes after insert. Index on `expires_at` for the sweep. An existing database widens `auth_oauth_requests_provider_ok` the same way as `auth_accounts`. |
| `auth_totp` | One row per `user_id`. `status` is `pending` or `active`. `secret_ciphertext` and `secret_nonce` (12 bytes) are ChaCha20-Poly1305 under `VITRAL_MASTER_KEY`, AAD `totp:{user_id}`. `last_used_counter` is null until the first accepted time step. `created_at`, `confirmed_at`, `expires_at` (10 minutes, and only while `pending`). A new enroll replaces a pending row. It does not replace an active row. Partial index `auth_totp_pending_expires`. |
| `auth_backup_codes` | `user_id`, `code_hash` (SHA-256 hex, primary key with `user_id`), `used_at` (null until used), `created_at`. The clear code is not stored. Ten codes. A second present of the same code does not sign in. |
| `auth_mfa_challenges` | `id`, `user_id`, `token_hash` (SHA-256 hex), `factor` (`password`, `google`, `github`, `claude`, `magic`, `otp`, or `passkey`), `profile` (jsonb, whitelisted claims only), `created_at`, `expires_at` (5 minutes), `consumed_at`. The clear `mfaToken` is not stored. Index on `expires_at`. An existing database widens `auth_mfa_challenges_factor_ok` by dropping and re-adding that named check when its definition does not mention `claude`. |
| `auth_passkeys` | `id`, `user_id`, `credential_id` (`bytea`, unique for the whole table), `public_key` (jsonb of the passkey, attestation stripped), `counter` (bigint, `>= 0`), `transports` (`text[]`), `name` (1–64), `rp_id` (the RP ID at registration), `created_at`. At most 10 rows per user. The public key is not a secret. The credential id is an identifier; routes do not log it. No attestation statement. |
| `auth_passkey_challenges` | `id`, `user_id` (null on a passwordless start), `kind` (`register`, `authenticate`, or `step_up`), `state` (jsonb, the server-side ceremony; the client only receives `id`), `expires_at` (5 minutes), `consumed_at`. No `ON CONFLICT DO NOTHING`. The hourly sweep deletes every row with `expires_at` in the past, consumed or not, 8 batches of 5000. The index `auth_passkey_challenges_expires` is on `expires_at`. An existing partial index (`pg_index.indpred` still set) is dropped, then the plain index is created. |

Codes, refresh tokens, passwords, and the signing private key are stored only as hashes or
ciphertext.

## Isolation

- Data browser (`/admin/data/*`) does not list, read, or write these tables. A hidden name
  is `404` `unknown_table` on read and `403` `protected_table` on write. The exception is the
  redacted view: `_auth.users` and `_auth.sessions` are built by the engine from these
  tables for an `auth:admin` key or the admin token, with masked email cells and no hash,
  ciphertext, token, or public key (see [data-browser.md](data-browser.md)). Every other
  `_auth*` name stays hidden. `_documents` scans
  in the browser also omit document rows whose name is reserved. `table_policy` uses the
  same set.
- `vitral_read._documents` is not changed. A SQL reader of that view can still see document
  rows whose table name starts with `_auth` or equals an engine name above. The engine
  tables themselves are not in that view, and no `auth_*` view is created.
- A reader from `vitral sql readers`, and the SQL door that only proxies that role, gets no
  grant on these tables. `SELECT` is permission denied. The data-browser role
  (`<database>_vitral_browser`) has no `SELECT` on them either.
- `vitral export` lists document tables only. The `auth_*` engine tables are not in it. If
  `documents` has rows whose table name is reserved, the export fails and lists those names.
  It does not omit them. `GET /admin/export` does the same and answers 400 with that text. A
  backup (`pg_dump` of the engine schema) does include `auth_*`. The dump holds hashes and
  ciphertext, plus email addresses and user ids. See [Upgrading](#upgrading).

## Identity

A verified JWT may carry `sid`. The engine keeps it on the identity it stores after
`verify`. `ctx.auth.getUserIdentity()`, the WebSocket `authenticated` payload, and HTTP
responses copy `identity.value` only, and `sid` is not one of those fields.

After a TOTP or backup-code verify, the access token also carries `amr` (the first
factor, when it is known, and `totp`) and `auth_time` (unix seconds, the same value as
`iat`). A passkey step-up carries `amr` `["passkey"]` and `auth_time` on a new access
token for the same session. Those two claims are copied onto `identity.value`. Other
extra claims (`role`, …) are still dropped. `tokenIdentifier` stays `"<iss>|<sub>"`.
A refresh signs a new access token without `amr` and without `auth_time`: the step-up
window is the access TTL (300 s). It keeps `email` and `email_verified` (see the state
machine below).

Every native access token that carries `email` also carries `email_verified: true`: the
engine only puts an address from `auth_verified_emails` (or one verified in that same sign-up)
in the profile. Scenes see it as `identity.emailVerified` (`docs/operations/orgs.md` binds
invitations to it). A first factor that did not need TOTP, including a
passwordless passkey, still omits both claims.

## Upgrading

A deployment from before this reservation may already have document rows whose table name
starts with `_auth` (case-sensitive) or equals a reserved name (the engine tables above, or a
name reserved for a later table). After the upgrade those rows are not scene data. A scene
that declares the name does not load. A `ctx.db` call that uses it fails, including a dynamic
name. The rows stay in `documents`.

`vitral export` and `GET /admin/export` do not drop those rows. If any row in the export's
scope uses a reserved name, the export fails and lists the names. Nothing is written. At boot
the engine logs `vitral: WARNING:` when `documents` contains any such name, in any tenant. That
check walks distinct table names and gives up after a few seconds. If it does not finish, the
engine logs `vitral: warning: could not check reserved tables in documents:` plus the error, and still starts: that line means the check
did not finish, not that no reserved names are present. The process still starts.

To keep the data, export with the binary from before this reservation, rename each
`tables/<name>.jsonl` entry in the zip to a name that is not reserved, and import with this
binary. An old zip that still has one of those entries is rejected as a whole, even with
`--table` pointing at another table: import checks every entry before it writes.

If this binary is already running and export fails, the rows are still in `documents`. Stop
the engine first. Rename `table_name` to a non-reserved name and make sure that target name
does not already exist, because a clash on `(table_name, id)` fails the rename. Update the
scene that reads it, then export again.
`pg_dump` is unchanged: it includes the engine's `auth_*` tables and any document rows.

## Native issuer and signing keys

`auth.config.json` may include a `native` object. A non-empty `native.applicationID` means
native auth is requested. `methods`, `createUser`, and `sendEmail` are stored when they
parse. A missing callback does not stop boot. Configs without `native` behave as before.
`aud` is that `applicationID`, checked the same way as a provider audience. `createUser`
and `sendEmail` are `module:function` strings: exactly one `:`, and each side is non-empty
and made of ASCII letters, digits, `_`, or `-`. `deny_unknown_fields` still applies.
Password routes need native auth on (non-empty `applicationID` and a master key, so signing
works) and `password` in `native.methods`. `passkey` is accepted in `methods` the same way.
Optional `native.rpID` (JSON `rpID`, not `rpId`) is a hostname: no scheme, port, or path.
Optional `native.rpName` is a display name of 1–64 characters with no controls. When it is
absent or unusable the name is `Vitral`. A missing or invalid `rpID` does not fail parse
and does not stop boot. Native auth can stay on. The passkey routes then answer
`passkey is not configured`. Allowed origins that are valid WebAuthn origins for that `rpID`
(`https`, or `http` only to `localhost`) are the RP origins. A request `Origin`, when
present, must be in `allowedOrigins` and must be one of those origins.

On the first boot that actually turns native auth on, the engine inserts one issuer id and
generates one current ES256 key (`p256`; `jsonwebtoken` signs from the PKCS#8 PEM and does
not generate the key). A second boot keeps the same issuer and the same current `kid`.
`tokenIdentifier` stays `"<iss>|<sub>"`. If the stored issuer contains `|` or equals any
`providers[].issuer`, boot fails and does not replace the stored issuer.

`VITRAL_MASTER_KEY` (the same 32-byte key as `env_vars`) wraps the private key. If native
auth is requested and the variable is unset, the process still starts, native auth stays
off, and no key is generated. A malformed key still fails start-up, the same as `env_vars`.
The private key is not written to logs, to the JWKS, or to `server_secrets`.

`GET /auth/.well-known/jwks.json` returns the current public key and, during the overlap,
the single previous public key. The overlap is the access TTL (300 s) plus the verification
leeway (60 s) plus the JWKS TTL (15 min). The response sends `Cache-Control: public, max-age=60`.
There is no private field. When native auth is off the route is 404. Verification of a token
whose `iss` is this issuer is local ES256 against those public keys. It does not fetch JWKS
over HTTP and it does not need a `providers` entry. An issued access token carries `iss`,
`aud`, `sub` (the app user id), `sid`, `exp`, `iat`, and optionally the same profile claims
as a provider token. A second factor also sets `amr` and `auth_time` (see Identity).
No other claim is read. `sid` may be present on the JWT and on the
engine identity, and it stays out of `getUserIdentity()`, the WebSocket `authenticated`
payload, and HTTP, as they always have.

`Engine::rotate_signing_key` and `vitral auth rotate-key` retire the current key and insert
a new one in one database transaction (advisory lock). New tokens use the new `kid`. Tokens
signed with the previous key still verify during the overlap. The command prints the new
`kid` and needs `DATABASE_URL` and `VITRAL_MASTER_KEY`. There is no public rotation route.
Rotation appends an `auth_audit` row through the audit helper, event `key_rotation`, meta
`kid` / `previous_kid` only. Rotating a key does not revoke sessions. This is the rotation for
hygiene. It does not help against a leaked key, which keeps signing good tokens for the whole
overlap: use the emergency rotation.

### A compromised signing key

`vitral auth rotate-key --emergency`, or `POST /admin/auth/keys/emergency-rotate`
([auth-admin.md](auth-admin.md#emergency-key-rotation)), does this in one transaction:

1. Checks that `VITRAL_MASTER_KEY` opens the current key. If not, nothing changes.
2. Deletes every row of `auth_signing_keys` (the current key and one still in its overlap) and
   inserts a new current key. There is no overlap. Every verification and every signature reads
   that table, so from the commit on no engine process accepts, publishes or signs with an old
   key, and none needs a restart.
3. Revokes every open session of every user and deletes their refresh tokens. It locks
   `auth_sessions` first: a sign-in that had already inserted its session is waited for and
   revoked, one that had not starts after the rotation. The lock waits up to 5 s and the
   transaction is tried up to 5 times. After that it fails with nothing changed: run it again.
4. Appends one `revocation` row per session, meta `{"reason":"emergency_rotation"}`, and one
   `key_rotation` row with `mode` `emergency`, `count` (sessions revoked), `kid`, `previous_kid`
   and `actor` (`cli`, or the admin credential). No key material is in either.

Each revocation is in a `commits` row (up to 1000 sessions per row), so live subscriptions get
`NOT_LOGGED_IN` and are dropped, in every process, without a last result. Everyone has to sign in
again. Passwords, factors and linked accounts are not touched.

The command prints the new `kid` on stdout and the rest on stderr. What it does not cover:

- **A service that verifies tokens with a cached JWKS** accepts the old key until its cache
  expires. The response allows 60 s of HTTP caching. `getSession()` of `@vitral-dev/auth/server`
  keeps the keys for up to 10 minutes: restart the app servers
  ([auth-client.md](auth-client.md#ssr)).
- **A leaked `VITRAL_MASTER_KEY`.** The new signing key is stored encrypted under the same master
  key. Whoever has it and can read the database can open the new key too. Close the access to the
  database first.
- **Tokens of external `providers`.** Their keys are the provider's.

## Sessions and refresh

When the user has no active TOTP factor, `POST /auth/password/sign-in` inserts one
`auth_sessions` row and one `issued` refresh token with `insert_new_session`, inside
the sign-in transaction, and appends `sign_in_success` there. An active factor stores
an MFA challenge instead (see TOTP). `create_session` still opens its own transaction for other callers
and does not write that audit row. Sign-up verify cannot call `create_session` after
`createUser`: that would be a second transaction. It calls `insert_new_session` on the same
transaction as `createUser`. The refresh token is 32 random bytes,
base64url without padding. The table stores only the SHA-256 (hex) of that text. The clear
token is not logged, not put in `auth_audit.meta`, and not returned by the session list.

Caps, as constants: session lifetime 30 days (`expires_at` set at create); inactivity 30
days, enforced when a refresh is presented, from `auth_refresh_tokens.last_used` (a shorter
inactivity for a SPA is later); at most 100 active sessions per user (the next create fails
with `too many sessions` and does not evict the oldest); at most three `issued` refresh
tokens for one session (`too many outstanding refresh tokens`). A duplicate session id fails with
`duplicate session (23505)`. A duplicate refresh hash fails with `duplicate refresh (23505)`.
Those inserts do not use `ON CONFLICT DO NOTHING` (that remains only for singletons such as
`auth_issuer`).

A refresh updates `last_used` and `state` on the refresh-token row. On `auth_sessions` it can
only move `last_seen_at`, which writes no `commits` row, so a liveness subscription that read
the session does not wake.
Creates of one user take an advisory lock (class `7243006`). Refreshes and revokes of one
session take class `7243005` before the refresh-token row lock.

State machine. A new token is `issued`. Presenting it marks it `redeemed`, sets
`redeemed_at`, stores `successor_hash`, and returns a new access token (the same
`issue_access_token` as native auth) plus the new refresh token. The profile of that access token is
the user's verified email (`SELECT email FROM auth_verified_emails WHERE user_id = $1 ORDER BY
email LIMIT 1`, the same read as the passkey sign-in), so it carries `email` and
`email_verified: true`; a user without a verified email gets neither. A second
present within 5 seconds of `redeemed_at` returns that same successor and a new access
token with the same profile. The successor text is remembered only in this process for those 5 seconds: one
replica is the supported deployment. If the process has forgotten it inside the window, the
call fails with `invalid refresh`, does not issue a different successor, and does not
revoke. After the window the old token is `spent`. Presenting a `spent` or `dropped` token,
or a `redeemed` token outside the window, sets `revoked_at`, deletes the other refresh
tokens, keeps the presented row so its state can be read, and writes a `commits` row for
`auth_sessions` (id = sid) plus an `auth_audit` event `revocation` with `meta` `{}`,
through the audit helper.
`POST /auth/token/refresh` takes `{ "refreshToken" }` and returns `{ "accessToken", "refreshToken" }`.
The new access token does not carry `amr` or `auth_time`.
An inactive or expired session fails the refresh with `session inactive` and does not rewrite
the session row. A bad refresh is 401 `invalid refresh`.
The browser client (`client/auth/`) serializes refresh across tabs so a token is not presented
twice; see [auth-client.md](auth-client.md).

Routes, all under `/auth` and without `auth:admin`:

- `POST /auth/token/refresh`
- `POST /auth/sign-out` revokes the session in the bearer access token (`revoked_at`, delete
  its refresh tokens). 200 `{ "ok": true }`. A second call is 401 `NOT_LOGGED_IN`.
- `GET /auth/account` returns the caller's own summary; see [Account summary](#account-summary).
- `GET /auth/sessions` lists the caller's active sessions, oldest first: `id`, `createdAt`,
  `expiresAt`, `lastSeenAt` (RFC3339), `device` (such as `Chrome on macOS`), and `current`
  (`true` on the session of the bearer). No tokens and no hashes.
- `POST /auth/sessions/revoke` with `{ "sessionId" }` revokes that session when `user_id`
  is the token's `sub`. Another user's id, or a missing id, is 404 `session not found`.
  An already revoked session of the caller is 200 and does not write a second commit.
- `POST /auth/sessions/revoke-others` closes every other open session of the caller in one
  transaction and keeps the one of the bearer, with its tokens and subscriptions. 200
  `{ "ok": true, "revoked": 2 }`, where `revoked` can be 0. The body is not read. Each closed
  session gets the same treatment as in a password change: its refresh rows are deleted, and it
  writes one `revocation` and one `commits` row, so its access tokens and live subscriptions get
  `NOT_LOGGED_IN`. The lock order is the same too: user class `7243006`, then the sessions by id
  (class `7243005`). The caller's session is read again under the user lock. If it was closed in
  the meantime, nothing is revoked and the answer is 401 `NOT_LOGGED_IN`, so two sessions that
  close each other at the same time leave one open.

`sign-out`, `/auth/account` and the three `/auth/sessions` routes accept only a native access
token. A provider JWT is 401 `invalid token`, including when its `sub` equals a native
`user_id` or the token carries its own `sid`.

State-changing auth routes are POST. `GET /auth/.well-known/jwks.json` is unchanged and does
not grow an origin check. On the session routes and the password routes, a request that carries `Origin` must have
that origin in `allowedOrigins` or the response is 403 `origin not allowed`. An allowed
origin gets `Access-Control-Allow-Origin`. The engine sets no cookie: the refresh is the JSON field
above. A web app with a server should keep it out of the browser with the HttpOnly cookie proxy
(`@vitral-dev/auth/server`); see [auth-client.md](auth-client.md#proxy-mode).

## Account summary

`GET /auth/account` with a native access token returns what the caller may read about their own
account. It has the same bearer, session liveness and `Origin` rules as `GET /auth/sessions`: a
revoked session or a disabled user is 401 `NOT_LOGGED_IN`.

```json
{
  "userId": "01J...",
  "email": "ana@example.com",
  "emailVerified": true,
  "hasPassword": true,
  "totpEnabled": false,
  "passkeyCount": 2,
  "providers": ["github", "google"]
}
```

- `email` is the user's verified address from `auth_verified_emails`. With several, it is the last one
  verified (a tie goes to the first by name). Without one it is `null` and `emailVerified` is
  `false`.
- `totpEnabled` is `true` only for an `active` factor. A pending enrollment does not count.
- `providers` are the linked OAuth providers (`claude`, `github`, `google`), sorted, each one once. Their
  account ids are not returned.

There is no display name, because the engine stores none. There are no hashes, secrets or
credentials in the answer, and the route writes nothing except the session's
[last use](#device-and-last-use). It is read-only: no route changes the email or a profile.

## Device and last use

A session keeps two facts for the user's own list, and nothing else about the client:

- `device` is a summary of the `User-Agent` of the request that opened the session: browser
  family and operating system family, such as `Chrome on macOS` or `Safari on iOS`. When only
  one half is recognized it is that half (`Chrome`, `Android`), and otherwise `Unknown`. Both
  halves come from a fixed list in `src/auth_device.rs`, so no text of the header is ever
  stored. Only the first 512 bytes are read. The `User-Agent`, versions, models, and the IP
  address are not stored on the session or logged. An iPad that asks for desktop sites sends
  the `User-Agent` of a Mac and reads as `Safari on macOS`. The summary does not change after
  the sign-in.
- `last_seen_at` starts at the sign-in and moves on an authenticated HTTP request, a WebSocket
  authentication or call, and a refresh. It is written **at most once every 5 minutes** per session
  (`LAST_SEEN_THROTTLE_SECS`), so `lastSeenAt` can be up to 5 minutes behind the last request.
  Inside that window a request only reads. Outside it, one of the concurrent requests writes
  and the others skip the locked row. A rerun of a live query is not activity of the user and
  does not move it. A failed write is logged and does not fail the request.

Both are deleted (set to null) in the transaction that revokes the session, whatever closes it.
The hourly sweep does the same for sessions past `expires_at`. The row itself stays.

A session opened before the engine had these columns lists as `Unknown`, and its `lastSeenAt`
is its `createdAt` until it is used again. The columns are added at boot and need no backfill.

The header is chosen by the client. Use the summary to help a user recognize a session, not to
authorize anything. Behind the cookie proxy the engine reads the `User-Agent` the proxy
forwards. A server that calls the auth routes on behalf of a browser has to forward it too, or
every session gets the summary of that server.

## Session liveness

After the signature check, native verify reads `auth_sessions` by `sid`: the row must exist,
its `user_id` must be the token's `sub`, `revoked_at` must be null, `expires_at` must be in the future (`now()` in the database,
no extra leeway), and `auth_users` must not have `disabled_at` set for that user. No row
means enabled. The access token's own `exp` and the 60 s leeway are unchanged. A missing,
revoked, expired, or disabled session, or the session of another user, fails even when JWT `exp` is still in the future. The error is
`NOT_LOGGED_IN` (HTTP 401, WebSocket `message`). It is not `invalid token`, not
`token expired`, and not `no access to this tenant`. A database error on that read is 500
`internal error`. External `providers` do not grow a `sid` check.

The same read runs on every user call that already goes through `auth().verify`, and again
on the execution path for a stored WebSocket principal: subscribed queries, `POST /api/query`,
`POST /api/mutation`, and WebSocket mutations. A subscribed query that ran with a native
identity records a non-document read of that session (`auth_sessions`, id = sid). `subscribe`
and a fanout rerun read the session again after the query snapshot, before the subscription
is stored or the new result is delivered. If that read sees the session closed, the client
gets `NOT_LOGGED_IN` and the subscription is dropped. A revoke that commits after this second
read has a commit number above the snapshot, so the recorded session read still wakes it.
Revoking or deleting the session writes a commit the fanout can see, and the sequence pass
`NOTIFY`s other processes. The next push to that subscription is `NOT_LOGGED_IN` and the
subscription is dropped. A subscription that did not read that session stays put. `group_key` includes
`sid` when the identity has one, so two sessions of the same user do not share an execution.
A provider token without `sid` still shares, as before.

`sid` stays on the engine identity and off `identity.value`, `getUserIdentity()`, the
WebSocket `authenticated` payload, and HTTP.

## Rate limits

Counters live in `auth_rate_limits`, not in the per-process atomics of `src/quota.rs`. Two
processes that overlap during a deploy share the same counts. The password routes call
`consume` and `refund` (`src/auth_limits.rs`). Each call takes its own transaction and commits
it. A later failure does not roll the attempt back: the failed attempt stays counted, and a
success calls `refund`. A 400 for shape or password length happens before `consume` and does
not burn the bucket. `consume` runs before hash, verify, and challenge consume. If the IP
bucket is already `Limited`, the route returns 429 and does not consume the account and does
not hash. If the account bucket is then `Limited`, the route returns 429 and the IP attempt
stays. A 429 is not refunded. Sign-up and recovery start keep the attempt (that is the mail
budget). With [bot protection](#bot-protection) on, the check runs between the two buckets.
Verify, sign-in, recovery complete, and password change refund only on success.

Both an IP bucket and an account bucket are enforced. The subject is the canonical IP or an
account id (1–256 bytes, no whitespace, no controls, no `@`). It is never a code, a password,
a token, or an email. Before a user id exists, the account subject is the SHA-256 hex of the
lowercase email. Sign-in of a known account and password change use the user id. An unknown
sign-in uses that email hash as the account subject, so the account cap is the same whether
or not the address exists: the eleventh failure from one IP is 429 `too many attempts` on
both paths. Callers pass the id or the IP string. `consume` returns `Allowed` or
`Limited` (the route shows `too many attempts` and `Retry-After`; the helper itself returns
the count and `retry_after_secs`). A unique violation that the increment did not absorb is
`duplicate limit (23505)`.

The missing row is inserted with `INSERT … ON CONFLICT DO UPDATE`, which bumps `count` by one
or, if `window_start` is already outside the window, starts a new window at 1. That is an
increment, not `ON CONFLICT DO NOTHING`. If the bucket is already at the cap, the same
transaction leaves `count` at the cap and does not commit an extra slot. `refund` decrements
(floor 0) only while the window is still open. A missing row or an expired window is left
alone, so a rolled window is not stolen.

The hourly sweeper deletes one batch of 5000 rows whose `window_start` is older than the
longest window below (1 hour), using `auth_rate_limits_window`.

| scope | window | max per IP | max per account |
|---|---|---|---|
| `sign_in` | 1 hour | 30 | 10 |
| `sign_up` | 1 hour | 10 | 5 |
| `recovery` | 1 hour | 10 | 5 |
| `verification` | 1 hour | 20 | 10 |
| `otp` | 15 min | 10 | 5 |
| `totp` | 15 min | 10 | 5 |
| `oauth` | 1 hour | 30 | 10 |
| `oauth_start` | 1 hour | 120 | 10 |
| `passkey` | 15 min | 10 | 5 |

`otp` is magic-link and email OTP sign-in, both start and complete. Start keeps the
attempt after a challenge is inserted, after a job is scheduled, and after a dummy
unknown start. Complete refunds the IP attempt and the account attempt when the
first factor succeeds (tokens, or an MFA challenge when TOTP is already active). A
429 is not refunded. The account subject on start is the SHA-256 hex
of the lowercase email, known or unknown. On complete it is the SHA-256 hex of
`challenge:` plus the challenge id from the request. That subject does not depend on
a stored row or a user id. A known email, an unknown email, and a wrong browser
secret spend it. Two challenges for one email do not share it. Start is not refunded.
`totp` is enroll complete, verify (the code and a backup code), backup regeneration,
and removal. `consume` runs before the secret is decrypted and before the code is
checked. A success refunds the IP attempt and the account attempt. A failed verify
does not. A 429 is not refunded. The account subject is the user id. On
`POST /auth/totp/verify` with an unknown challenge id it is the SHA-256 hex of
`mfa:` plus that id. Enroll start is not in this scope. `oauth` is the callback.
`oauth_start` is start. Start keeps the IP attempt when the `auth_oauth_requests` row
commits, so one IP can open at most 120 requests an hour. The account column on
`oauth_start` is unused: start does not consume an account bucket. Callback refunds the
IP attempt and the account attempt when the first factor succeeds (tokens, or an MFA
challenge when TOTP is already active). A 429 is not refunded.
`passkey` is register complete, authenticate complete (passwordless and step-up),
list, rename, and remove. `consume` runs before the cryptographic verify. A success
refunds the IP attempt and the account attempt. A failed verify does not. A 429 is
not refunded. Passwordless start keeps the IP attempt and does not refund it. Register
start is not in this scope. The account subject is the user id once one is known
(the bearer on register, list, rename, remove, and step-up; the passkey owner after
authenticate complete resolves the credential). Passwordless start is IP-only. It is
not keyed by an email or by the credential id. An unknown credential spends the IP
attempt only.
Before a user id is known, the account subject is the SHA-256 hex of the normalized
email, never the address. The account cap on `sign_in` matches the usual credential
default (10 failures per hour) because a success is refunded. Buckets of one scope do
not spend the budget of another scope.

Each consume and refund takes advisory lock class `7243007` (two-integer form, the same
family as session `7243005` and user-create `7243006`) plus the row lock. The lock key is the
scope, the kind, and the subject.

## Client IP

The engine does not treat `X-Forwarded-For` as a rate-limit key unless both of these are set
and valid:

- `VITRAL_TRUSTED_PROXIES`: comma-separated IPs or CIDRs of the proxies whose TCP connection
  is allowed to name the client. A single IPv4-mapped address (`::ffff:a.b.c.d` or `/128`)
  is stored as the IPv4. List the address the process actually sees on the socket.
- `VITRAL_TRUSTED_PROXY_HEADER`: one header name, for example `X-Forwarded-For`.

Default is unset: no forwarded header is read, and tests pass an IP into `consume` directly.
`from_env` is what a process uses. `parse` does not log. A malformed value is fail-closed
(trust nobody, log `vitral: proxy de auth: …`, do not echo the value). If proxies are set and
the header is not, the peer is still the key and the log says so: otherwise every user behind
one Next.js or TLS proxy would share a single IP bucket, and that is not a supported
production setup by itself. Set both when the proxy should split users. The Next.js adapter
(`@vitral-dev/auth/server`) sends one `x-vitral-client-ip` line from its `clientIp` option; see
[auth-client.md](auth-client.md#client-ip) for that setup.

When both match, the client is the rightmost address across all lines of that header
(the hop the immediate proxy appended, including a line the proxy adds after the client's).
If that hop is not an IP, the peer is used. Earlier values are ignored, because the client
can spoof them. Any other header is ignored, including
`X-Forwarded-For` when the configured name is different, and including a forwarded header
whose peer is not in the list. IPv4-mapped peers are compared as IPv4.

The process binds `VITRAL_BIND` (default `127.0.0.1`; see [deployment](deployment.md)). It does not speak PROXY
protocol. `TrustedProxy::from_env` runs once at boot and is kept on the engine. Password
routes, OAuth routes, the email routes, and the TOTP routes that verify a code see the
TCP peer (`ConnectInfo`; the server is `into_make_service_with_connect_info`) and walk
`HeaderMap::iter`, so repeated `X-Forwarded-For` lines stay separate and in order.
`HeaderMap::get` would return only the first line. The client is still the rightmost
address of the last matching line.

## Bot protection

Off by default. `native.botProtection` in `auth.config.json` turns it on for the two routes that
send an email to an address nobody has proven yet: `POST /auth/password/sign-up` and
`POST /auth/password/recovery`.

```json
{ "native": { "applicationID": "my-app", "methods": ["password"], "botProtection": {} } }
```

- `{}` is Cloudflare Turnstile (`https://challenges.cloudflare.com/turnstile/v0/siteverify`).
- `{ "verifyUrl": "https://…" }` is any verifier that speaks the same protocol (hCaptcha,
  reCAPTCHA, or your own). `https://` only, or `http://` to this machine, and no credentials in the
  URL. Any other key fails start-up: the secret does not go in this file.
- `VITRAL_BOT_PROTECTION_SECRET` is the verifier's secret, a variable of the engine process. The
  name is fixed on purpose: the config is deployed with the scenes and chooses the URL, so it must
  not choose which variable of the process is sent there. Without it the engine starts, logs a
  warning, and rejects both routes. A change needs a restart.

The page solves the challenge with its public site key and sends the token as `botToken` in the
JSON body. The engine posts `secret` and `response` (form-encoded) to the verifier and goes on only
when the answer is a 2xx JSON object with `success: true`. A token works once: get a new one for
every request, also after an error. `remoteip` is added only when a trusted proxy named the client
([Client IP](#client-ip)). `hostname`, `action` and scores in the answer are not read: restrict the
hostnames in the provider's settings.

| Answer | When |
|---|---|
| 400 `bot check required` | no `botToken`, or empty |
| 403 `bot check failed` | the verifier rejects it (wrong, expired, or used), or it cannot be a token (not a string, control characters, over 8192 bytes) |
| 503 `bot check unavailable` | no secret, a secret the verifier refuses, no answer in 3 s, a status other than 2xx (redirects are not followed), or an answer that is not the protocol |

It fails closed: while the verifier is down there is no sign-up and no recovery start. Sign-in and
the other routes go on. The check runs after the IP bucket and before the account bucket and any
lookup of the email. So hammering it costs the caller its IP budget, a failed check does not spend
the budget of the address it names, and the answer is the same whether or not the account exists.
The log has fixed texts: never the secret, the token, the address, or the email.

Not covered: `/auth/password/verify` and `/auth/password/recovery/complete` need the emailed code
and the browser secret of a start that passed the check. Magic link and email OTP only send to an
address that is already verified and create no user. OAuth sign-up is behind the provider.

## Audit

`auth_audit::append` inserts one allowed event: `sign_in_success`, `sign_in_failure`,
`password_change`, `factor_add`, `factor_remove`, `revocation`, `key_rotation`,
`admin_action`, `import`. Those are the names in `auth_audit_event_ok`. Optional `user_id`,
`session_id`, and `meta`. `meta` must be a JSON object. It rejects secret-like keys
(`password`, `token`, `code`, `email`, and the same words as a `_` segment), `@` in string
values, control characters, strings longer than 64 bytes, all-digit strings of length 4 or
more, and a payload over 512 bytes. `kid` and `previous_kid` are accepted. The helper does
not log `meta`. A `sign_in_failure` also adds one to the `auth_sign_in_failures` counter, which
feeds the [alert](alerts.md#rules) of the same name: more than 50 in 5 minutes. The alert has the
count and no user, address or method. Read this table for those. The helper returns no id, so a
`?` cannot be mistaken for a commit id.

Rotation and revocation already call it inside their own transactions. Sign-in appends
`sign_in_success` or `sign_in_failure` (the failure uses the pool when there is no session
transaction). Recovery completion and password change append `password_change`. The
sessions they revoke (every one on recovery, the other ones on a change) and the ones that
`revoke-others` closes also append `revocation`, one row per session, through the same helper `revoke_open` already uses. `meta` on these rows is `{}`.
An emergency rotation writes its `revocation` rows in bulk (`append_revocations`), with a
`reason`. Sign-up and verify do not append. The helper still does not log `meta`.

Retention is 90 days (the same idea as `admin_audit`), not an environment variable. The
hourly sweeper deletes one batch of 5000 oldest rows past that, using the index on `at`.
There is no admin UI for the log.

## Passwords

New hashes are argon2id in PHC, version `0x13`, parameters `m=19456` (19 MiB), `t=2`, `p=1`.
The parameter id is `argon2id-v19-m19456-t2-p1`. A stored argon2id hash with other parameters
makes `needs_rehash` true. Verify refuses an argon2id PHC whose memory is above one slot
(19456 KiB), whose time cost is above 8, or whose parallelism is outside 1–4, so a stored
string cannot blow the cap.

At most 2 hashes run at once in the process (`N * 19 MiB = 38912 KiB`). Scrypt verify uses
that same pool and the same cap. The semaphore is not the rate-limit counter. The permit is
held inside the blocking thread, so cancelling the request does not free the slot while the
hash still runs. `hash_password` and `verify_password` do not take a database handle. Hashing
and verifying happen outside any database transaction. The sign-in transaction opens after
that and writes the session. A new password shorter than 10 Unicode scalar values, or longer
than 1024 bytes, is rejected before it takes a slot. Sign-in does not apply the minimum
length, so an imported short password can still verify. It does reject an empty password
(`invalid json`) and a password over 1024 bytes before `consume`. `verify_dummy` spends the
same cost when the user does not exist. Unknown email, wrong password, an unsupported hash,
and a disabled user all return `incorrect email or password`.

The common-password list is not vendored. The test profile does not optimize the rest of the
binary; `argon2`, `blake2`, `scrypt`, `salsa20`, and `pbkdf2` are built at `opt-level = 3`
under `[profile.dev.package]` and `[profile.test.package]` so a hash of this size finishes.
That does not change the parameters.

Order on sign-in: look up the credential (not a hash), `consume` (commits on its own; an
unknown email spends the account bucket keyed by the email hash), `verify_password` outside
any transaction, re-hash outside the transaction when `needs_rehash` is true, then one
transaction. That transaction takes `SELECT phc … FOR SHARE` and continues only when the
stored PHC is still the one just verified. Anything else is 401
`incorrect email or password`, with no session and no rewrite. It then re-checks the
disabled flag, inserts the session, and, when there is a new PHC, stores it with
`UPDATE … WHERE user_id = $1 AND phc = $3` (compare and swap against the verified PHC).
Zero rows on that update rolls the session back and is 500 `internal error`. It appends the
audit row and issues the access token. `refund` runs only after that commit. A failure
leaves the attempt in place. `meta` stays `{}`.

The `FOR SHARE` is what makes a recovery already inside its password `UPDATE` wait. That
recovery revokes in a later statement, which takes a new read-committed snapshot and sees
the session this transaction inserted. A recovery that committed before the `SELECT`
changed the PHC, so this sign-in does not open a session and does not put argon2id of the
old password back. A password change relies on the same lock and the same order for the
sessions it revokes. `revoke_all_in` also takes advisory class `7243006` after that password
update and before it scans sessions (the same class session create takes, and after the
row lock, so the two do not deadlock). Two sign-ins that both rehash can deadlock when
they upgrade the shared row lock to the compare-and-swap `UPDATE`. Postgres aborts one
(500, no session). The other stores argon2id. A retry of the aborted sign-in sees the new
PHC. A sign-in that does not rehash never upgrades the lock.

### Imported scrypt

Verify accepts one PHC shape, the standard string from RustCrypto `scrypt` 0.11 /
`password-hash` 0.5.

```text
$scrypt$ln=<ln>,r=<r>,p=<p>$<salt-b64>$<hash-b64>
```

Better Auth's `"<saltHex>:<keyHex>"` is converted to that shape by the import
(`better_auth_to_phc`): `ln=14,r=16,p=1`, the salt is the UTF-8 bytes of the
32-character hex string (that is what Better Auth passes to scrypt), and the key is the 64
bytes of the 128-character hex. Stored that way, a Better Auth user signs in with the same
password. See [auth-import.md](auth-import.md).

The verify first hashes the password bytes as typed. Only when that does not match and the
NFKC form of the password differs from what was typed does it hash the NFKC form (Better Auth
normalizes with NFKC before scrypt). A generic scrypt PHC from a system that did not normalize
therefore verifies with the raw input, and a Better Auth hash still verifies with a decomposed
or full-width input. An ASCII password does not change under NFKC and runs once. The fallback
runs right after the first attempt, on the same blocking thread and under the same permits, so
the memory cap does not change; the worst case is two scrypt runs (twice the time of one
verify) for a wrong password that NFKC changes. The argon2id rewrite after a successful sign-in
hashes the password as typed, not its NFKC form.

- Algorithm id `scrypt`. No version field. A version is `Unsupported` and does not take a pool slot.
- Parameters are only `ln`, `r`, and `p`, each once, decimal. Any other parameter is `Unsupported`. All three are required. The crate would otherwise default a missing `ln` to 17, which is about 128 MiB, so a missing parameter is rejected before that default.
- `ln` is 1 through 20, checked before the shift. It is not hard-capped at 14.
- `r` and `p` are at least 1. `p` is at most 4.
- Memory is `128 * r * 2^ln` bytes and must be at most 38912 KiB, the process cap (`MEMORY_CAP_KIB`, two argon2 slots). A string that needs more than one slot (19456 KiB) takes **both** permits of the hash pool (`acquire_many_owned(2)`) for the whole verify, so the 38 MiB cap still holds. The in-flight counter counts it as one hash. While it runs, no other hash or verify starts in this process.
- Work is `N * r * p` with `N = 2^ln`, and must be at most 262144, which is the cost of `ln=14,r=16,p=1` (Better Auth). This is a cost proxy, not a wall clock.
- `ln=14,r=16,p=1` is 32 MiB and takes two slots. `ln=15,r=8,p=1` is also 32 MiB with work 262144, so it is accepted now and takes two slots. `ln=14,r=8,p=1` (16 MiB) and `ln=16,r=1,p=1` (8 MiB) take one. `ln=15,r=16` (64 MiB) and `ln=14,r=16,p=2` (work over the cap) are `Unsupported` before the pool.
- After the cost check, the salt decodes to 8 through 64 bytes (`Salt::decode_b64` into a 64-byte buffer; a longer salt does not fit and is `InvalidHash`). The password-hash crate also requires the salt's ASCII length to be 4 through 64, which surfaces as `InvalidHash` from the parse. The hash output is 16 through 64 bytes, also checked after the cost, so an over-cap string stays `Unsupported` even when the salt or hash is short.
- A library error after the cap check is a mismatch. `needs_rehash` stays true for every scrypt string, including one this verifier rejects, because it is not the current argon2id parameters.

On a successful sign-in, a scrypt PHC (and any other `needs_rehash` hash) is rewritten to the current argon2id parameters outside the transaction, then stored with `UPDATE … WHERE user_id = $1 AND phc = $3` (the PHC that was verified; one row, no `ON CONFLICT`). The `FOR SHARE` check above already rejects a PHC that recovery or a password change committed while the hash ran, so that rewrite cannot replace the new password with argon2id of the old one. A disabled user is rejected before that rewrite, with the same client message as a mismatch, and the stored PHC stays scrypt. If `hash_password` rejects the password as too short or too long, sign-in still succeeds and the old PHC stays. Any other hash error is 500, keeps the attempt, and does not open a session. An over-cap scrypt does not sign in and is not rewritten.

## Password routes

All of these are POST. A request that carries `Origin` must have that origin in
`allowedOrigins`, or the response is 403 `origin not allowed`. An allowed origin gets
`Access-Control-Allow-Origin`. `OPTIONS` is the same preflight as the session routes.
There is no cookie. The refresh token is the JSON field `refreshToken`.

Native auth must be on and `password` must be in `native.methods`. Otherwise the body is
`native auth is off` or `method unavailable` (400). The registry name is the full
`module:function` string (one namespace; the colon is allowed, except the `http:` prefix).

`createUser` has to be an `internalMutation`. `sendEmail` has to be an `internalAction`.
Sign-up and recovery start need `sendEmail`. Verify needs both. Sign-in, recovery complete,
and password change need neither (the last two use `sendEmail` for a
[security notice](#security-notices) when they can). A missing or wrong-kind callback fails the request before
`consume`: `createUser is required`, `createUser must be an internalMutation`,
`sendEmail is required`, `sendEmail must be an internalAction`. A public function is not
called with a null identity, because that path walks the access gate. The identity is null
(system). `commit_with_hook` checks `internal` again before the handler runs.

`sendEmail` is not an HTTP call to Resend. The route inserts a `jobs` row in the same
transaction as the challenge, the way `ctx.scheduler.runAt` does, with `run_at` of `now()`.
The action runs after commit, when a worker claims the row. Arguments are
`{ email, template, code? }`. Templates are `verify_email`, `sign_up_notice`, and
`recovery`, plus the ones of the security notices. `sign_up_notice` omits `code`, so the action's `code` argument has to be optional or
the route answers `sendEmail does not accept the arguments` and does not commit the challenge.
The idempotency key is `auth:` plus a random id, not
the address. The tenant is `(no tenant)`. Logs do not contain the address, the code, or a
token. The job row has the address and, except for the notice, the code, because the action
needs them. A database error is logged as a fixed Spanish string. The Postgres message is
not logged: a unique violation can quote the email. SQLSTATE `23505` is the only thing read
from that error.

Challenges last one hour. The email code is 8 digits. The browser secret is 32 random bytes,
base64url without padding. Both are stored only as SHA-256 hex. Lookup is `id` plus
`browser_secret_hash`. A request without the browser secret does not consume the row. A
wrong code does not consume it either; the rate-limit attempt still counts, and the client
can retry. Emails are trimmed and lowercased. The code is not written to logs or to
`auth_audit.meta`. The hourly sweeper deletes expired unconsumed challenges of every
kind. See Email sign-in.

- `POST /auth/password/sign-up` with `{ email, password, botToken? }` (`botToken` only with
  [bot protection](#bot-protection)). After the length check and `consume`, the password is
  hashed and a `verify_email` challenge stores that PHC. The
  response is `{ message, id, browserSecret }` with message `check your email`. The attempt
  is kept. If that email is already verified, the response has the same status, the same
  message, and the same keys. The `id` is not a stored challenge. A `sign_up_notice` job is
  scheduled for the owner, with no code, and no second user is created. The password is
  still hashed on that path, then discarded.
- `POST /auth/password/verify` with `{ id, browserSecret, code }`. One Postgres transaction:
  `SELECT … FOR UPDATE` and consume the challenge (kind `verify_email`, PHC present,
  constant-time code match, not expired), then `createUser` with `{ email }`, then insert
  `auth_passwords` from the stored PHC, `auth_verified_emails`, and the session plus refresh,
  then sign the access token, then commit. `createUser` must return a non-empty user id
  (no whitespace or controls, at most 256 bytes). A throw, including a throw after the scene
  inserted a document or scheduled a job, rolls back the document, that job, the consumed
  challenge, and every auth row. A unique violation on the email or the password is 409
  `this email is already registered` and the same full rollback. There is no
  `ON CONFLICT DO NOTHING` on these rows. The response is `{ accessToken, refreshToken }`,
  unless that user id already has an active TOTP factor: then there is no session, and
  the body is the MFA challenge (see TOTP). `refund` runs only after commit either way.
  Signing the access token uses a second pool connection
  while this transaction is open, the same way refresh already does. The pool default is 8.
- `POST /auth/password/sign-in` with `{ email, password }`. See the order under Passwords.
  Success is `{ accessToken, refreshToken }` and `sign_in_success`, unless the user has
  an active TOTP factor: then the transaction stores an MFA challenge instead of a
  session, `sign_in_success` waits for `POST /auth/totp/verify`, and the body is that
  challenge. The sign-in attempt is still refunded. Failure keeps the
  attempt and writes `sign_in_failure` with `meta` `{}` and the user id when the account
  exists. Inside the transaction, before the session insert, the password row is locked
  `FOR SHARE` and the PHC must still match the one just verified. The disabled flag is
  checked there too. If either check fails, the transaction rolls back, nothing is
  rewritten, and the client sees the same mismatch message.
- `POST /auth/password/recovery` with `{ email, botToken? }`. Past the bot check, if there is
  one, the response is always
  `{ message, id, browserSecret }` and `check your email`, whether or not the email exists.
  The ids differ; the status, the message, and the set of keys match. A known email stores
  a `recovery` challenge (`phc` null, `user_id` set) and schedules `sendEmail`. An unknown
  email stores nothing. The attempt is kept.
- `POST /auth/password/recovery/complete` with `{ id, browserSecret, code, newPassword }`.
  After `consume` and the hash, one transaction consumes the challenge, sets the new PHC
  (`UPDATE`, then `INSERT` if no row; an insert that hits 23505 is 409
  `could not store the password` and rolls back), revokes every open session of that
  user, and appends `password_change`. The password `UPDATE` waits if a sign-in holds
  `FOR SHARE` on that row. `revoke_all_in` then takes class `7243006` and selects sessions
  in a new read-committed snapshot, so a session that sign-in inserted under the row lock
  is revoked. A sign-in that has not locked the row yet sees the new PHC and returns the
  mismatch message without a session and without writing argon2id of the old password.
  Recovery does not issue a session and it does not clear `disabled_at`. The response is
  `{ ok: true }`. `refund` runs after commit. Revoke deletes
  the refresh rows (`revoke_open` with no hash to keep), writes `revocation`, and writes a
  `commits` row per session so a live subscription can wake. An existing access token then
  fails with `NOT_LOGGED_IN`. Refresh of a deleted token is 401 `invalid refresh`. It queues
  the `password_changed` notice.
- `POST /auth/password/change` with `{ currentPassword, newPassword }` and a native access
  token. A provider JWT is 401 `invalid token`. The rate-limit scope is `sign_in` and the
  account subject is the user id. The current password is verified, the new one is hashed
  outside the transaction, and the PHC is updated with
  `UPDATE … WHERE user_id = $1 AND phc = $stored` (compare and swap). Zero rows is 401
  `incorrect password` (the stored PHC changed after the check, including a recovery
  that committed first). `password_change` is appended only when that update writes one
  row. The same transaction revokes every other open session of the user, the way recovery
  does (refresh rows deleted, one `revocation` and one `commits` row per session), so their
  access tokens and live subscriptions get `NOT_LOGGED_IN`. The session that made the change
  stays open and keeps its tokens. A wrong current password is the same 401 (the caller
  is already signed in) and revokes nothing. Success is `{ ok: true }`. It queues the
  `password_changed` notice.

`createUser` and the auth inserts share one transaction, so a failed write leaves no
password, verified email, session, refresh, consumed challenge, or `auth_users` row, and no
app user row. The sign-up challenge from the earlier committed request stays, with
`consumed_at` null. The sign-up `sendEmail` job stays pending. A job the failed `createUser`
scheduled does not.

Lock order on verify: the challenge row is locked before `createUser`. Recovery and password
change update the password row, then take user class `7243006`, then lock session ids in
order (advisory class `7243005`) and reuse `revoke_open`. Creating a session takes class
`7243006` after the sign-in transaction has locked the password row `FOR SHARE`. Password
row, then user class: that order does not deadlock sign-in against recovery. OAuth takes
advisory class `7243008` on the provider account and the email hash (the two keys sorted)
before `insert_new_session` takes class `7243006`. Password verify does not take `7243008`.
A unique violation on the email or the account is the backstop if those paths overlap.

A disabled user fails native verify and sign-in while the access `exp` is still in the
future. The error on the access path is `NOT_LOGGED_IN`, not `invalid token` and not
`token expired`. Refresh uses the same check and will not mint a new access token.
Setting `disabled_at` by hand does not itself write a `commits` row, so an idle subscription
is not woken until the next liveness read. The admin route
(`POST /admin/auth/users/{id}/disable`) sets the flag and revokes every open session
in the same transaction. Each revocation writes a commit, so live subscriptions get
`NOT_LOGGED_IN` right away, and the refresh rows of those sessions are deleted (a refresh is
then `invalid refresh`). Session creation (`insert_new_session`, used by every sign-in
path) reads `disabled_at` again after it takes the per-user lock `7243006`, the same lock the
disable takes before it scans sessions. A sign-in that read the flag just before the disable
committed either inserts nothing (`NOT_LOGGED_IN`) or inserts first and has its session
revoked by the disable. Enable clears the flag and does not bring sessions back.

Other client strings: `invalid email` (400, format only, before `consume`),
`invalid json` (400), `password too short`, `password too long`,
`bot check required` (400), `bot check failed` (403), `bot check unavailable` (503),
`invalid code` (400, missing challenge, wrong secret, wrong code, expired, or already
consumed), `too many attempts` (429), `too many sessions`, `too many outstanding refresh tokens`,
`duplicate session (23505)`, and `duplicate refresh (23505)` (409). Anything else the scene
throws is returned as the caller message (400), so a scene must not put the address in the
error. An internal failure is 500 `internal error`.

## Security notices

The user gets an email when the way into the account changes, or when someone signs in from a
new device. The notice goes through the
same `sendEmail` callback as the password routes, with these `template` values:

| `template` | Sent after |
|---|---|
| `password_changed` | password change, or recovery complete |
| `totp_enabled`, `totp_disabled` | TOTP enroll complete, TOTP remove |
| `passkey_added`, `passkey_removed` | passkey register complete, passkey remove |
| `google_linked`, `github_linked`, `claude_linked` | an OAuth sign-in that links the provider to an existing account |
| `new_device` | a sign-in from a new device, with any method |

The arguments are `{ email, template }`, and `new_device` adds `device`, the
[summary](#device-and-last-use) of the session that was opened. There is nothing else: no code,
no token, no IP address, no name of the factor. `email` is the user's verified email (the first one in alphabetical order if there
are several). A user that OAuth creates gets no `*_linked` notice.

A sign-in is from a **new device** when both are true at the moment its session is created:

1. The user has at least one other open session with a recorded device.
2. None of those sessions has the same summary.

`Unknown` is a summary like any other. The rule reads only the open sessions, so there is no
history of devices to keep, and it has these limits:

- Sign-up sends nothing, and neither does a sign-in when every other session is closed or
  expired: there is nothing to compare with.
- After an update of the engine, sessions from before the `device` column do not count. The
  first sign-in sends nothing.
- A device whose session was closed is new again on its next sign-in, if another one is open.
- Two computers with the same browser and system have the same summary, so the second one sends
  nothing. The notice is a help for the user, not a detector: a client that copies the
  `User-Agent` of the user's browser is not reported.

With TOTP active, the notice goes out when the second factor opens the session, not after the
first one. A step-up and a refresh open no session and send nothing. When one OAuth sign-in
links the provider and is also from a new device, both notices go out.

The `jobs` row is inserted in the transaction of the change, so a change that rolls back
sends nothing. A notice never blocks the change. It is skipped, and the change commits, when
`sendEmail` is not configured, is not a registered `internalAction`, or does not accept the
arguments, when the user has no verified email, when the job quota is reached, or when the
insert fails (it runs in a savepoint). The log line is `vitral: auth notice: {template} was
not queued: {reason}`. It has no address and no user id. A job that was queued and then fails
is retried or not like any other job.

An app that already has a `sendEmail` receives these values as soon as it updates the engine.
Its `code` argument has to be optional, `template` has to accept the new values, and the
handler needs a text for each one. For `new_device` it also has to declare `device`:

```ts
internalAction("email:sendAuthEmail", {
  args: {
    email: v.string(),
    template: v.string(),
    code: v.optional(v.string()),
    id: v.optional(v.string()),
    device: v.optional(v.string()), // only in new_device, such as "Chrome on macOS"
  },
  handler: async (ctx, args) => { /* … */ },
});
```

Until it does, `new_device` is skipped with that log line and the sign-in goes ahead. The other
templates are not affected.

## OAuth (Google, GitHub and Claude)

`POST /auth/oauth/{google,github,claude}/start` and
`POST /auth/oauth/{google,github,claude}/callback`. How to set up Claude, and what Anthropic asks
of the app, is in [sign-in-with-claude.md](sign-in-with-claude.md). A request that carries `Origin`
uses the same rule as the password routes. `OPTIONS` is the same preflight.

The route runs only when native auth is on (application id and signing key) and
`native.methods` includes that provider. Otherwise the body is `native auth is off` or
`method unavailable` (400). The client id, client secret, and redirect URI are
environment variables, not `auth.config.json` (see
[configuration](../configuration.md)). If they are missing or malformed the provider stays
closed, the process still starts, and the route answers `oauth is not configured` (400).
`deny_unknown_fields` still applies to the config file.

Start accepts a JSON object (`{}` is enough). It spends one `oauth_start` IP attempt and
does not refund it, then inserts one `auth_oauth_requests` row and returns
`{ authorizationUrl, state, nonce, codeVerifier }`. The authorization URL carries the S256
`code_challenge`. It does not carry the verifier or the client secret. State, nonce, and
the verifier are 32 random bytes, base64url without padding. Only the SHA-256 hex is
stored. Several rows may be pending for the same browser. A duplicate `state_hash` is 409
`duplicate state (23505)`, not `ON CONFLICT DO NOTHING`. The row expires 10 minutes after
insert (`REQUEST_TTL_MINUTES`). The hourly sweep deletes abandoned rows whose `expires_at`
is due, in batches of 5000, using `auth_oauth_requests_expires`. It repeats while a batch
deletes 5000 rows, and stops after 8 batches (40 000 rows). The next hour continues with
what is left.

Callback requires `{ code, state, codeVerifier, nonce }`. It checks the stored hashes in
constant time. A missing state is `invalid state`. A wrong verifier is `invalid pkce` and
the row stays. A wrong nonce is `invalid nonce` and the row stays. An expired row is
deleted before the hash compare and the body is `request expired`, even when the verifier
is also wrong. A match deletes the row and commits before any provider HTTP, so the code
cannot be replayed. A provider failure does not put the row back.

The Claude callback also requires `iss`, the value of that name in the redirect (RFC 9207). It must
be `https://identity.anthropic.com/users`. When it is absent or different the body is
`invalid issuer` (400), and the code is not sent to the provider. The check runs after the row
is deleted, so the sign-in has to start again. Google and GitHub ignore the field.

The code is exchanged with `grant_type=authorization_code`, the redirect URI, the client id,
the client secret, and the verifier. Redirects are not followed. Google's `id_token` is
verified locally (issuer `https://accounts.google.com`, audience the client id, 60 s leeway,
`nonce` equal to the value the browser sent). Claude's is verified the same way, with issuer
`https://identity.anthropic.com/users` and ES256 or RS256 only. `email_verified` counts only as
JSON boolean `true`. GitHub has no id token: the nonce is the browser value checked against the
stored hash. The GitHub account id is the numeric user id as a string. If a primary email
exists, its `verified` flag decides, including when that primary is unverified and another
address is verified. Provider access tokens are not written to `auth_accounts`, to
`auth_audit`, or to the log.

A verified email that normalizes can sign in. If `auth_accounts` already points at user A
and `auth_verified_emails` at user B, the result is 409 `this account is already linked` and
no session. If the account exists, the user signs in to that account. A missing email row
does not insert one, and the access token omits `email`. If only the email exists, the
account is linked to that `userId`, `createUser` does not run, and the user gets a
[security notice](#security-notices). If neither exists,
`createUser` runs in the same transaction as the verified email, the account, and the
session, with `{ email }` only. A throw leaves no `_auth` residue and no app user row. The
request row is already gone. `factor_add` is written only when an `auth_accounts` row is
inserted (`meta` is `{ "provider": "google" }`, or the same with `github` or `claude`).
`sign_in_success` uses an empty `meta`. A disabled user is 401 `NOT_LOGGED_IN` before any
new link, and does not get a session. An email the provider does not mark verified is 400
`email not verified`: no lookup that would link, no user, no session. A unique violation
on `auth_verified_emails` is 409 `this email is already registered`. A unique violation on
`auth_accounts` is 409 `this account is already linked`. Neither insert uses
`ON CONFLICT DO NOTHING`.

Claude has one exception to `email not verified`. Its `email_verified` depends on how the person
signed in to Claude that day, so a user would lose access without having changed anything. When the
email is not verified and `auth_accounts` already has that Claude account, the user signs in by the
account alone: the email is not looked up, linked, or stored, and the access token omits `email`
until the first refresh, which adds the user's stored verified email, not the address Claude sent.
The disabled check, TOTP, the audit rows, and the `oauth` rate limit apply as in any other sign-in.
When the account is not linked, the answer is `email not verified`. A Claude address that changes
under Unicode lowercasing beyond A–Z counts as unverified, because it could match the address of
someone else. Google and GitHub reject every unverified email, linked or not.

Rate limit scope `oauth_start` is the IP on start. The attempt stays when the row is
inserted, so every start counts. Start does not take an account subject. Scope `oauth` is
the callback: the IP before the provider HTTP call, and the account subject (user id, or
the SHA-256 hex of the normalized email) before `createUser` or the session. `consume`
runs before that slow work. The callback refunds the IP attempt and the account attempt
only when the first factor succeeds (a session, or an MFA challenge when TOTP is
already active). A 429 is not refunded and is not audited. The client IP is
the same `HeaderMap::iter` rule as the password routes.

## Email sign-in (magic link and OTP)

`POST /auth/email/magic`, `POST /auth/email/magic/complete`, `POST /auth/email/otp`, and
`POST /auth/email/otp/complete`. A request that carries `Origin` uses the same rule as the
password routes. `OPTIONS` is the same preflight. `GET` on each of these paths is a no-op:
status 200, body `{ "message": "revisa tu email" }`, no database read, no consume, and no
`id`, browser secret, code, or token in the body. A mail scanner that opens the link does
not spend the code. There is no GET that consumes a challenge.

The route runs only when native auth is on and `native.methods` includes `magic` or `otp`
for that path. Otherwise the body is `native auth is off` or `method unavailable` (400).
Password routes still require `password`. `magic` and `otp` are stored the same way as
`password`, `google`, `github`, and `claude`: the string is kept, and each route checks its own name.
`createUser` is not called. Start of an address that is already verified does not need it.
Start needs `sendEmail` as an `internalAction`. A missing callback is `sendEmail is required`.
The wrong kind is `sendEmail must be an internalAction`. Those checks run before
`consume`.

This is a sign-in for an email that is already in `auth_verified_emails`. It does not
create a user.

`sendEmail` is a `jobs` row in the same transaction as the challenge, with `run_at` of
`now()`. The worker runs after commit. Arguments are `{ email, template, code, id }`.
`template` is `magic` or `otp`. `id` is the challenge id so the app can build a magic URL.
The browser secret is not an argument and is not written into the job. If the action's
validators reject `id` or `code`, the route answers `sendEmail does not accept the arguments`,
rolls the challenge back, and keeps the rate-limit attempt. The idempotency key is `auth:`
plus a random id. The tenant is `(no tenant)`. Logs do not contain the address, the code,
the secret, or a token.

Challenges last one hour. The email code is 8 digits. The browser secret is 32 random
bytes, base64url without padding. Both are stored only as SHA-256 hex (`email_code_hash`,
`browser_secret_hash`). `phc` is null. Lookup is `id` plus `browser_secret_hash`.
`email_code_hash` stays non-unique. There is no `ON CONFLICT DO NOTHING`. A duplicate id
is 409 `duplicate challenge (23505)`. The Postgres message is not logged.

- `POST /auth/email/magic` and `POST /auth/email/otp` with `{ email }`. After `consume`
  (scope `otp`: the IP and the SHA-256 hex of the lowercase email), a verified user stores
  a challenge of that kind and schedules `sendEmail`. The response is always
  `{ message, id, browserSecret }` with message `check your email`, whether or not the
  email exists. An unknown or unverified email stores nothing (the `id` is not a row).
  The attempt is kept, including that dummy start.
- `POST /auth/email/magic/complete` and `POST /auth/email/otp/complete` with
  `{ id, browserSecret, code }`. A missing field is `invalid json` before `consume` and
  before any update. A code that is not 8 digits is `invalid code` before `consume`.
  The account subject is the SHA-256 hex of `challenge:` plus the `id` from the
  request. It is charged whether or not a row matches and whether or not the
  browser secret is right. `consume` runs before the locked read that can mark
  the row. One transaction locks the row
  (`SELECT … FOR UPDATE`). A missing row, a wrong code, a kind mismatch, a non-null
  `phc`, an expiry, or an already consumed row is `invalid code`. That failure rolls
  back and does not set `consumed_at`, so a later POST from the original browser still
  signs in. A request that never presented the browser secret does not touch the row
  either. If `auth_verified_emails` no longer points at that user, the result is the same
  and the row stays. A disabled user consumes the challenge, appends `sign_in_failure`,
  commits, and answers 401 `NOT_LOGGED_IN` with no session and no refund. Success
  consumes the row, inserts the session, appends `sign_in_success` with `meta` `{}`,
  signs the access token on a second pool connection, commits, refunds the complete
  attempt, and returns `{ accessToken, refreshToken }`. If that user has an active TOTP
  factor, the same transaction stores an MFA challenge instead of a session, does not
  append `sign_in_success`, still refunds, and the body is `{ mfaRequired, id, mfaToken }`.
  See TOTP.

The hourly sweeper deletes expired unconsumed challenges of every kind (`verify_email`,
`recovery`, `magic`, and `otp`), in batches of 5000, up to 8 batches a pass, using
`auth_challenges_expires`. It repeats while a batch deletes 5000 rows. Consumed rows stay.
The next hour continues. A database error is logged as a fixed Spanish string.

Client strings: `check your email`, `invalid code`, `invalid json`, `invalid email`,
`too many attempts` (429, `Retry-After`), `native auth is off`, `method unavailable`,
`sendEmail is required`, `sendEmail must be an internalAction`,
`sendEmail does not accept the arguments`, `duplicate challenge (23505)`, `NOT_LOGGED_IN`, and the
session cap strings from password sign-in (`too many sessions`,
`too many outstanding refresh tokens`, `duplicate session (23505)`, `duplicate refresh (23505)`).
An internal failure is 500 `internal error`.

## TOTP and backup codes

`POST /auth/totp/enroll`, `POST /auth/totp/enroll/complete`, `POST /auth/totp/verify`,
`POST /auth/totp/backup/regenerate`, and `POST /auth/totp/remove`. A request that carries
`Origin` uses the same rule as the password routes. `OPTIONS` is the same preflight.
Enroll start does not read the client IP. The other four do, with the same
`HeaderMap::iter` rule.

Enroll, enroll complete, regeneration, and removal run only when native auth is on and
`native.methods` includes `totp`. Otherwise the body is `native auth is off` or
`method unavailable` (400). `totp` is stored the same way as `password`. Verify does
not check that list. A user who already has an **active** factor must present a code
even if `totp` was later removed from `methods`. A `pending` factor does not change
sign-in.

The secret is 20 random bytes, base32 without padding. It is stored only as ciphertext
(ChaCha20-Poly1305, AAD `totp:{user_id}`). A ciphertext copied onto another user does
not decrypt. Enroll returns `{ secret, otpauthUri }` once. The URI is
`otpauth://totp/Vitral:{label}?secret=…&issuer=Vitral&algorithm=SHA1&digits=6&period=30`.
The label is the verified email when one exists, otherwise the user id, percent-encoded.
Nothing after enroll start returns the secret. It is not written to logs, to
`auth_audit.meta`, or to a job. A dump without `VITRAL_MASTER_KEY` does not yield it.

RFC 6238: HMAC-SHA1, 6 digits, 30-second period. The current window and at most one
step on either side are accepted. `last_used_counter` is the accepted time step. A code
whose step is less than or equal to that counter is `invalid code` (anti-replay).
A wrong code, a reused code, a missing factor, and an unknown challenge are the same
text. Unauthenticated routes do not say whether a factor exists.

- `POST /auth/totp/enroll` with `{}` and a native access token. The sign-in must be recent,
  by the same rule as [passkey register](#passkeys): `auth_time` or the session's
  `created_at` within 10 minutes. Otherwise 401 `reauthentication required` and nothing is
  stored, so a stolen old session cannot lock the user out with a factor of its own. One
  row per user. A new
  enroll replaces a pending row and sets `expires_at` to 10 minutes. An active row is
  409 `a factor is already active` and is left as it is. A unique violation is 409
  `duplicate factor (23505)`. There is no `ON CONFLICT DO NOTHING`. A disabled user is
  401 `NOT_LOGGED_IN`.
- `POST /auth/totp/enroll/complete` with `{ code }`. The same 10-minute rule as enroll, before
  `consume`. Scope `totp`, account subject the
  user id, `consume` before decrypt. A matching code sets `status` to `active`, sets
  `last_used_counter`, clears `expires_at`, writes ten backup codes, appends
  `factor_add` with `meta` `{ "method": "totp" }`, and returns `{ backupCodes }` once.
  Only the SHA-256 of each code is stored. A wrong code leaves the row pending and
  returns no codes. The attempt is refunded only on success. Queues the `totp_enabled`
  notice.
- `POST /auth/totp/verify` completes a first factor or steps up a session.
  - `{ id, mfaToken, code }` or `{ id, mfaToken, backupCode }`. No session exists yet.
    The account subject is the user id on that challenge, or the SHA-256 hex of `mfa:`
    plus the id when the row is missing or the id is not a valid account subject.
    `consume` runs before the token compare and before decrypt. On success, one
    transaction consumes the challenge, consumes the backup code when that was the
    proof, inserts the session and the refresh token, appends `sign_in_success` with
    `meta` `{}`, and returns `{ accessToken, refreshToken }`. The access token carries
    `amr` of `[firstFactor, "totp"]` and `auth_time`. The attempt is refunded only then.
  - A bearer access token plus `{ code }` or `{ backupCode }` steps up that same
    session. The body is `{ accessToken }` only. The refresh token is not rotated and
    a second session is not opened. `amr` is `["totp"]` (the first factor is not known
    here) and `auth_time` is this issuance. A later refresh omits both claims.
- `POST /auth/totp/backup/regenerate` with `{ code }` (a current TOTP code, not a
  backup code). Deletes every backup row for the user, returns a new set once, and
  stores only hashes. Scope `totp`. Refund only on success.
- `POST /auth/totp/remove` with `{ code }` or `{ backupCode }`. Deletes the factor and
  every backup row. Appends `factor_remove` with `meta` `{ "method": "totp" }`. A later
  sign-in no longer requires TOTP. Queues the `totp_disabled` notice.

Regeneration and removal do not ask for a recent sign-in. They already ask for a code of the
active factor, which an old session alone does not have.

Password sign-in, password verify, the OAuth callback, and magic or OTP complete do
not insert a session and do not return `accessToken` or `refreshToken` when the user
has an active factor. They insert an `auth_mfa_challenges` row (hashed token, 5
minutes) and return `{ mfaRequired: true, id, mfaToken }`. That shape is the same for
every first factor. The first-factor attempt is still refunded, because that factor
succeeded. `sign_in_success` is written when verify commits the session. These routes
do not call `createUser` from the TOTP handlers, and backup codes do not go through
`sendEmail`.

A disabled user cannot enroll, verify, regenerate, or receive a session. On the login
verify, the code is checked first. A match then consumes the challenge, appends
`sign_in_failure`, commits, and answers 401 `NOT_LOGGED_IN`. The counter does not
advance, a backup code is not marked used, and the attempt is not refunded. A wrong
code stays `invalid code`. Bearer routes fail at session liveness with
`NOT_LOGGED_IN` before `consume`.

Backup codes are 10 characters from `23456789ABCDEFGHJKLMNPQRSTUVWXYZ`. Spaces and
hyphens are ignored and letters are uppercased before the hash. The second present of
a used code fails and does not open a session.

The hourly sweeper deletes expired pending enrollments and expired unconsumed MFA
challenges, in batches of 5000, up to 8 batches a pass. An active factor and a
consumed challenge stay. A database error is logged as a fixed Spanish string. The
Postgres message, the secret, the code, and the address are not logged.

Client strings: `invalid code`, `invalid json`, `a factor is already active`,
`duplicate factor (23505)`, `duplicate challenge (23505)`, `too many attempts` (429,
`Retry-After`), `native auth is off`, `method unavailable`, `origin not allowed`,
`NOT_LOGGED_IN`, `reauthentication required` (enroll and enroll complete), `token is required`,
`invalid token`, and the session cap strings from password sign-in. An internal failure is 500 `internal error`.

## Passkeys

`passkey` in `native.methods` turns the routes on. They also need native auth on and a
usable `native.rpID`. The verifier is `webauthn-rs`. Ceremony state stays in
`auth_passkey_challenges`. The client receives the challenge `id` and the WebAuthn
options, not a trusted blob to send back. Registration prefers a resident key
(`residentKey: preferred`, `requireResidentKey` false), requires user verification, and
asks for attestation `none`. The WebAuthn `user.id` is the Vitral `user_id` bytes, not
the email. A registration for a signed-in user sends `excludeCredentials` of that user's
existing passkeys. Passwordless authentication sends an empty `allowCredentials`. There
is no passwordless sign-up: an unknown credential does not call `createUser`.

Adding a passkey does not make password, OAuth, or email sign-in require a passkey.
An active TOTP factor still does, through the same `finish_sign_in` path. The first
factor recorded on that MFA challenge may be `passkey`.

The signature counter is the `counter` column. The row is read `SELECT … FOR UPDATE`.
The value copied into the verifier is that column. A reported counter `> 0` that is less
than or equal to the stored counter is rejected (`invalid code`). The stored counter
does not change and the user does not get a session. A greater counter is stored, in the
column and in `public_key`, before the session or the MFA challenge is inserted. If both
counters are 0, the assertion is accepted. A row whose `rp_id` is not the configured
`rpID` fails closed after a valid signature, and a new registration is refused while that
user still has a row for another RP ID. A config change cannot accept a ceremony for a
different RP.

A user may hold 10 passkeys. The eleventh register start or complete is 409
`too many passkeys`. The check takes advisory lock class `7243008` and counts the
rows. It does not use `ON CONFLICT DO NOTHING`.

Routes (POST only). `Origin`, when present, must be in `allowedOrigins` and a valid
origin for `rpID`. The client IP is the same `HeaderMap::iter` rule as the other auth
routes.

- `POST /auth/passkey/register/start` with a native access token and `{}`. The token's
  `auth_time` must be within 10 minutes, or `auth_sessions.created_at` for that `sid`
  must be within 10 minutes. A first-factor sign-in does not set `auth_time`, so a
  session that was just created is enough. After those 10 minutes the route answers
  401 `reauthentication required` and does not insert a challenge. That check is
  before `consume`. Returns the creation options and `id`. Replaces a previous
  unconsumed register challenge for that user. It spends the `passkey` scope (IP and
  account) and does not refund, including a successful start.
- `POST /auth/passkey/register/complete` with `{ id, credential, name? }`. The same
  10-minute rule as start, also before `consume`. Verifies the registration, inserts
  the row, and appends `factor_add` with `meta` `{ "method": "passkey" }`. Returns
  `{ id, name }`. No session. `name` is 1–64 characters; omitted becomes `Passkey`.
  A success refunds the attempt and queues the `passkey_added` notice.
- `POST /auth/passkey/authenticate/start` with `{}`. No session. Discoverable. Returns
  the request options and `id`. An email, or any key other than `stepUp`, is
  `invalid json`. The IP attempt stays.
- `POST /auth/passkey/authenticate/complete` with `{ id, credential }`. Looks up
  `credential_id`, verifies, updates the counter, then `finish_sign_in` with factor
  `passkey`. Success returns access and refresh tokens and audits `sign_in_success`.
  There is no `amr` and no `auth_time`. An active TOTP factor returns
  `{ mfaRequired, id, mfaToken }` and no session. Unknown, wrong, replayed, or
  cloned-counter credentials are `invalid code`. A disabled user, after a valid
  signature, is `NOT_LOGGED_IN`. The response does not say whether the credential id
  exists.
- `POST /auth/passkey/list` returns `{ passkeys: [{ id, name, transports, createdAt, credentialId }] }`
  for the bearer. No public key. A bearer is enough: list does not check the 10-minute window.
- `POST /auth/passkey/rename` with `{ id, name }` updates the owner's row. A bearer is enough.
- `POST /auth/passkey/remove` with `{ id }` uses the same 10-minute rule as register
  (`auth_time` or `created_at`), before `consume`. Otherwise 401 `reauthentication required`.
  On success it deletes the owner's row and appends `factor_remove` with `meta`
  `{ "method": "passkey" }`. Other passkeys stay. A later authenticate of the removed
  credential fails. Queues the `passkey_removed` notice.

Step-up: `POST /auth/passkey/authenticate/start` with `{ "stepUp": true }` and a native
bearer stores kind `step_up`. Complete returns `{ accessToken }` for that same session.
It does not open a second session and does not rotate the refresh token. `amr` is
`["passkey"]` and `auth_time` is set. A refresh does not copy them. The credential must
belong to the bearer. There is no `sign_in_success` on step-up.

A disabled user cannot register, authenticate, list, rename, remove, step up, or receive
a session. Bearer routes fail at session liveness with `NOT_LOGGED_IN` before `consume`.
Register start, register complete, and remove also answer 401 `reauthentication required`
when neither `auth_time` nor the session's `created_at` is within 10 minutes. That check
is before `consume`. List and rename do not make it.
Passwordless authenticate checks the flag after a valid signature, consumes the
challenge, appends `sign_in_failure`, leaves the counter unchanged, and does not refund.

Scope `passkey` is 15 minutes, 10 per IP, 5 per account. The sixth failed authenticate
complete for one account is 429 `too many attempts` with `Retry-After`, while the IP
bucket (10) still has room when start was used once. Passwordless start keeps its IP
attempt. Register start spends the IP and the account and does not refund, so the sixth
register start for one account in the window is 429. Complete refunds only on success.
A 401 `reauthentication required` is before `consume` and does not spend the bucket.

The hourly sweeper deletes `auth_passkey_challenges` rows with `expires_at` in the past,
consumed or not, in batches of 5000, up to 8 batches a pass. A challenge that has not
expired stays, consumed or not. `lock_challenge` still ignores an expired row.

Client strings: `invalid code`, `invalid json`, `passkey is not configured`,
`too many passkeys`, `duplicate passkey (23505)`, `duplicate challenge (23505)`,
`too many attempts` (429, `Retry-After`), `reauthentication required`,
`native auth is off`, `method unavailable`, `origin not allowed`, `NOT_LOGGED_IN`,
`invalid token`, and `internal error`.

## Admin and import

Auth admin adds `/admin/auth/*` (list users and sessions, revoke one or all, disable, enable,
reveal an email, rotate a compromised signing key, read the audit, import) behind the
`auth:admin` scope on `admin_keys`, a
bulk import (`vitral auth import`, and `POST /admin/auth/import` behind
`VITRAL_AUTH_IMPORT`), and the redacted Data Browser view. See
[auth-admin.md](auth-admin.md), [auth-import.md](auth-import.md), and
[data-browser.md](data-browser.md).

## Still open

A shorter inactivity timeout for a SPA can replace the 30 day refresh check without rewriting
`auth_sessions`. The common-password list is still not vendored. The one-replica grace cache
for refresh is unchanged. The browser client is [auth-client.md](auth-client.md).
