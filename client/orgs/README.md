# `@vitral-dev/orgs` (`client/orgs`)

The browser client of `scenes/orgs/orgs.ts` (`docs/operations/orgs.md`). Licensed under MIT.
No dependencies, no React; peer: `@vitral-dev/client` (types only). The React hooks and forms
are in `@vitral-dev/auth-ui/orgs`. Build and tarball check: `scripts/sdk/`.

```ts
import { VitralClient } from "@vitral-dev/client";
import { activeOrgStore, createOrgsClient, invitationRefFromUrl } from "@vitral-dev/orgs";

const client = new VitralClient("wss://api.acme.example");
client.setAuth(() => getAccessToken());
const orgs = createOrgsClient(client);

const stop = orgs.watchMine(
  (list) => render(list),
  (error) => console.warn(error.code),
);
const created = await orgs.create({ name: "Acme", slug: "acme" });
if (!created.ok && created.error.code === "slug_taken") askForAnotherSlug();

const ref = invitationRefFromUrl(location.href); // /invitation/{orgId}/{invitationId}#token
if (ref) await orgs.acceptInvitation(ref);

const active = activeOrgStore(); // localStorage "vitral-orgs:v1:active", synced across tabs
```

- `ORGS_FUNCTIONS`: the registered names (`orgs:create`, …). The scene takes `tenantId`; this
  client calls it `orgId`.
- Types that mirror each `returns`: `Org`, `OrgDetail`, `OrgPermissions`, `OrgMember`,
  `OrgInvitation`, `MyInvitation`, `InvitationPreview`, `AuditEntry`.
- `ORGS_ROLES`, `ORGS_PERMISSIONS`, `can(role, permission)`, `assignableRoles(actor, target?)`: the
  matrix, for the UI only; the server decides.
- `watch*` subscribe and pass `onError` through as an `OrgsError` (a member who is removed gets
  `forbidden` on the same subscription). Mutations resolve to `{ ok: true, value }` or
  `{ ok: false, error: { code, message, maybeApplied? } }`; they never reject.
- `ORGS_SCENE_ERRORS` / `ORGS_ENGINE_ERRORS`: exact engine text → code. `errors.test.ts` fails if
  the scene throws a text that is not mapped, or a mapped text is gone.
- `suggestSlug(name)`, `isValidSlug(slug)`, `invitationRefFromUrl(href)`.

Tests: `cd client && bun test orgs` (unit tests, plus `orgs.integration.test.ts` against the real
binary through `client/auth/test/server.ts`, which reads the invitation token from `jobs` with psql).
