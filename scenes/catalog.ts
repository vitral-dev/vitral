query("listProducts", {
  args: { tenantId: v.string() },
  access: "member",
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId);
    return await ctx.db.query("products").where({ tenantId: args.tenantId }).list();
  },
});

query("getProduct", {
  args: { tenantId: v.string(), id: v.string() },
  access: "member",
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId);
    const doc = await ctx.db.get("products", args.id);
    if (!doc || doc.tenantId !== args.tenantId) return null;
    return doc;
  },
});

mutation("adjustStock", {
  args: { tenantId: v.string(), productId: v.string(), delta: v.number() },
  access: "member",
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId);
    const doc = await ctx.db.get("products", args.productId);
    if (!doc || doc.tenantId !== args.tenantId) throw new Error("does not exist");
    await ctx.db.patch("products", args.productId, {
      stock: doc.stock + args.delta,
    });
  },
});
