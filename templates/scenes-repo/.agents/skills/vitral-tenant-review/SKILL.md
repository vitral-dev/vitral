---
name: vitral-tenant-review
description: >
  Use before you finish any change to the scene files under scenes/, and when asked to review
  them: finds ways one tenant could read or write another tenant's data (queries or indexes without
  tenantId, reads by id with no tenant check, public functions without access, requireMember under the
  wrong access mode), plus Date, Math.random, network calls outside actions and unprefixed function
  names, then runs the access lint, the key scan and the neighbor test and reports findings as file:line.
---

# Tenant review of the scenes

You are reviewing `scenes/**/*.ts` of this application, not the engine. The caller chooses `tenantId`,
so every function must make sure that the tenant it reads and writes is the one `access` checked.
The rules are in [the vitral-db skill](../vitral-db/SKILL.md); this skill is how to check them. Read
every file in `scenes/` in full. Skip `scenes/members.ts` (a copy of the engine's members scene, not
yours to edit); `scenes/hello.ts` is an example the developer replaces, review it only if it is still
used.

## 1. Read the code

For each public `query`, `mutation`, `action` and `httpAction`, and each `internal*` function it calls,
look for these. Each finding is `file:line`, the rule, and the fix.

| Rule | What is wrong | Fix |
|---|---|---|
| `tenant-read` | `ctx.db.query(table)` with no equality `where` on `tenantId` (or `withIndex` whose first `q.eq` is not `tenantId`), or a `where` that takes the tenant from somewhere else than `args.tenantId` (a row, a constant). `ctx.db.search` and `ctx.db.vectorSearch` take `tenantId` in their spec: it must be `args.tenantId` | `.where({ tenantId: args.tenantId, ... })` |
| `tenant-index` | An `index(...)` whose first field is not `tenantId`. `searchIndex(...)` and `vectorIndex(...)` take one text or vector field and are scoped by `tenantId` when queried: that is checked under `tenant-read` | Put `tenantId` first in `index(...)` |
| `tenant-get` | `ctx.db.get(table, id)`, `ctx.db.patch(...)` or `ctx.db.delete(...)` on an id that comes from the arguments, with neither `{ tenantId: args.tenantId }` as the last argument (another tenant's row then reads as `null` or "does not exist") nor, right after the `get`, `if (!doc \|\| doc.tenantId !== args.tenantId)` before the row is used. The same for `ctx.storage.get`, `getUrl` and `delete` | Pass `{ tenantId: args.tenantId }` |
| `tenant-write` | `ctx.db.insert` whose `tenantId` is not `args.tenantId`, or a `patch` that tries to move a row to another tenant | Insert with the checked tenant |
| `no-access` | A public `query`, `mutation`, `action` or `httpAction` with no `access` key. Job-only work is `internalMutation` or `internalAction`, which take none | Declare the narrowest mode that fits |
| `wide-access` | `access: { public: ... }` or `{ custom: ... }` on a function that takes `tenantId`. `public` lets every caller pass for every tenant; `custom` makes the handler the only check, and it must call `requireMember` (or a helper marked `// vitral:access-helper — reason`) | Use `"member"`, `{ role: [...] }` or `"self"`; for customers who are not members, `"server"` called by the business's backend; or write the check |
| `member-mode` | `ctx.auth.requireMember` under `"self"` or `"user"` (there is no `members` row), or with a tenant other than `args.tenantId`; a tenant mode (`"member"`, `"admin"`, `"self"`, `{ role }`) whose `args` has no `tenantId: v.string()`; under `"user"` a tenant read from the arguments instead of `(await ctx.auth.getUserIdentity()).tokenIdentifier` | Match the mode to the tenant |
| `clock-random` | `Date`, `new Date`, `Date.now()`, `Math.random()` or the global `crypto` anywhere in a scene file, actions included (the engine throws). `ctx.crypto.hmacSha256` and `ctx.crypto.timingSafeEqual` are allowed | `ctx.now()` and `ctx.newId()` in a mutation; pass times to actions as arguments |
| `network` | A global `fetch`, or `ctx.fetch`, anywhere but an `action` | A mutation stores the intent and `ctx.scheduler.runAt(...)` schedules the action |
| `names` | A function name, table name or top-level helper without its file's prefix (all files share one namespace, tables included), or an `import` from another file in `scenes/` | Prefix it, remove the import |

The role form is `access: { role: ["admin"] }` (a string works too) with
`await ctx.auth.requireMember(args.tenantId, { role: ["admin"] })` in the handler (see `scenes/members.ts`). The
neighbor script does not cover `{ role }` functions (a tenant key never passes them), so read each one for
that `requireMember` line with `args.tenantId`; nothing else tests it.

Also read what a function returns and logs: a handler that returns a whole row of another table, or a
`console.log` of one, can carry data the caller's tenant does not own.

## 2. Run the checks

From the repository root, with a development engine running as in the vitral-db skill. Run all of them
and report each one's result, passing or failing.

```sh
npx -y @vitral-dev/cli@0.1.0 deploy      # access lint warnings and engine errors; it warns, it does not fail
node scripts/check-secrets.mjs           # no credential-shaped value in any file
node scripts/neighbor-test.mjs           # tenant a calls every tenant function with tenantId "b"
```

The neighbor test needs `VITRAL_URL` and `VITRAL_ADMIN_TOKEN` in the environment and an engine on this
machine. It prints `LEAK` for a call that succeeded, `REFUSED` for one the engine or the handler
refused, and `NOT COVERED` for what it cannot test. A `LEAK` is a finding: fix the function, do not
change the test. If a function is public on purpose (`{ public }` or `{ custom }` on a booking page; a `"server"` function needs no `--allow`), the developer decides
whether it goes in `--allow`, here and in the CI `neighbor` job; do not add it yourself. Copy the `NOT COVERED` lines into your report: they
are the functions only your reading in step 1 protects (modes that need a user identity, actions,
functions with no `tenantId` argument).

The CI workflow `.github/workflows/check.yml` also runs the engine's `access check --strict`, which fails
when a public function has no `access`. Locally it needs the engine image and the Postgres of the
vitral-db skill's loop; it applies the engine's schema to that database:

```sh
docker run --rm --network vitral-dev -e DATABASE_URL=postgres://vitral:vitral@vitral-pg:5432/vitral \
  -v "$PWD/scenes:/scenes:ro" ghcr.io/vitral-dev/vitral:0.1.0 access check /scenes --strict
```

Without Docker, run the engine binary (`<path-to-vitral-checkout>/target/release/vitral`, built from the Vitral
repository) from this repository, so that `"$PWD/scenes"` is your scenes and not the engine's own. Use a
throwaway or development database; the command applies the engine's schema to it and fails when a public
function has no `access`:

```sh
DATABASE_URL=postgres://… <path-to-vitral-checkout>/target/release/vitral access check "$PWD/scenes" --strict
```

If you cannot run something (no Docker, no engine binary, no engine), say which check did not run. Do not report it as
passed.

## 3. Report

Print the findings, most serious first, one per line, then the checks:

```
scenes/bookings.ts:42: error tenant-get — ctx.db.get("bookings", args.id) with no tenant check; pass { tenantId: args.tenantId }
scenes/bookings.ts:58: warning names — function "listAll" has no "bookings" prefix
checks: deploy ok (0 warnings) · check-secrets ok · neighbor-test ok (4 refused, 0 leak, 2 not covered) · access check not run (no Docker)
not covered: bookingsAdminList (access "role"), bookingsPublicPage (no tenantId argument)
```

`error` is anything in `tenant-*`, `no-access`, `wide-access` or `member-mode`, and any `LEAK`; the
others are `warning`. Fix the errors in code you wrote or changed. For code you did not change, report
them and leave them. With no findings, say so and still list the checks and the `not covered` functions.
