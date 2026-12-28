# Auth import

Bulk import of native-auth users. This page is a contract: an exporter
(for example the Better Auth exporter) writes this format, and the engine keeps reading it.
The format is versioned. Version 1 is described here and does not change; a later version
gets a new `version` number and its own section.

> **The file holds secrets.** A record can carry a TOTP secret, which is a live second
> factor, and password hashes. Keep the file on encrypted disk, do not commit it, do not mail
> it, and delete it after the run. The engine never writes it to a log, and the report never
> repeats a line.

## Entry points

```bash
vitral auth import users.jsonl --dry-run
vitral auth import users.jsonl
```

- Needs `DATABASE_URL`. Needs `VITRAL_MASTER_KEY` only when a record has `totp`; without it
  that record is `invalid` `master_key_missing` and the rest of the file still runs.
- Applies the schema and does not boot the engine (like `vitral auth rotate-key`).
- The file is read before the database is opened, at most 256 MiB.
- The JSON report goes to stdout. A one-line summary goes to stderr.
- Exit codes: **0** clean (every record `created` or `unchanged`), **3** at least one
  `conflict` or `invalid`, **1** an error (unreadable file, unsupported format, more than
  100 000 records, another import running, a database failure; an aborted run still prints
  its report first), **4** the run finished and its records are committed, but the run's
  `auth_audit` `import` row could not be written (the report is printed first, with
  `auditWritten: false`) and no record was `conflict` or `invalid`.
- Precedence is **1 > 3 > 4 > 0**: an aborted run is 1, a run with a `conflict` or `invalid`
  is 3 even when its audit row also failed, and 4 is only a run with neither whose audit row
  failed. So 1 and 3 do not tell you whether the audit was written: check `auditWritten` in
  the report (absent means written; `false` means not written). Whenever the audit was not
  written, stderr also carries a warning line (no ids, no emails), whatever the exit code.
  The meanings of 0, 3, and 1 do not change.

