# Mutation idempotency keys

A client mutation may carry `idempotencyKey` on the WebSocket `mutation` message or in the
`POST /api/mutation` body. The key is 1–128 characters of `[A-Za-z0-9_.:-]`. The engine stores
the result in `mutation_keys` (not a document table; scenes cannot read it), scoped by tenant
and principal: the user's `tokenIdentifier`, or `issuer|subject` when that claim is missing
or empty. If neither is available the key is rejected (`idempotencyKey without a principal`) instead
of sharing an empty principal. A server key uses `server:<scope>` (`server:*` when the key has
no scope). The same key with a different function or arguments is rejected
and writes nothing. A failed mutation, including a tenant limit, rolls the key back with the
transaction, so the same key can run again.

A replay returns the stored result with `replayed: true` and empty `logLines`. It does not run
the handler and does not spend a mutation rate token (see "Replay and access" below: it can
still be refused). `authenticated` includes `"idempotency": true` so a client knows a resend will
not apply twice.

## Replay and access

A replay never skips the function's `access` (`docs/operations/access.md`). Before returning the
stored result the engine runs **only the gate** (no handler, read-only, same prelude code and same
`members` read as a normal call) with the caller's *current* identity and data. It costs one isolate
and one read and spends a *query* rate token, never a mutation token. Because it needs an isolate, a
replay of a rule mode competes for the isolate pool like any query: if the pool is saturated it fails
with an engine error (`server busy`) instead of being served from the stored row. `public`, `custom` and
no-`access` replays never start an isolate.

| `access` of the mutation | What a replay checks |
|---|---|
| `member`, `admin`, `{ role }`, `{ member }`, `self`, `user`, `server`, `project` | The whole gate, with current data. If it denies, the caller gets the **same error as a fresh call** (`no access to this tenant`, `not authenticated`, …; 400), no `replayed`, and the key row **stays**: if access comes back within the TTL the replay serves again, with the original result and commit. |
| `{ public }` | Only the credential (HTTP checks the key or JWT on every request; the WebSocket follows the usual revocation rule). There is no rule to re-run. |
| `{ custom }` | **Nothing: the replay is refused** with `replay not available: custom access` (400 over HTTP, `{"type":"error"}` over WebSocket, no `replayed`). Its only rule lives in the handler and a replay must not run it again. The key row stays, so the mutation never runs twice. |
| no `access` (only under `VITRAL_ACCESS=warn`) | As before: the credential and the key's scope. **Residual risk**: a caller who lost access can still read their own stored result for up to the TTL. It disappears with `enforce`; the startup warning names these functions. |

The result is stored only if the mutation committed, so `replay not available: custom access` means
the mutation **was applied** with that key; its result is simply not delivered. `VitralClient`
rejects it with `VitralMutationError` (`code: "replay_unavailable"`, `maybeApplied: true`), with or
without `queueWhileDisconnected`, and does not resend it. `VitralHttpClient` sets
`VitralHttpError.maybeApplied` to `true` for that text. Do not retry it with another key: read the
state instead. If you need replays on a mutation with its own rule, use an engine mode.

A resend denied by the gate is ambiguous too. The key row exists only if the mutation committed, so
when `VitralClient` resends a queued mutation (`queueWhileDisconnected`) and the gate denies it
(`no access to this tenant`, `not authenticated`, …), the original send may already have been applied.
The client rejects with a plain `Error`, not `VitralMutationError`, so `maybeApplied` is not set:
treat a denial on a call that was queued and sent before a disconnect as "maybe applied" and read
the state before retrying with a new key.

Two concurrent calls with the same key are not affected: the one that loses the `INSERT` already ran
its own handler, and with it the gate, in that transaction.

## TTL: `VITRAL_MUTATION_KEY_TTL_HOURS`

Default 24, capped at 24. Missing, non-positive or non-numeric values also mean 24. The cap
matches `commits` retention (rows older than 24 hours are deleted): a replay has to be able to
name that commit. The sweeper deletes expired keys once an hour, in batches of 1,000, until a
batch comes back short. It yields between batches and stops a pass after 30 seconds; the next
hour continues. The number of rows deleted is logged. Near the TTL, `lookup` and the insert's
`now()` can disagree; a replay that no longer sees the row retries the attempt (bounded), it
does not fail the call.

Two server keys with the same scope share a key space, because `Principal::Server` stores the
scope and not the key id. Stored results can be large, and the table does not count toward the
tenant's storage quota. It grows with the mutation rate times the TTL.
