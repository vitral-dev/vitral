// Scene of the auth-ui real-engine test: password sign-up, email OTP and TOTP.

internalMutation("users:createFromAuth", {
  args: { email: v.string() },
  returns: v.string(),
  handler: async (ctx, args) => {
    const id = ctx.newId();
    await ctx.db.insert("people", { id, tenantId: "auth-c3", email: args.email });
    return id;
  },
});

// The code stays in `jobs`; the test reads it from there. No email is sent.
// `code` and `id` are optional: the password routes send no `id`, the email routes do.
internalAction("email:sendAuthEmail", {
  args: {
    email: v.string(),
    template: v.string(),
    code: v.optional(v.string()),
    id: v.optional(v.string()),
    device: v.optional(v.string()),
  },
  handler: async () => null,
});