`POST /admin/auth/import?dryRun=true|false` runs the same code over HTTP, behind
`auth:admin` and `VITRAL_AUTH_IMPORT`, with a 16 MiB body. See
[auth-admin.md](auth-admin.md#import-over-http).

Memory over HTTP: each process reads at most 2 import bodies at once
(`auth_admin::MAX_IMPORT_UPLOADS`; the next upload is **429** `uploads_busy` and its body is
not read), and runs at most 1 import (**429** `busy`). The run keeps its body until it ends.
So the worst case for buffered bodies is 3 × 16 MiB = 48 MiB per process, plus the run's own
working memory (no hash is computed during the import). A body that finished reading while
another import runs is answered **429** `busy` and dropped at once. The CLI reads its file
(up to 256 MiB) once and is not bound by this.

The import does **not** call `createUser`. The app migrates its own user rows with the same
ids, separately.

## Format v1

JSONL: UTF-8, one JSON value per line, lines separated by LF. Blank lines are skipped. Line 1
is the header and must be exactly this object (key order and whitespace do not matter, no
other key):

```json
{"format":"vitral-auth-import","version":1}
```

Any other first line is a whole-file error, `unsupported format` (`unsupported_format`),
and nothing is processed. Every other line is one record:

```json
{"userId":"usr_123",
 "verifiedEmails":["ana@example.com"],
 "password":{"format":"better-auth-scrypt","hash":"<32 hex>:<128 hex>"},
 "accounts":[{"provider":"google","providerAccountId":"10834…"},{"provider":"github","providerAccountId":"583231"}],
 "totp":{"secretBase32":"JBSWY3DPEHPK3PXP","digits":6,"period":30,"algorithm":"SHA1"},
 "disabled":false}
```

(Shown on several lines for reading; in the file each record is one line.)

| Field | Rule |
|---|---|
| `userId` | Required string. 1–256 characters, no whitespace or control characters. Stored as given. This is the id the app already uses. |
| `verifiedEmails` | Optional array of 0–5 strings. Each is trimmed and lowercased with the sign-up rule (3–254 bytes, one `@`, a dot in the domain). Only verified addresses belong here: sign-in looks users up by verified email. |
| `password` | Optional object `{format, hash}`. `format` is `phc` or `better-auth-scrypt`. |
| `accounts` | Optional array of 0–4 `{provider, providerAccountId}`. `provider` is `google`, `github` or `claude`. `providerAccountId` is 1–256 characters, no whitespace or control characters. Google is the `sub`. GitHub is the numeric `id` in decimal digits. Claude is the `sub`, and it is valid only if the engine uses the same OAuth app that issued it: each Claude app gets a different `sub` for the same person. No provider tokens. |
| `totp` | Optional object. `secretBase32` is RFC 4648 base32 of the HMAC key bytes (the value an authenticator app holds), case-insensitive, trailing `=` allowed, decoding to 10–64 bytes. `digits`, `period`, and `algorithm` are optional; when present they must be `6`, `30`, and `"SHA1"`. |
| `disabled` | Optional boolean. `true` stores `disabled_at = now()`. |

Passwords:

- `phc`: an argon2id PHC that the engine verifies today (`$argon2id$v=19$m=…,t=…,p=…$…$…`
  within the verify caps), or a scrypt PHC within the scrypt caps
  (`$scrypt$ln=…,r=…,p=…$<salt>$<hash>`). See [auth-area.md](auth-area.md#imported-scrypt).
- `better-auth-scrypt`: Better Auth's `"<saltHex>:<keyHex>"` (32 lowercase or uppercase hex
  characters, a colon, 128 hex characters). Better Auth uses scrypt with N=16384, r=16, p=1,
  a 64-byte key, the salt hex **string's UTF-8 bytes** as the salt, and the NFKC form of the
  password. It is stored as `$scrypt$ln=14,r=16,p=1$<b64(salt hex text)>$<b64(key bytes)>`.
  The first successful sign-in rewrites it to argon2id.
- Every scrypt verify (`phc` or `better-auth-scrypt`) tries the password bytes as typed first
  and the NFKC form only if that fails and NFKC changes the password. A generic scrypt `phc`
  from a system that did not normalize keeps working; a Better Auth hash keeps working with a
  decomposed input. The fallback is a second scrypt run under the same pool permits (memory
  cap unchanged, at most twice the time of one verify).
- No hash is computed during the import; only the shape and the caps are checked.

Not in the format: passkeys, backup codes, sessions, profile fields (name, picture). An
unknown key anywhere is `invalid` `unknown_field`.

**Usable-method rule.** A record needs at least one verified email or one account. A password
needs a verified email (`password_without_verified_email`), because password sign-in finds the
user by verified email. A record with neither is `no_method`; `totp` alone is not a method.

**Limits.** A line is at most 16 KiB (`line_too_long`). At most 100 000 records per run
(otherwise a whole-file error, `too_many_records`, nothing processed).

## Outcomes

Each record ends as exactly one of:

| Outcome | Meaning |
|---|---|
| `created` | The user did not exist. Its rows were inserted (in a dry-run: would be). |
| `unchanged` | The user exists and already has everything the record brings. Nothing was written. |
| `conflict` | The record collides with stored data. Nothing was written for it. |
| `invalid` | The line failed validation. Nothing was written for it. |

Idempotency, decided per record and keyed by `userId`:

- **In the file, before any write:** a repeated `userId`, a repeated email (after
  lowercasing), or a repeated `(provider, providerAccountId)` makes the second and later
  occurrences `invalid` `duplicate_in_file`. Only records that passed validation count. This
  runs the same in a dry-run and a live run.
- **`conflict` `email_taken` / `account_taken`:** an email or an account in the record belongs
  to a different `user_id`.
- **The user exists** (its id is in `auth_verified_emails`, `auth_passwords`,
  `auth_accounts`, or `auth_users`):
  - If the record's keys are a **subset** of what is stored (every email and account is
    already this user's, a password row exists if the record has a password, an active TOTP
    row exists if the record has `totp`), the outcome is **`unchanged`**.
  - Hash values, secret values, and `disabled` are not compared. A rehash after sign-in, a
    password change, or an admin enable does not turn into a conflict.
  - Anything else is `conflict` `user_exists_differs`.
