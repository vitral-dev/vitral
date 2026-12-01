mutation("addCounted", {
  access: { public: "fixture: phantom write after a failed commit (concurrency.rs)" },
  args: { tenantId: v.string(), title: v.string() },
  handler: async (ctx, args) => {
    const tasks = await ctx.db.query("tasks").where({ tenantId: args.tenantId }).list();
    const id = ctx.newId();
    await ctx.db.insert("tasks", {
      id,
      tenantId: args.tenantId,
      title: args.title,
    });
    const countId = "count:" + args.tenantId;
    await ctx.db.get("counts", countId);
    await ctx.db.patch("counts", countId, { n: tasks.length + 1 });
    return { id };
  },
});
