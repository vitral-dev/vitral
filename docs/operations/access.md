# Access for public functions (`access`)

A public `query`, `mutation`, `action` or `httpAction` can declare who may call it. The engine checks this
**after validating the arguments and before the handler**: if the check fails, the handler does not
run and nothing is written.

```ts
query("listTasks", { args: { tenantId: v.string() }, access: "member", handler });
mutation("memberSetRole", { args: { tenantId: v.string(), /* … */ }, access: { role: ["admin"] }, handler });
httpAction({ path: "/hooks/events", method: "POST", access: { public: "webhook signed with HMAC" }, handler });
```

## Modes

`T` is `args.tenantId` (always the top-level one; tenant modes require a mandatory
`tenantId: v.string()`). "Key T" is a key scoped to T; "key X" is a key scoped to another tenant.

| Mode | JWT user | Project key | Key T | Key X | `system` |
|---|---|---|---|---|---|
| `"member"` | with a row in `members` for T | yes | yes | no | yes |
| `"admin"` | row in T with the `admin` or `owner` token | yes | **no** | no | yes |
| `{ role: [...] }` | row in T with one of those tokens | yes | **no** | no | yes |
| `{ member: { table, userField, role } }` | row in that table (with `role`, one of those tokens) | yes | yes without `role`; **no** with `role` | no | yes |
| `"self"` | if `tokenIdentifier === T` | yes | no | no | yes |
| `"user"` | anyone | yes | no | no | yes |
| `"server"` (not in httpAction) | no | yes | yes, if the function takes `tenantId` and it is T | no | yes |
| `"project"` | no | yes | no | no | yes |
| `{ public: "reason" }` | yes | yes | yes | yes | yes |
| `{ custom: "reason" }` | the handler decides | | | | yes |

- `public` and `custom` carry a reason of at least 8 letters or digits; a bare `"public"` is an error.
- **Roles as tokens.** The document's `role` is split on commas, with no `trim`: `"admin,member"` has
  `admin`; `"admin, owner"` does not have `owner` (the token is ` owner`); an empty value or a
  non-string has none. The same holds at the gate and in `ctx.auth.requireMember(t, { role })`. Three
  edge cases follow: asking for a compound role (`{ role: "admin,member" }`) does not match a row that
  has exactly that text (you ask for one token: `"admin"`); `{ role: "" }` matches nothing; and
  `{ role: null }` rejects the scoped key and every user.
- **A key scoped to a tenant is not an admin.** `admin`, `{ role }` and `requireMember(t, { role })`
  only let through the project-wide key or a user with the token.
- **`system`** (job, cron, migration: null identity) does not go through the gate: its call comes from
  the scene's code. A `ctx.runMutation` from an httpAction carries the httpAction's identity.
- **httpAction.** Only `{ public: "reason" }`, `user` and `project`. It has no `args`, so there is no
  tenant: `server` would let through only the project key, same as `project`, so it is a load error
  (the message suggests `project`), and so are `member`, `admin`, `role`, `self` and `custom`.
  The name `http:…` belongs to routes: a `query`, `mutation` or `internalAction` with that name does
  not load. A route without `access` counts as undeclared public (a warning under `warn`, an error
  under `enforce`).
  Without a credential, 401 `not authenticated`; with another kind of credential,
  403 `no access` (no access). A route without `access` under `enforce` (only if the `access` was
  computed at run time and startup did not see it) answers 403 `no access`, also to a caller with no
  credential. A rejected `query` or `mutation` answers 400 with `no access to this tenant` (no access
  to this tenant), `no access` or `not authenticated`; under `enforce`, one that arrives without
  `access` (computed at run time) answers `access not declared`. Neither of
  these two cases is reachable if startup passed.
- The gate reads `members` with the same `.where` as `requireMember`: the read enters the call's read
  set. If the member loses the row, their subscription is recomputed and receives the error.
  The data browser does not write these tables. `members`, and any `table` named in
  `{ member: { table } }`, is read-only there (`docs/operations/data-browser.md`). A
  `requireMember(tenant, { table })` that exists only inside a handler is not declared `access`,
  so that check cannot see the table.
  Every mode except `public` and `custom` marks the call as using identity: two users do not share an
  execution.

## `VITRAL_ACCESS`

| Value | A public `query`/`mutation`/`action`/`httpAction` **without** `access` |
|---|---|
| `warn` (default) | warning on stderr at startup; the function runs as before |
| `enforce` | startup fails and names every function that is missing it |

