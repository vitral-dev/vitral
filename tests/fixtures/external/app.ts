// Scene for tests/it/external_writes.rs: live queries over rows that are written straight to Postgres.
index("orders", "by_tenant_status", ["tenantId", "status"]);

// Derived structures for tests/it/external_writes_reconcile.rs: an index and a text search.
index("items", "by_tenant_kind", ["tenantId", "kind"]);
searchIndex("items", "title");

// An index over a dotted field (tests/external_writes_hint.rs).
index("tagged", "by_tenant_meta_kind", ["tenantId", "meta.kind"]);

query("taggedByKind", {
  access: { public: "fixture: external writes (external_writes_hint.rs)" },
  args: { tenantId: v.string(), kind: v.string() },
  handler: async (ctx, args) => {
    return await ctx.db
      .query("tagged")
      .withIndex("by_tenant_meta_kind", (q) => q.eq("tenantId", args.tenantId).eq("meta.kind", args.kind))
      .list();
  },
});

mutation("putItem", {
  access: { public: "fixture: external writes (external_writes_reconcile.rs)" },
  args: { id: v.string(), tenantId: v.string(), kind: v.string(), title: v.string() },
  handler: async (ctx, args) => {
    await ctx.db.insert("items", { id: args.id, tenantId: args.tenantId, kind: args.kind, title: args.title });
    return null;
  },
});

query("itemsByKind", {
  access: { public: "fixture: external writes (external_writes_reconcile.rs)" },
  args: { tenantId: v.string(), kind: v.string() },
  handler: async (ctx, args) => {
    return await ctx.db
      .query("items")
      .withIndex("by_tenant_kind", (q) => q.eq("tenantId", args.tenantId).eq("kind", args.kind))
      .list();
  },
});

query("searchItems", {
  access: { public: "fixture: external writes (external_writes_reconcile.rs)" },
  args: { tenantId: v.string(), text: v.string() },
  handler: async (ctx, args) => {
    return await ctx.db.search("items", { tenantId: args.tenantId, field: "title", text: args.text });
  },
});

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
