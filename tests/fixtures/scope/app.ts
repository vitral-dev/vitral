// Scene for tests/tenant_locks.rs: reads from one tenant that write to another, and one read without a tenant.
mutation("bump", {
  access: { public: "fixture: tenant scope on the commit (tenant_locks.rs)" },
  args: { tenantId: v.string(), title: v.string() },
  handler: async (ctx, args) => {
    const id = ctx.newId();
    await ctx.db.insert("items", { id, tenantId: args.tenantId, title: args.title });
    return { id };
  },
});

// Reads the items in `from` and writes how many there are to `to`.
mutation("snapshot", {
  access: { public: "fixture: tenant scope on the commit (tenant_locks.rs)" },
  args: { from: v.string(), to: v.string() },
  handler: async (ctx, args) => {
    const items = await ctx.db.query("items").where({ tenantId: args.from }).list();
    await ctx.db.insert("counts", { id: ctx.newId(), tenantId: args.to, n: items.length });
    return items.length;
  },
});

// No tenantId on the read: it cannot be attributed to a tenant, so it validates with the exclusive scope.
mutation("snapshotAll", {
  access: { public: "fixture: tenant scope on the commit (tenant_locks.rs)" },
  args: { title: v.string(), to: v.string() },
  handler: async (ctx, args) => {
    const items = await ctx.db.query("items").where({ title: args.title }).list();
    await ctx.db.insert("counts", { id: ctx.newId(), tenantId: args.to, n: items.length });
    return items.length;
  },
});

query("items", {
  access: { public: "fixture: tenant scope on the commit (tenant_locks.rs)" },
  args: { tenantId: v.string() },
  handler: async (ctx, args) => {
    return await ctx.db.query("items").where({ tenantId: args.tenantId }).list();
  },
});

query("byTitle", {
  access: { public: "fixture: tenant scope on the commit (tenant_locks.rs)" },
  args: { tenantId: v.string(), title: v.string() },
  handler: async (ctx, args) => {
    return await ctx.db.query("items").where({ tenantId: args.tenantId, title: args.title }).list();
  },
});
