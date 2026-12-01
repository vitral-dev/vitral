// Example scene for the development environment (docker-compose.dev.yml). It requires a JWT user
// (`access: "user"`), not a row in `members`: the guest token from scripts/dev-identity.ts is enough.
// Each user sees only their notes: `tenantId` is their `tokenIdentifier`, set by the engine, not the
// client. `bun scripts/dev-identity.ts init` copies this file to .vitral-dev/scenes/.

async function me(ctx) {
  const identity = await ctx.auth.getUserIdentity();
  // `access: "user"` also lets the project key through, which has not identity.
  if (identity === null) throw new Error("a user is required");
  return identity.tokenIdentifier;
}

query("myNotes", {
  args: {},
  access: "user",
  handler: async (ctx) => {
    const tenantId = await me(ctx);
    return await ctx.db.query("notes").where({ tenantId }).take(50).list();
  },
});

mutation("addNote", {
  args: { text: v.string() },
  access: "user",
  handler: async (ctx, args) => {
    const tenantId = await me(ctx);
    const id = ctx.newId();
    await ctx.db.insert("notes", { id, tenantId, text: args.text, at: ctx.now() });
    return { id };
  },
});
