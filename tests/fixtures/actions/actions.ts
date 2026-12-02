// Public actions, called through POST /api/action.

action("whoAmI", {
  args: { text: v.string() },
  access: "project",
  returns: v.object({ text: v.string(), kind: v.string() }),
  handler: async (ctx, args) => ({ text: args.text, kind: ctx.auth.kind }),
});

// Needs a `tenantId`: a key scoped to another tenant does not pass.
action("tenantEcho", {
  args: { tenantId: v.string() },
  access: "server",
  handler: async (ctx, args) => ({ tenantId: args.tenantId }),
});

action("badReturn", {
  args: {},
  access: "project",
  returns: v.object({ n: v.number() }),
  handler: async () => ({ n: "not a number" }),
});

action("failing", {
  args: {},
  access: "project",
  handler: async () => {
    throw new Error("boom");
  },
});

// Declares no `access`: a client cannot call it, in `warn` as in `enforce`.
action("noAccess", { args: {}, handler: async () => 1 });

internalAction("hidden", { args: {}, handler: async () => 1 });

query("ping", { args: {}, access: "project", handler: async () => 1 });
