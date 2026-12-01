defineTable("notes", {
  title: v.string(),
  body: v.optional(v.string()),
  status: v.union(v.literal("open"), v.literal("done")),
});
index("notes", "by_status", ["status"]);
searchIndex("notes", "title");

query("listNotes", {
  args: { tenantId: v.string() },
  access: { public: "fixture: a direct commit wakes the list" },
  handler: async (ctx, args) => {
    return await ctx.db.query("notes").where({ tenantId: args.tenantId }).collect();
  },
});
