# Organizations (`scenes/orgs/orgs.ts`)

A library scene for B2B apps: organizations, invitations by email, and the roles `owner`, `admin`
and `member`, all on the `members` table that `requireMember` and the `access` gate already read.
Every write and its audit row land in the same mutation, so they commit together or not at all.

## Adopting it

1. Copy `scenes/orgs/orgs.ts` into the deployment's `SCENES_DIR`.
2. Remove `scenes/members.ts` if it was there. `orgs.ts` replaces it and refuses to load next to it
   (`orgs.ts replaces members.ts: remove members.ts from the deployment`). With both loaded, any org
   admin could grant `owner` through `memberSetRole`, with no audit. The check is at file level and
   does not depend on file order.
3. Define the email hook, an `internalAction` named `orgs:sendInvitation` (template in
   `scenes/orgs/README.md`). Without it, inviting fails with `function not registered` and writes
   nothing.
4. Have users: `auth.config.json` with native auth or a provider. Accepting an invitation needs a
   verified email in the identity (below).
5. Optionally run `vitral codegen` (every public function declares `returns`) and use the client
   packages (`docs/operations/auth-client.md`, "Org hooks").

The library owns the table names `orgs`, `orgs_invitations` and `orgs_audit`, the file-level
prefix `orgs*` / `ORGS_*`, and the function names `orgs:<verb>`. Those three tables are
`protected: true`: the Data Browser does not write them (see "Limits and costs").

Bridge mode (an app whose org data lives elsewhere and is copied into `members`, for example with
`syncMembers`) does not deploy `orgs.ts`.

## Model

The tenant is always the org: `tenantId` is the org id, `org_<ulid in lowercase>`, created by the
server (never taken from arguments). It fits a `vitral keys create NAME --tenant T` key.

| Table | Fields | Indexes |
|---|---|---|
| `orgs` (strict, protected) | `name` (1–100), `slug` (`^[a-z0-9]+(?:-[a-z0-9]+)*$`, ≤ 60, unique), `createdAt`, `createdBy` | `by_slug ["slug"]` |
| `members` (`strict: false`, the `members.ts` contract) | `userId` (`tokenIdentifier`), `role`, `createdAt`, `addedBy`, plus `email` (verified, lowercase) and `name` | `by_tenant_user`, `by_tenant_role`, `by_user ["userId"]`, `by_tenant_email` |
| `orgs_invitations` (strict, protected) | `email` (lowercase), `role`, `status` (`pending`, `accepted`, `declined`, `revoked`, `expired`), `tokenHash`, `inviterId`, `inviterName?`, `createdAt`, `expiresAt`, `sends`, `closedAt?`, `acceptedBy?` | `by_tenant_status`, `by_tenant_email`, `by_email ["email", "status"]` |
| `orgs_audit` (strict, protected) | `action`, `actorUserId` (`"server"` for a key), `targetType`, `targetId`, `metadata`, `createdAt` | `by_tenant_time ["tenantId", "createdAt"]` |

A `members` row has the same id as `members.ts` writes (`encodeURIComponent(tenantId):encodeURIComponent(userId)`)
and one role token. Reads stay tolerant: a composite role such as `"admin,member"` counts as its
highest token. Other scenes keep using `requireMember`; in an org deployment declare
`access: "admin"` (owner or admin) rather than `{ role: ["admin"] }`, which leaves owners out.

## Functions

