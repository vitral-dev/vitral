// Scene for tests/commit_order.rs: one counter per tenant.
mutation("create", {
  access: { public: "fixture: commit order per tenant (commit_order.rs)" },
  args: { tenantId: v.string() },
  handler: async (ctx, args) => {
    await ctx.db.insert("counters", { id: "c-" + args.tenantId, tenantId: args.tenantId, n: 0 });
    return null;
  },
});

mutation("inc", {
  access: { public: "fixture: commit order per tenant (commit_order.rs)" },
  args: { tenantId: v.string() },
  handler: async (ctx, args) => {
    const doc = await ctx.db.get("counters", "c-" + args.tenantId, { tenantId: args.tenantId });
    await ctx.db.patch("counters", doc.id, { n: doc.n + 1 }, { tenantId: args.tenantId });
    return doc.n + 1;
  },
});

query("count", {
  access: { public: "fixture: commit order per tenant (commit_order.rs)" },
  args: { tenantId: v.string() },
  handler: async (ctx, args) => {
    const rows = await ctx.db.query("counters").where({ tenantId: args.tenantId }).list();
    return rows.length ? rows[0].n : -1;
  },
});
