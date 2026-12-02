// Scene for tests/it/external_writes.rs: live queries over rows that are written straight to Postgres.
index("orders", "by_tenant_status", ["tenantId", "status"]);

mutation("put", {
  access: { public: "fixture: external writes (external_writes.rs)" },
  args: { table: v.string(), id: v.string(), tenantId: v.string(), n: v.number() },
  handler: async (ctx, args) => {
    await ctx.db.insert(args.table, { id: args.id, tenantId: args.tenantId, n: args.n, status: "open" });
    return null;
  },
});

// Reads an order, then patches the gate row: a test holds the gate's row lock, so the mutation
// waits there, after its read and before its commit.
mutation("gated", {
  access: { public: "fixture: external writes (external_writes.rs)" },
  args: { tenantId: v.string(), id: v.string() },
  handler: async (ctx, args) => {
    const order = await ctx.db.get("orders", args.id, { tenantId: args.tenantId });
    await ctx.db.patch("gates", "gate", { n: 1 }, { tenantId: args.tenantId });
    return order;
  },
});

query("list", {
  access: { public: "fixture: external writes (external_writes.rs)" },
  args: { table: v.string(), tenantId: v.string() },
  handler: async (ctx, args) => {
    return await ctx.db.query(args.table).where({ tenantId: args.tenantId }).list();
  },
});

query("get", {
  access: { public: "fixture: external writes (external_writes.rs)" },
  args: { table: v.string(), id: v.string(), tenantId: v.string() },
  handler: async (ctx, args) => {
    return await ctx.db.get(args.table, args.id, { tenantId: args.tenantId });
  },
});

query("byIndex", {
  access: { public: "fixture: external writes (external_writes.rs)" },
  args: { tenantId: v.string(), status: v.string() },
  handler: async (ctx, args) => {
    return await ctx.db
      .query("orders")
      .withIndex("by_tenant_status", (q) => q.eq("tenantId", args.tenantId).eq("status", args.status))
      .list();
  },
});

// A get that names no tenant: when it finds nothing, the read has no tenant on record.
query("getAny", {
  access: { public: "fixture: external writes (external_writes.rs)" },
  args: { table: v.string(), id: v.string() },
  handler: async (ctx, args) => {
    return await ctx.db.get(args.table, args.id);
  },
});
