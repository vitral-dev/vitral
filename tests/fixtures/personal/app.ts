// Personal app: tenantId is the caller's tokenIdentifier.
// vitral:access-helper — in a personal app the tenantId is the caller's tokenIdentifier
async function requireSelf(ctx, tenantId) {
  const key = ctx.auth.serverKey();
  if (key !== null) {
    if (key.tenantId === null || key.tenantId === tenantId) return;
    throw new Error("no access to this tenant");
  }
  const me = await ctx.auth.getUserIdentity();
  if (me === null || me.tokenIdentifier !== tenantId) throw new Error("no access to this tenant");
}

query("myNotes", {
  args: { tenantId: v.string() },
  access: { custom: "requireSelf: tenantId = tokenIdentifier" },
  handler: async (ctx, args) => {
    await requireSelf(ctx, args.tenantId);
    return await ctx.db.query("notes").where({ tenantId: args.tenantId }).list();
  },
});

mutation("addMyNote", {
  args: { tenantId: v.string(), text: v.string() },
  access: { custom: "requireSelf: tenantId = tokenIdentifier" },
  handler: async (ctx, args) => {
    await requireSelf(ctx, args.tenantId);
    const id = ctx.newId();
    await ctx.db.insert("notes", { id, tenantId: args.tenantId, text: args.text });
    return { id };
  },
});
