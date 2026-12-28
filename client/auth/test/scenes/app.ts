// Scene for the `client/auth` integration test: password sign-up and `whoami`.

internalMutation("users:createFromAuth", {
  args: { email: v.string() },
  returns: v.string(),
  handler: async (ctx, args) => {
    const id = ctx.newId();
    await ctx.db.insert("people", { id, tenantId: "auth-c1", email: args.email });
    return id;
  },
});

// The code stays in `jobs`; the test reads it from there. No email is sent.
internalAction("email:sendAuthEmail", {
  args: { email: v.string(), template: v.string(), code: v.optional(v.string()), device: v.optional(v.string()) },
  handler: async () => null,
});

query("whoami", {
  access: { public: "auth-client test identity" },
  args: {},
  handler: async (ctx) => await ctx.auth.getUserIdentity(),
});