- Nothing is ever overwritten. There is no merge mode in v1.
- Otherwise the record is **`created`**: plain inserts, no `ON CONFLICT`, into `auth_users`
  (`imported_at = now()`, `disabled_at`), `auth_passwords`, `auth_verified_emails`
  (`verified_at = now()`), `auth_accounts`, and `auth_totp` (`status = 'active'`,
  `confirmed_at = now()`, `last_used_counter = NULL`, the secret sealed with
  `VITRAL_MASTER_KEY`, AAD `totp:{userId}`). A unique violation during those inserts (a live
  sign-up or OAuth raced the import) rolls the record back and reports `conflict` with the
  matching reason.

Running the same file again is safe: everything it created comes back `unchanged` and the
tables do not change.

## Transactions, dry-run, and failures

- One transaction per record, applied in file order.
- Each record takes advisory class `7243008` on its sorted email and account keys (the OAuth
  derivation: `email\n<sha256>` and `account\n<provider>\n<id>`), then class `7243006` on the
  `userId`. That is the OAuth order, so there is no lock cycle. A record retries up to 3 times
  on `40001` / `40P01`.
- The whole run holds a session-level advisory lock (`7243009`, keyed on the schema). A second
  import, from the CLI, HTTP, or another process, fails with `an import is already running`.
- **Dry-run runs the same code and ends every record with `ROLLBACK`** instead of `COMMIT`,
  and writes no audit row. For the same database state, the dry-run report equals the live
  report except `dryRun` and `elapsedMs`, and no `auth_*` table, no `auth_audit` row, and no
  sequence changes.
- **Partial failure.** If the database fails in the middle, the records already committed
  stay. The run stops and the report has `aborted: true` and `lastLine` (the line that could
  not be applied; later lines were not tried). Running the same file again resumes: the
  committed records come back `unchanged`. There is no progress table.
- **Audit.** A live run appends one `auth_audit` `import` row at the end, with `meta`
  `{created, unchanged, conflict, invalid, via: "cli"|"http", actor, key_id?}` (`actor` is
  `cli`, `admin_token`, or `vak`), plus `aborted: true` when it stopped early. A dry-run
  appends nothing. If that row cannot be written, the records are already committed: the
  report is still returned, with `auditWritten: false`, the failure is logged (no ids, no
  emails), the CLI exits 4, and HTTP answers 200 with that report. Running the same file
  again reports the records `unchanged` and writes a new audit row.

## Report

```json
{"format":1,"dryRun":true,"aborted":false,
 "totals":{"records":1200,"created":1180,"unchanged":10,"conflict":5,"invalid":5},
 "factors":{"password":1100,"passwordScrypt":1100,"verifiedEmail":1190,"google":300,"github":50,"totp":20,"disabled":3},
 "problems":[{"line":17,"userId":"usr_9","outcome":"conflict","reason":"email_taken"},
             {"line":40,"outcome":"invalid","reason":"bad_hash"}],
 "problemsTruncated":false,"elapsedMs":812}
```

- `format` is the report version (1).
- `totals.records` counts record lines (not the header, not blank lines).
- `factors` counts the `created` records (in a dry-run, the ones that would be created):
  with a password, with a scrypt password, with at least one verified email, with a Google
  account, with a GitHub account, with a Claude account, with TOTP, and disabled. `claude` appears
  only when it is not 0.
- `problems` lists every `conflict` and `invalid`, at most 1000 entries
  (`problemsTruncated: true` past that; the totals still count all). `line` is the 1-based
  line number in the file (the header is line 1).
- `userId` appears only when it parsed and is valid, and never when it contains `@`.
- `lastLine` appears only with `aborted: true`.
- `auditWritten` appears only as `false`, on a live run whose `import` audit row could not be
  written (see "Audit"). When the row was written, and in a dry-run, the field is absent. A
  reader that does not know the field can ignore it; the input format stays `version: 1`.
