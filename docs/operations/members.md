# Members of a tenant (`scenes/members.ts`)

`ctx.auth.requireMember(tenantId)` lets a user through only if there is a document in `members`
`{ tenantId, userId: tokenIdentifier }`. This scene is the safe way to create those documents:
without it each app writes its own mutation, and the careless version lets anyone add themselves
to any tenant. It is copied by hand into the deployment's scenes. It requires
`auth.config.json` for there to be users; without it only keys act.

For organizations (owner/admin/member, invitations by email, an audit trail) copy
`scenes/orgs/orgs.ts` instead: it writes the same `members` rows (same ids, same indexes) and
replaces this scene. The two do not load together. See `docs/operations/orgs.md`.

## Installing as a component

With the developer CLI and an engine in push mode, install the scene as a package instead of
copying it (to write your own component, see [components.md](../components.md)):

```ts
// vitral.config.ts
import { defineProject } from "@vitral-dev/cli/config";
import members from "@vitral-dev/members/component";

export default defineProject({ components: [members()] });
```

The package (`components/members/`) ships this same file as its server entry, generated from
`scenes/members.ts` byte for byte, so the functions, table, indexes and rules on this page are the
same. It deploys as the unit `members` (`GET /admin/functions` reports `unit: "members"` for its
four functions). Its manifest lists the four function names in `legacyNames` (they keep their
names), declares no other tables (the table is named like the namespace, `members`), and
`conflicts: ["orgs"]`: a project cannot install it together with the orgs component
(`@vitral-dev/orgs/component`, see [orgs.md](orgs.md#installing-as-a-component)), which writes
the same rows and replaces this one; the deploy is refused with `component_load_error`. A copy of
`scenes/orgs/orgs.ts` in your scenes is refused next to this component too, for another reason: it
declares the `members` table, which belongs to the component. Do not also keep a copy of `members.ts` in your scenes: the app may not declare the component's
functions or table. Copying the file into `SCENES_DIR` keeps working for now (`dir` mode has no
components). See [components](admin.md#components) and
[components/members/README.md](../../components/members/README.md).

## Functions

| Function | What it does | Who |
|---|---|---|
| `mutation memberAdd { tenantId, userId, role? }` | Adds a member. If they are already a member it does not create another row: with `role` it changes the role, without `role` it leaves it as is. Default role for a new member: `member`. | admin |
| `mutation memberSetRole { tenantId, userId, role }` | Changes a member's role. Error if they are not a member (it does not add them). | admin |
| `mutation memberRemove { tenantId, userId }` | Removes the member. Idempotent: `{ removed: false }` if they were not a member. | admin |
| `query membersList { tenantId, numItems?, cursor? }` | `{ members: [{ id, userId, role, createdAt }], isDone, continueCursor }`, only for that tenant, ≤ 1000 per page. | any member |

`userId` is the full `tokenIdentifier` (`"<issuer>|<subject>"`, the one `getUserIdentity()` returns),
at most 512 characters and with no leading or trailing whitespace. One without `|` is rejected: it
would never match an identity. `role` is `[A-Za-z0-9_.:-]{1,64}`. The role that counts for managing
members is `admin` (as a token: see below); the others (`member`, `editor`, `viewer`…) belong to the
app, and each scene requires them with `requireMember(tenantId, { role: [...] })`.

Each function declares its `access` (`docs/operations/access.md`): the three mutations,
`{ role: ["admin"] }`; `membersList`, `"member"`. It stays `{ role: ["admin"] }` and not `"admin"` on
purpose: the engine's `admin` mode also lets `owner` through, and here an `owner` does not manage
members. The scene's file-level names carry the prefix `members*` / `MEMBERS_*`
(`membersRequireAdmin`, `membersRowId`, `MEMBERS_ADMIN`…) because all the scenes of a deployment
share a single namespace ([access.md](access.md#a-single-namespace)); the names of the registered functions do not change.

Each row is `{ id, tenantId, userId, role, createdAt, addedBy }`. `addedBy` is the
`tokenIdentifier` of whoever created it, or `"server"` if it was a key. The `id` is
`encodeURIComponent(tenantId):encodeURIComponent(userId)`: no ambiguity between tenants, and a
repeated (or concurrent) add cannot duplicate the row. The table uses `defineTable("members", …,
{ strict: false })` (the app's fields are kept) and the indexes `by_tenant_user` and
`by_tenant_role`.

## Authorization

The three mutations declare `access: { role: ["admin"] }`, which the engine checks before the handler
(a key scoped to a tenant does not pass, a user needs the token). The handler repeats it with
`membersRequireAdmin`: it rejects every key scoped to a tenant and then calls
`ctx.auth.requireMember(tenantId, { role: "admin" })`. These pass:

- A **project-wide** server key (`vitral keys create NAME`, without `--tenant`).
- A user (JWT) with a document in that tenant whose `role` has the `admin` token. The engine reads
  `role` as comma-separated tokens, without stripping spaces: `admin` and `admin,member` manage
  members; `Admin`, `owner` and `admin, owner` (the second token is ` owner`, with a space) do not. A
  `role` that is empty or is not a string has no tokens. It is the same rule as
  `requireMember(tenantId, { role })` in every scene.

These do not pass: a key scoped to a tenant (`--tenant T`), **not even in T**, anyone without the
`admin` token, anyone who is not a member, an admin of A who targets B, a job, a cron, or an
`httpAction` with no credential. That is why nobody adds themselves: adding yourself already requires
being an admin of the tenant. The rejection is `no access to this tenant` (no access to this tenant),
or `not authenticated` if there is neither an identity nor a key, and it writes
nothing.

Why not the key for T? With it someone could appoint admins of T who remain valid after the key is
revoked: permanent access that comes out of a leaked key. Granting and removing members' access
belongs to whoever holds the project-wide key (the app's server) or to an admin.

`membersList` declares `access: "member"`: it requires being a member (any role); `requireMember` also lets through a project
key and a key scoped to **that** tenant (it only reads). The list shows `userId`
(`issuer|sub`) and role; if you do not want that for all members, change it to `access: { role: ["admin"] }` (and to `{ role: "admin" }` in `requireMember`).

## Bootstrap: the first admin

A new tenant has no admins and nobody inside it can create the first one. The app's server creates it
with a key, never the browser (`vtk_` keys do not go to a browser; the HTTP API rejects an
`Origin`):

```
POST /api/mutation
Authorization: Bearer vtk_…
{"path":"memberAdd","args":{"tenantId":"acme","userId":"https://clerk.ejemplo.com|user_123","role":"admin"}}
```

Typically the backend calls it when it creates the tenant, with the `tokenIdentifier` of the user who
creates it. From then on that user manages members from the client (`useMutation(api.memberAdd)`).
`memberAdd` with a key is idempotent, so it can be repeated safely. Two **simultaneous** adds of the
same new pair can make one of them fail with `internal error` (internal error; it collides with the
other's id): it leaves no duplicates; retry and it answers `created: false`.

## Last admin

A user cannot remove or demote the last admin of a tenant
(`cannot remove the tenant's last admin`),
neither themselves nor someone else: a tenant with members and no admin would be out of its users'
reach. Only a project key can do it (e.g. to clean up a tenant) and then create another admin with
`memberAdd`; a key scoped to a tenant does not manage members, so it does not bypass this rule either.

The check counts rows with the `admin` token (also `admin,member`); it first looks for an exact
`admin` by index and, if there is none, walks the tenant page by page.

Edge case: the check counts rows with the `admin` token, not whether that person can sign in. An
`admin` row written by another app with a `userId` without `|` (which is not a `tokenIdentifier`)
counts as "another admin": the tenant could end up with a single admin that nobody can use. Fix it
with a project key (`memberAdd` with `role: "admin"` for a real user).

## Known limits

- Only the `admin` token manages members (`admin` or `admin,member`). An `owner` does not until they
  have the `admin` token.
- `tenantId` ≤ 256 characters, `userId` ≤ 512 and the encoded row id ≤ 1024; anything longer is a
  clear error (otherwise the index key could exceed the Postgres limit).
- Adding a pair that already exists with a row without `role` (from an app) returns `role: null` and
  does not change the row; with `role` it updates it.
- The `members` table has a `defineTable` (schema `strict: false`): the engine validates every
  writer in the deployment (`userId` is required and a string; `role` and `addedBy` must be strings, `createdAt` a number). An
  app that uses another user field (`userField`) in `members` fails on write. The indexes
  `by_tenant_user` and `by_tenant_role` and the names `memberAdd`, `memberSetRole`, `memberRemove` and
  `membersList` belong to this scene: another scene that declares those indexes with other fields or
  registers those functions fails at startup. If you already have a mutation that adds members,
  remove it.
- If an app previously created rows in `members` with another `id`, the scene respects them: it looks
  up by `{ tenantId, userId }`, like `requireMember`, and updates or deletes all the rows for that pair.
- The scene does not validate that the `userId` exists in the identity provider: adding someone who
  never signs in is an inert row.
- An app with another table or field name (`requireMember(…, { table, userField })`) does not use this
  scene as is.

Tests: `tests/it/members.rs`; the component package: `components/members/test/`.
