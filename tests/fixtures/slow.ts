mutation("slow", {
  access: { public: "fixture: slow and fast mutation in the same tenant (concurrency.rs)" },
  args: { tenantId: v.string() },
  handler: async (ctx, args) => {
    const row = await ctx.db.get("gates", "gate");
    if (!row) throw new Error("does not exist");
    await ctx.db.patch("gates", "gate", { n: row.n + 1 });
    const id = ctx.newId();
    await ctx.db.insert("markers", {
      id,
      tenantId: args.tenantId,
      kind: "slow",
    });
    return { id };
  },
});

mutation("fast", {
  access: { public: "fixture: slow and fast mutation in the same tenant (concurrency.rs)" },
  args: { tenantId: v.string() },
  handler: async (ctx, args) => {
    const id = ctx.newId();
    await ctx.db.insert("markers", {
      id,
      tenantId: args.tenantId,
      kind: "fast",
    });
    return { id };
  },
});
