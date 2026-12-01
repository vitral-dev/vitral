searchIndex("tasks", "title");

query("searchTasks", {
  args: { tenantId: v.string(), text: v.string() },
  access: "member",
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId);
    return await ctx.db.search("tasks", {
      tenantId: args.tenantId,
      field: "title",
      text: args.text,
    });
  },
});
