defineTable("deals", {
  title: v.string(),
  amount: v.number(),
  won: v.boolean(),
  stage: v.union(v.literal("open"), v.literal("closed"), v.null()),
  meta: v.object({ source: v.string() }),
  owner: v.optional(v.id("users")),
});

mutation("addDeal", {
  access: { public: "fixture: SQL read views (sql_read.rs)" },
  args: { tenantId: v.string(), doc: v.any() },
  handler: async (ctx, args) => {
    const id = ctx.newId();
    await ctx.db.insert("deals", { id, tenantId: args.tenantId, ...args.doc });
    return { id };
  },
});

mutation("patchDeal", {
  access: { public: "fixture: SQL read views (sql_read.rs)" },
  args: { id: v.string(), title: v.string() },
  handler: async (ctx, args) => {
    await ctx.db.patch("deals", args.id, { title: args.title });
    return null;
  },
});

// No defineTable: it only shows up in `_documents`.
mutation("addNote", {
  access: { public: "fixture: SQL read views (sql_read.rs)" },
  args: { tenantId: v.string(), text: v.string() },
  handler: async (ctx, args) => {
    await ctx.db.insert("notes", { id: ctx.newId(), tenantId: args.tenantId, text: args.text });
    return null;
  },
});

query("countDeals", {
  access: { public: "fixture: SQL read views (sql_read.rs)" },
  args: { tenantId: v.string() },
  handler: async (ctx, args) => (await ctx.db.query("deals").where({ tenantId: args.tenantId }).collect()).length,
});
