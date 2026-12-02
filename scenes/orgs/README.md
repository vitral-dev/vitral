# `scenes/orgs`

`orgs.ts` is a library scene: organizations, invitations and the roles `owner`, `admin` and
`member` on the `members` table, with an audit row in the same mutation as every write. The
contract is `docs/operations/orgs.md`.

This folder is not loaded by the repo's own `scenes/` deployment (`SCENES_DIR` is not recursive).
To use it:

1. Copy `orgs.ts` into your `SCENES_DIR`.
2. Remove `members.ts` from it. `orgs.ts` replaces it and does not start next to it.
3. Add the email hook below as another file in `SCENES_DIR`.
4. Optionally run `vitral codegen` and use `client/orgs` and `@vitral-dev/auth-ui/orgs`.

It owns the tables `orgs`, `orgs_invitations` and `orgs_audit`, the file-level prefix
`orgs*` / `ORGS_*`, and the function names `orgs:<verb>`. The three tables are declared
`protected: true`, so the Data Browser does not write them (like `members`).

## Installing as a component

With the developer CLI and an engine in push mode, install `@vitral-dev/orgs/component` instead
of copying the file. The hook is then an app function you name in the config, for example
`mail:sendInvitation`, instead of registering `orgs:sendInvitation`:

```ts
// vitral.config.ts
import { defineProject } from "@vitral-dev/cli/config";
import orgs from "@vitral-dev/orgs/component";

export default defineProject({ components: [orgs({ hooks: { sendInvitation: "mail:sendInvitation" } })] });
```

Declare `internalAction("mail:sendInvitation", …)` in your scenes with the args of the template
below (only the name changes). The engine refuses the deploy if that function is missing or its
`args` do not accept what the hook sends, and if `@vitral-dev/members` is installed too. Do not keep
a copy of `orgs.ts` or `members.ts` in `SCENES_DIR` then. The component's server entry is a
generated copy of this file (`client/orgs/build-component.ts`); this file stays the only source.
Details: `docs/operations/orgs.md`, "Installing as a component".

## The email hook (`orgs:sendInvitation`)

`orgs:invite` and `orgs:resendInvitation` schedule this action in their own transaction (as a
component, under the name bound to the `sendInvitation` hook). Its `args`
must accept exactly these fields, or the invite fails and writes nothing. The token is the
invitation secret: put it in the link's fragment and never log it.

```ts
// orgs_mail.ts — the app's: how the invitation leaves.
const APP_MAIL_FROM = "Acme <no-reply@acme.example>";

internalAction("orgs:sendInvitation", {
  args: {
    tenantId: v.string(),
    invitationId: v.string(),
    token: v.string(),
    email: v.string(),
    orgName: v.string(),
    inviterName: v.string(),
    role: v.string(),
    expiresAt: v.number(),
    resend: v.boolean(),
  },
  handler: async (ctx, args) => {
    const app = process.env.APP_URL;
    const apiKey = process.env.MAIL_API_KEY;
    if (!app || !apiKey) throw new Error("missing APP_URL or MAIL_API_KEY");
    // The token goes after `#`: it does not reach the app server or a Referer.
    const link = `${app}/invitation/${encodeURIComponent(args.tenantId)}/${encodeURIComponent(args.invitationId)}#${args.token}`;
    const who = args.inviterName === "" ? "Someone" : args.inviterName;
    const res = await ctx.fetch("https://api.mail-provider.example/send", {
      method: "POST",
      headers: { authorization: `Bearer ${apiKey}`, "content-type": "application/json" },
      body: JSON.stringify({
        from: APP_MAIL_FROM,
        to: args.email,
        subject: `${who} invited you to ${args.orgName}`,
        text: `Join ${args.orgName} as ${args.role}: ${link}\nThe link expires in 48 hours.`,
      }),
    });
    if (res.status >= 400) throw new Error(`email not sent: ${res.status}`);
  },
});
```

Each `ctx.fetch` is a recorded step: a retry of the job does not send the email twice. The
`idempotencyKey` of the job is `orgs:invite:<invitationId>:<sends>`, so a resend is a new job.

The page at `/invitation/{orgId}/{invitationId}` reads the reference with
`invitationRefFromUrl(location.href)` (`client/orgs`) and renders `InvitationAccept`
(`@vitral-dev/auth-ui/orgs`), or calls `orgs:invitationPreview` and `orgs:acceptInvitation` itself.