A public `action` is called with `POST /api/action` and takes `access` like a mutation: the gate runs
on its own before the handler, with the caller's identity. An action that is only meant for jobs and
crons should be an `internalAction`, which no client can call. One without `access` is a warning
under `warn` and an error under `enforce`, and `POST /api/action` refuses it (`access not declared`)
in both modes. A `"use node"` action takes the same modes, `{ custom }` included: its `ctx.auth` has
`getUserIdentity()`, `kind` and `serverKey()`, and it can call a query that checks membership as
the caller (see [Node actions](../node-actions.md#ctx)).
An invalid declaration (unknown
mode, `public` without a reason, `access` on an internal function, a tenant mode
without a mandatory `tenantId: v.string()`, `server`/`member`/`admin`/`role`/`self`/`custom` on an httpAction, or an `http:…` name that does not belong to an httpAction) is
an error in both modes. The mode belongs to each engine, not to the process.

At startup, stderr carries one line per function without `access`, the summary by mode and one line
for each `public`/`custom` with its reason.

## The scenes in this repo

Every scene that ships from the repo declares `access`, starts under `enforce` with no warning
(`tests/it/access_repo.rs`) and keeps the guard in its handler (`requireMember`, `membersRequireAdmin`,
`requireCaller`): the annotation copies that guard, it does not change it.

| Scene | Function | `access` |
|---|---|---|
| `board`, `catalog`, `effects`, `files`, `search`, `vectors`, `templates/scenes-repo/scenes/hello.ts` | the queries and mutations with `tenantId` | `"member"` |
| `members` | `memberAdd`, `memberSetRole`, `memberRemove` | `{ role: ["admin"] }` (not `"admin"`: an `owner` does not manage members) |
| | `membersList` | `"member"` |
| `templates/dev/scenes/notes.ts` | `myNotes`, `addNote` (the `tenantId` is the caller's `tokenIdentifier`, not an argument) | `"user"` |

`deliverPing` (`effects.ts`) is an `internalAction`: only jobs run it, no client can call it.
`ctx.scheduler.runAt` schedules an internal one the same way as a public one.

## A single namespace

All the `.ts` files in `SCENES_DIR` are concatenated into a single block, with no modules. A `const`,
`let` or `class` with the same name in two files aborts the load; a repeated `function` silently
shadows the earlier one. Each file prefixes its file-level names (for example `members*`/`MEMBERS_*`).
Reserved: the prelude globals (`query`, `mutation`, `action`, `internalQuery`,
`internalMutation`, `internalAction`, `httpAction`, `cronJobs`, `migration`, `defineTable`, `index`,
`searchIndex`, `vectorIndex`, `v`, `process`, `console`), `Date`, `Math.random`, `crypto`, anything
that starts with `__` and, as a registered function name, the `http:` prefix (it belongs to routes).

`tests/it/access_lint.rs` checks that the repo's scenes that are deployed together do not repeat names.

## Codegen and types

`scenes/vitral.d.ts` declares `Access` (query and mutation) and `HttpAccess` (`"user" | "project" |
{ public: string }`; no `server` and no tenant modes); `action` takes `access` like `mutation`. `vitral codegen`
writes into `api.d.ts` a comment `/** access: <mode>[ — reason] */` before each function (`access: undeclared`
if it is missing).

## Idempotency replay

A mutation repeated with the same `idempotencyKey` does not skip the gate. Before returning the stored
result the engine runs **only the gate** (no handler, read-only) with the current identity and data.
Details and table in `docs/operations/idempotency.md`.

| Mode | The replay |
|---|---|
| `member`, `admin`, `{ role }`, `{ member }`, `self`, `user`, `server`, `project` | checks the gate; if it rejects, the same error as a new call, without `replayed`, and the key stays (if you get access back within the TTL, it serves again) |
| `{ public }` | only the credential |
| `{ custom }` | is rejected: `replay not available: custom access` (400, the key stays and the mutation does not run again); the client sees it as `maybeApplied` |
| no `access` (only `warn`) | as before: **residual risk** until `enforce`; the startup warning names the function |

## Per-call membership memo

The gate and `ctx.auth.requireMember` read the `members` row **only once per call** (keyed by
`table`, `userField`, tenant). The memo lives in the state of that call and that attempt: it does not
carry over to the next call or to a mutation's retry (a revocation is seen on the next one), and a
write by the mutation (`insert`, `patch`, `delete`) clears it, so anything read after writing sees
what was written.

## `access` is a literal

The engine validates `access` once, at load. Write it as a literal (or from the scene's constants): if
you compute it with `process.env` and change that variable with `vitral env set`, the scene is
evaluated again with the new policy without Rust validating it. Each call carries the policy the
engine validated and the prelude compares it with its own: if they differ, the function fails with
`access changed from what loaded the scene (does it depend on process.env?); restart the engine`
until you restart the engine. This applies to a `query`, a `mutation` and an `httpAction` route
(including the case where the changed `access` is `undefined`: under `warn` that would open the route). A job or a cron
run of a public mutation (`system`) sees it too: it does not go through the gate, but it does go
through this comparison, and if the policy changed the handler does not run: the job fails the usual
way (one attempt spent, with its backoff; after the usual retries it ends up `failed`). If the policy
goes back to the one the engine validated, or you restart, a retry that is still alive runs. An
`internal*` function has no `access`: there is nothing to compare. The replay of a mutation with an
access rule sees it too, because it runs the gate; the replay of a `public` one or of a function
without `access` runs no isolate, so it never reaches the comparison (and is served with the policy
Rust validated, which is the earlier one).

## The scheduler and routes

An `httpAction` (`http:POST /…`) cannot be scheduled: a `ctx.scheduler.runAt` and a `cronJobs()` that
name it fail. It would run as `system`, and the route's gate lets `system` through. Schedule the
mutation or the `internalAction` that the route calls.

An old row does not run either. A pending job (or a cron run already enqueued, or a `crons` row)
created before the scheduler rejected `http:` and that names a route is not executed: the worker
claims it and marks it `failed` right away with `an http route cannot be scheduled` (an http: route cannot
be scheduled), with no retries and without touching the handler. The same happens if the route no
longer exists. The `crons` rows the scene does not declare are deleted at startup (`crons::sync`) and
a cron declared on a route prevents startup; no manual cleanup is needed, but a `failed` job stays in
`jobs` until `VITRAL_JOB_RETENTION_DAYS`.

## Migrating: `vitral access check`

Before moving to `VITRAL_ACCESS=enforce`, see what is missing without starting the server:

```
vitral access check [DIR] [--strict]
```

- `DIR` is the scenes folder (by default `SCENES_DIR`, then `./scenes`). It needs `DATABASE_URL`
  like `vitral codegen`: it really loads the scenes (the same function registry as startup, in
  `warn` mode, with `process.env` from the `env` table). It opens no ports, starts no workers and the
  registry writes nothing, but it **applies the schema** of the binary to the `DATABASE_URL` database
  (DDL and indexes): use it against a working database or with the same binary as the engine, not
  with a newer one against production.
  If `env` has rows it asks for `VITRAL_MASTER_KEY`. It does not validate the `cronJobs` (startup
  does: a function that does not exist or an `httpAction` as the target), so a directory that passes
  `--strict` may still fail to start because of that.
- One line per public function, `<name>\t<kind>\t<mode|MISSING>\t<reason or suggestion>`,
  and a summary by mode. A public `action` is listed like a query or mutation. Internal ones are not listed.
- The suggestion is text to paste, not a rewrite. It comes from reading the handler (a text heuristic,
  like the lint): `requireMember(args.tenantId)` with no options → `"member"`; with a literal
  `{ role: … }` → that `role`; a `// vitral:public — reason` marker → `{ custom: "reason" }`; a
  comparison `serverKey().tenantId === null` → `"project"` (unless with `getUserIdentity` or `||`); `ctx.auth.kind !== "server"` → `"server"`; an `httpAction` that calls `ctx.crypto.hmacSha256` → `{ public: "signed webhook" }`.
  With no evidence, the general advice is given. Review each one: the handler does not change and
  `requireMember` stays.
  Limits of the heuristic: it only reads the first `requireMember(` in the handler; it does not
  suggest `"project"` if the handler also calls `getUserIdentity` or the `=== null` is in a chain of
  `||` (the `requireSelf` guard lets a user through); if two files define the same name, the one
  loaded later wins, as with a repeated `function`.
- It exits with 0 even if something is missing. With `--strict`, it exits with an error if there is a
  function without `access`, an action included (the listing is printed anyway, before the error).
- With `GITHUB_ACTIONS=true` it adds a line `::warning title=access::<name> …` for each `MISSING`.

```
$ vitral access check scenes
closeTask	mutation	MISSING	access: { role: ["admin"] }
http:POST /hook	httpAction	MISSING	access: { public: "signed webhook" } (the handler checks the signature)
listTasks	query	MISSING	access: "member"
sync	action	MISSING	if a user credential is enough, add access: "user"; if it is open on purpose, access: { public: "reason" }
whoami	query	user	-
summary: 5 public functions · user=1 · without access=4
```

Before `enforce` becomes the default, run the command with `--strict` on every known scenes repo.

In push mode the npm developer CLI (`cli/src/lint.ts`, a port of `check_source`) lints the files it
bundles before `vitral dev`, `deploy` and `codegen`, and only warns. It lints the app's own scenes
only: the server code of component packages listed in `vitral.config.ts` is not access-linted by the
CLI, so a component author checks `access` in the package's own tests.

## What is missing

Nothing in the tool: `enforce` by default is a separate release.