- The report never contains an email, a hash, a secret, or the text of a line.

Reason codes (stable, snake_case):

| Reason | Outcome | When |
|---|---|---|
| `bad_json` | invalid | Not a JSON object, not UTF-8, or a field of the wrong type (`disabled` not a boolean) |
| `unknown_field` | invalid | A key outside the format, at the top level or inside `password`, `accounts[]`, `totp` |
| `bad_user_id` | invalid | `userId` missing, not a string, empty, too long, or with whitespace / control characters |
| `bad_email` | invalid | `verifiedEmails` not an array of at most 5 valid addresses |
| `bad_hash` | invalid | `password` malformed, unknown `format`, or a hash with the wrong shape |
| `hash_over_cap` | invalid | A PHC with parameters over the verify caps (memory, work, version) |
| `bad_provider` | invalid | `accounts` not an array of at most 4 objects, or a provider other than `google` / `github` / `claude` |
| `bad_account_id` | invalid | `providerAccountId` missing or invalid; a GitHub id that is not decimal digits |
| `totp_params` | invalid | `digits`, `period`, or `algorithm` other than 6, 30, `SHA1`; `totp` not an object |
| `bad_totp_secret` | invalid | `secretBase32` missing, not base32, or not 10–64 bytes |
| `master_key_missing` | invalid | `totp` present and no `VITRAL_MASTER_KEY` |
| `password_without_verified_email` | invalid | A password and no verified email |
| `no_method` | invalid | No verified email and no account |
| `duplicate_in_file` | invalid | The `userId`, an email, or an account already appeared earlier in the file |
| `line_too_long` | invalid | The line is over 16 KiB |
| `email_taken` | conflict | An email belongs to another user |
| `account_taken` | conflict | An account belongs to another user |
| `user_exists_differs` | conflict | The user exists and the record brings something it does not have |

## Known limits

- An imported TOTP starts with `last_used_counter = NULL`: a code used on the old system in
  the last ~90 s can be accepted once more.
- Backup codes are not imported. Users with TOTP regenerate them
  (`POST /auth/totp/backup/regenerate`).
- `members.userId` rows that carry another issuer (`<old iss>|<id>`) are not rewritten by the
  import. That is the app's migration.
- The argon2id rewrite after sign-in hashes the password as typed (not its NFKC form). A Better
  Auth user whose password changes under NFKC signs in afterwards with the form they typed the
  first time.

## Appendix: from Better Auth

Map each Better Auth user to one record. Check field names against the Better Auth version
the app pins.

| Better Auth | Record |
|---|---|
| `user.id` | `userId` |
| `user.email` when `user.emailVerified` is true | `verifiedEmails: [email]` |
| `account` with `providerId: "credential"`: `account.password` (`salt:key`) | `password: {format: "better-auth-scrypt", hash}` |
| `account` with `providerId: "google"` / `"github"`: `account.accountId` | `accounts: [{provider, providerAccountId}]` |
| `account` of a Claude provider you configured, under the id you gave it: `account.accountId` | `accounts: [{provider: "claude", providerAccountId}]`, only if the engine keeps that OAuth app |
| `twoFactor.secret` (plugin enabled for the user) | Decrypt it with `BETTER_AUTH_SECRET`, then base32 of its UTF-8 bytes → `totp.secretBase32` |
| `user.banned` | `disabled` |

- Passkeys, backup codes, and sessions are not imported. Count them separately so the
  migration report can say how many users must re-register a passkey or regenerate codes.
- Users whose email is not verified and who have only a password cannot sign in after the
  import (and signing up again would create a new user id). Exclude them from the file and
  count them. Exporting those addresses as verified is a trust decision for the operator.
- Dry-run first, read the report, then run live with the same file:

```bash
vitral auth import users.jsonl --dry-run > report.json; echo "exit $?"
vitral auth import users.jsonl > report.json; echo "exit $?"
shred -u users.jsonl
```
