mutation("addCard", {
  access: { public: "fixture: mutation idempotency (idempotency.rs)" },
  args: { tenantId: v.string(), title: v.string() },
  handler: async (ctx, args) => {
    const id = ctx.newId();
    await ctx.db.insert("cards", { id, tenantId: args.tenantId, title: args.title });
    return { id, title: args.title };
  },
});

mutation("gated", {
  access: { public: "fixture: mutation idempotency (idempotency.rs)" },
  args: { tenantId: v.string(), title: v.string() },
  handler: async (ctx, args) => {
    const gate = await ctx.db.get("gates", "open");
    if (!gate || gate.tenantId !== args.tenantId) throw new Error("closed");
    const id = ctx.newId();
    await ctx.db.insert("cards", { id, tenantId: args.tenantId, title: args.title });
    return { id };
  },
});

// Has an access rule: its replay goes through the gate and spends a query token.
mutation("projectPing", {
  args: { tenantId: v.string(), n: v.number() },
  access: "project",
  handler: async (_ctx, args) => ({ n: args.n }),
});

mutation("ping", {
  access: { public: "fixture: mutation idempotency (idempotency.rs)" },
  args: { tenantId: v.string(), n: v.number() },
  handler: async (_ctx, args) => {
    return { n: args.n };
  },
});

// The first read opens the transaction and freezes now(). It waits for the signal
// so the test can leave the key right at the TTL boundary.
mutation("holdCard", {
  access: { public: "fixture: mutation idempotency (idempotency.rs)" },
  args: { tenantId: v.string(), title: v.string() },
  handler: async (ctx, args) => {
    for (let i = 0; i < 8000; i++) {
      const go = await ctx.db.get("gates", "go");
      if (go) break;
    }
    const id = ctx.newId();
    await ctx.db.insert("cards", { id, tenantId: args.tenantId, title: args.title });
    return { id, title: args.title };
  },
});
