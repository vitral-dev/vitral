# Action steps (`effects`) and their retention

Every `ctx.fetch` and `ctx.runMutation` of an action that runs as a job is a step stored in the
`effects` table (`<idempotencyKey>:<n>`): a retry replays the stored result instead of calling
again. That copy holds the full `fetch` response (body and headers), which may carry message text,
model output or credentials. G7 of the unification plan bounds it. Everything below is **off by
default**; without it the engine behaves as before.

## Retention: `VITRAL_EFFECTS_RETENTION_DAYS`

With `VITRAL_EFFECTS_RETENTION_DAYS=N` (N ≥ 1), the job loop deletes, once an hour, the steps older
than N days whose job is no longer `pending` or `running` (it finished, failed for good, or was
already purged by `VITRAL_JOB_RETENTION_DAYS`). 2xx responses included: they no longer stay forever.
A live job keeps its steps, so its retry still replays them. Rows from before the `job_key` column
are tied to their job through the key. The delete runs in batches of 1,000 (at most 50,000 rows per
pass) on the `effects_at` and `jobs_active_key` indexes.

Effect on scenes: a live job keeps its steps whatever N is. What N bounds is how long a reused
`idempotencyKey` stays de-duplicated: `jobs.idempotency_key` is not unique, so a scene that schedules
the same key twice (a duplicated webhook, say) replays the old steps only while they exist. After N
days, a **new** job with that key runs its `fetch` and `runMutation` steps again. Pick N above the
longest time a key can come back, or de-duplicate in the mutation that schedules (a document per
key).

## Responses that should not be stored

- **Per call:** `ctx.fetch(url, { sensitive: true })` stores only the status (and `bodyTooLarge`):
  `{ status, headers: {}, body: "", redacted: true }`. The run that made the call gets the full
  response. A retry after that step gets the stored copy, without calling again, so the scene must
  save what it needs (encrypted, with `runMutation`) in the next step, or treat `redacted: true` as
  "start over". Use it for OAuth code exchanges (Meta's `oauth/access_token`) and anything that
  returns a secret.
- **For every call:** `VITRAL_EFFECTS_REDACT_SECRETS=1` stores a copy of each response where the
  fields named `access_token`, `refresh_token`, `id_token`, `token`, `auth_token`, `bearer_token`,
  `session_token`, `client_secret`, `secret`, `password`, `api_key` or `private_key` (any case, with
  or without `_`/`-`, at any depth of a JSON body, or in an `x-www-form-urlencoded` body) are
  `"[redacted]"`, and without `set-cookie`. Only when something was removed does the copy carry
  `redacted: true`. The run that made the call still gets the original. A retry gets the literal
  string `"[redacted]"` in those fields: if `redacted` is true, don't use the body (don't save that
  token); start the flow again.

An httpAction stores no steps, so none of this applies to it. `commits` (24 h, values up to 128
bytes) is not covered: a short message still enters it.