| Function | `access` | What it does | Audit |
|---|---|---|---|
| `mutation orgs:create { name, slug }` → `{ orgId, slug }` | `"user"` | A user only (a key gets `a user is required`). Checks the slug, at most 100 memberships per user, writes the org and the owner row. | `organization.created { slug }` |
| `query orgs:mine {}` → `[{ orgId, name, slug, role }]` | `"user"` | My memberships whose tenant is an org, by name. Live: accept, removal and rename move it. | — |
| `query orgs:get { tenantId }` | `"member"` | `{ orgId, name, slug, createdAt, role }` | — |
| `query orgs:myPermissions { tenantId }` | `"member"` | `{ role, permissions, assignable }` | — |
| `mutation orgs:update { tenantId, name?, slug? }` | `"admin"` | Rename, change the slug (checked again). No change, no write. | `organization.updated { slug?, nameChanged? }` |
| `mutation orgs:delete { tenantId }` | `{ role: ["owner"] }` | At most 1000 members. Deletes the org and every `members` row, revokes pending invitations. Closed invitations and the audit stay as history. | `organization.deleted { slug }` |
| `query orgs:members { tenantId, numItems?, cursor? }` | `"member"` | `{ members: [{ userId, role, email, name, createdAt }], isDone, continueCursor }`, ≤ 1000 per page | — |
| `mutation orgs:setRole { tenantId, userId, role }` | `"admin"` | The matrix below, then the last owner. Same role: no write. | `member.role_changed { role, from }` |
| `mutation orgs:removeMember { tenantId, userId }` | `"admin"` | Only an owner removes an owner; last owner. For yourself use `leave`. | `member.removed { userId, role }` |
| `mutation orgs:leave { tenantId }` | `"member"` | A user only. The last owner cannot leave. | `member.left { role }` |
| `mutation orgs:transferOwnership { tenantId, userId }` | `{ role: ["owner"] }` | The target becomes owner and the caller admin, in one mutation (the project key only promotes). | two `member.role_changed { …, transfer: true }` |
| `mutation orgs:invite { tenantId, email, role }` | `"admin"` | Only an owner invites an owner. Fails if a member has that email or a live invitation for it is pending (a pending one past its time becomes `expired`). At most 100 live pending. Schedules `orgs:sendInvitation`. | `member.invited { email, role }` |
| `query orgs:invitations { tenantId }` | `"admin"` | Pending invitations, without the hash, with `expiresAt` | — |
| `mutation orgs:resendInvitation { tenantId, invitationId }` | `"admin"` | Only an owner resends an owner invitation. New token and new expiry: the old link dies. At most 5 sends. | `member.invited { email, role, resend: true }` |
| `mutation orgs:revokeInvitation { tenantId, invitationId }` | `"admin"` | pending → `revoked` | `invitation.cancelled { email }` |
| `query orgs:invitationPreview { tenantId, invitationId, token }` | `"user"` | `{ orgName, role, inviterName, expiresAt, status, emailMatches }`. An unknown id and a wrong token give the same `invalid invitation`. | — |
| `mutation orgs:acceptInvitation { tenantId, invitationId, token }` | `"user"` | Below. Writes the `members` row and sets the invitation `accepted`. | `invitation.accepted { invitationId, role }` |
| `mutation orgs:declineInvitation { tenantId, invitationId }` | `"user"` | The verified email must match; no token. pending → `declined`. | `invitation.declined { email }` |
| `query orgs:myInvitations {}` | `"user"` | Pending invitations for my verified email, in any org, with the org name (an onboarding banner, and declining). | — |
| `query orgs:audit { tenantId, numItems?, cursor? }` | `"admin"` | Newest first, paginated. | — |

`orgs:sendInvitation` is the app's. `orgs:delete` and `orgs:transferOwnership` check `owner` in the
gate; the others that write need `admin` or `owner`.

### Permission matrix

| Action | owner | admin | member |
|---|---|---|---|
| read the org, list members, leave | ✓ | ✓ | ✓ |
| update the org | ✓ | ✓ | ✗ |
| delete the org, transfer ownership | ✓ | ✗ | ✗ |
| invite, resend or cancel as admin or member | ✓ | ✓ | ✗ |
| invite or resend as owner | ✓ | ✗ | ✗ |
| set a role between admin and member on a non-owner; remove a non-owner | ✓ | ✓ | ✗ |
| grant owner; change or remove an owner | ✓ | ✗ | ✗ |
| read the audit log | ✓ | ✓ | ✗ |

An admin may cancel an owner invitation (only granting the owner role is guarded).
`orgs:myPermissions` returns `permissions` as `resource:action` strings (`organization:update`,
`organization:delete`, `member:create|update|delete`, `invitation:create|cancel`, `audit:read`) and
`assignable` (what the caller may grant). `client/orgs` has the same table for the UI.

Keys: the project key passes every gate, acts as an owner with actor `"server"`, and may leave an
org without an owner (a repair path, as in `members.ts`). A key scoped to the org passes only the
`"member"` reads. Keys do not create orgs or accept invitations in this version.

## Invitations and the token

- The secret is 32 characters: the random 16-character tail (80 bits from the system CSPRNG) of two
  `ctx.newId()` calls (`scenes/vitral.d.ts` documents that property).
- The invitation stores only `tokenHash = hmacSha256("vitral-orgs-invite-v1", tenantId + ":" + id + ":" + token)`
  and compares it with `timingSafeEqual`. A public HMAC key is enough: the input is 160 random bits;
  the key only separates domains.
- No query, audit row or log returns the token or its hash. The token travels only in the args of
  the `orgs:sendInvitation` job (`jobs.args`), the same way native auth handles email codes. `jobs`
  is not visible to SQL readers or the Data Browser. It stays there until job retention
  (`VITRAL_JOB_RETENTION_DAYS`, 7 days).
- TTL 48 hours (`ORGS_INVITE_TTL_MS`). A query cannot read the clock: previews return `expiresAt`
  and the UI compares. Accept checks `ctx.now()`.
- Accept requires, in order: the token matches; the invitation is `pending` (an `accepted` one by the
  same user returns the same result again, so a client retry is idempotent; by someone else,
  `invitation already used`); not expired (`invitation expired`); the identity's email, lowercased,
  equals the invited email (`the email does not match the invitation`); `identity.emailVerified ===
  true` (`email not verified`); the org exists; the caller is not already a member; the caller has
  fewer than 100 memberships.
