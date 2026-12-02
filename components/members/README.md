# @vitral-dev/members

The members library as a Vitral **component**: the per-tenant `members` table that
`ctx.auth.requireMember` reads, and the functions that manage it safely. MIT licensed. Not
published to npm yet (`private`, `0.0.0`).

## Install

```sh
npm install @vitral-dev/members   # with @vitral-dev/cli (a peer dependency)
```

```ts
// vitral.config.ts
import { defineProject } from "@vitral-dev/cli/config";
import members from "@vitral-dev/members/component";

export default defineProject({ components: [members()] });
```

`vitral deploy` / `vitral dev` then send it as its own unit, `members`, next to your app (see
[cli/README.md](../../cli/README.md#components)). It needs an engine in push mode
(`VITRAL_SCENES_SOURCE=push`). `members()` takes no options.

Installing the package **replaces** copying `scenes/members.ts` into your `SCENES_DIR`: do not do
both (the engine refuses a deploy where the app declares a function or table of the component).
The copy path keeps working for now, for engines in `dir` mode.

## What it exposes

| function | access | what it does |
|---|---|---|
| `mutation memberAdd { tenantId, userId, role? }` | `{ role: ["admin"] }` | adds a member (default role `member`); idempotent |
| `mutation memberSetRole { tenantId, userId, role }` | `{ role: ["admin"] }` | changes a member's role |
| `mutation memberRemove { tenantId, userId }` | `{ role: ["admin"] }` | removes a member; idempotent |
| `query membersList { tenantId, numItems?, cursor? }` | `"member"` | the tenant's members, paginated |

- Only a **project-wide** server key or a user whose `role` in that tenant has the `admin` token
  manages members. A key scoped to a tenant does not, not even in its own tenant. The last admin
  of a tenant cannot be removed or demoted by a user.
- The table is `members` (`{ id, tenantId, userId, role, createdAt, addedBy }`, `strict: false`)
  with the indexes `by_tenant_user` and `by_tenant_role`. Your app's scenes read it through
  `ctx.auth.requireMember(tenantId, { role })`.
- The function names stay the ones apps already call (`api.memberAdd`, not `members:add`): the
  manifest lists them in `legacyNames`.

Full contract (authorization, bootstrapping the first admin, limits):
[docs/operations/members.md](../../docs/operations/members.md).

## Manifest

`vitral.component.json`: name (namespace) `members`, mode `library`, `schemaVersion` 1, no extra
tables (the table is named exactly like the namespace), the four `legacyNames` above, and
`conflicts: ["orgs"]`: the orgs component (`@vitral-dev/orgs/component`, see
[docs/operations/orgs.md](../../docs/operations/orgs.md#installing-as-a-component)) writes the same
`members` rows and replaces this one, so the two cannot be installed together.

## Development (in this repository)

The server code is not written here. `server.ts` is generated, a byte-for-byte copy of
[`scenes/members.ts`](../../scenes/members.ts), the only source; it is gitignored and never edited
by hand.

```sh
bun components/members/build.ts                          # writes components/members/server.ts
(cd cli && bun install --frozen-lockfile)                # the tests use the CLI's sources
cd components/members
bun test test/members.test.ts                            # no engine or Postgres
bun test                                                 # plus the engine test (Postgres, target/debug/vitral)
bunx -p typescript@5.9.3 tsc -p tsconfig.json            # component.d.ts
```