- Native auth puts the verified email and `email_verified: true` in every access token, including
  after a refresh (`docs/operations/auth-area.md`). A provider JWT must carry `email` and
  `email_verified: true`; without them the preview says `emailMatches: false` and accept fails.

### The email hook

`orgs:invite` and `orgs:resendInvitation` call
`ctx.scheduler.runAt(ctx.now(), "orgs:sendInvitation", args, { idempotencyKey: "orgs:invite:<id>:<sends>" })`
with `args = { tenantId, invitationId, token, email, orgName, inviterName, role, expiresAt, resend }`
(`inviterName` is `""` when unknown). The job is inserted in the same transaction: if the hook is
missing or its `args` validator rejects these fields, the invite fails and writes nothing. The app
builds the link `${APP_URL}/invitation/${tenantId}/${invitationId}#${token}`: the token goes in the
fragment, so it never reaches the app server's logs or a `Referer`. The hook must not log it.
The native `sendEmail` is not reused: its args are fixed to `{ email, template, code, id }`.

## Audit

`orgs_audit` is written by the scene inside the same mutation, after everything else: if the audit
insert fails, the whole mutation rolls back (`tests/it_auth/orgs.rs` proves it). Event names are
`organization.created`, `organization.deleted`, `member.invited`, `member.role_changed`,
`member.removed`, `member.left`, `invitation.cancelled`, `invitation.accepted`, plus
`organization.updated` and `invitation.declined`. Metadata never holds a token or a hash; it keeps
the invitee email. There is no IP: scenes do not see the request. No function
updates or deletes audit rows, and there is no retention sweep in this version.
`auth_audit` is not used: it is an engine table that scenes cannot write.

## Last owner

Demoting, removing or leaving the last owner fails with `the organization needs at least one owner`
for a user; the project key may do it. The check reads `by_tenant_role` with `eq("role", "owner")`
(then pages the org for composite roles), so optimistic concurrency serializes two owners demoting
each other: one of them fails.

## Limits and costs

- 100 memberships per user (`too many organizations`), counted over every tenant the user is a
  member of; 100 live pending invitations per org; 5 sends per invitation; delete only up to 1000
  members (`organization too large to delete`); `orgs:mine` reads up to 200 memberships.
- `orgs:create` and a slug change read `by_slug` without a tenant: that read takes the project-wide
  lock (`Scope::All`) and briefly orders every commit. Both are rare; two creates with the same slug
  conflict and the retry fails with `slug taken`.
- `orgs`, `orgs_invitations` and `orgs_audit` are declared `protected: true`. The Data Browser
  lists them `read_only`, and every write (insert, patch, replace, delete) is 403 `protected_table`
  for a `data:write` key and for the admin token, the same as `members`. A writable invitation
  would let that key grant `owner` (the HMAC key is in the source). Repairs go through the scene
  with a project key (`orgs:update`, `orgs:revokeInvitation`, `orgs:setRole`, …), which audits
  them. This needs an engine that knows `defineTable(…, { protected: true })`; an older one ignores
  the option and leaves the tables writable. A copy of `orgs.ts` from before this change does not
  declare it: copy it again.

## Errors

`not authenticated`, `no access` / `no access to this tenant` (gate or `requireMember`),
`a user is required`, `invalid name`, `invalid slug`, `slug taken`, `invalid email`,
`invalid role`, `userId must be the tokenIdentifier ("<issuer>|<subject>")`,
`only an owner can grant or change the owner role`, `the organization needs at least one owner`,
`not a member of this organization`, `to leave, use orgs:leave`, `already an owner`, `already a member`,
`there is already a pending invitation for that email`, `too many pending invitations`,
`too many resends`, `invalid invitation`, `invitation expired`, `invitation already used`,
`the email does not match the invitation`, `email not verified`, `organization does not exist`,
`organization too large to delete`, `too many organizations`. `client/orgs` maps each
to a stable code (`ORGS_SCENE_ERRORS`).

## Tests

`tests/it_auth/orgs.rs` (real Postgres): every write in one commit with its `members` and `orgs_audit`
rows; a failing audit leaves nothing; a missing hook; the guard against `members.ts`; the permission
matrix with users, scoped and project keys, an outsider and an anonymous `httpAction`; invitations
(token, expiry, single use, resend, revoke, decline, email binding, the token only in `jobs.args`);
concurrency; last owner; live `orgs:mine` and `orgs:get`; limits; a native user who refreshes and
then accepts; a `data:write` key and the admin token get 403 `protected_table` on every write to
the org tables (a forged owner invitation does not land). `tests/it/access_lint.rs` and `tests/it/access_repo.rs` load the org deployment in `enforce`.
