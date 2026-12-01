defineTable("contacts", { name: v.string(), status: v.optional(v.string()) });
searchIndex("contacts", "name");

internalMutation("tick", {
  args: { tag: v.string() },
  handler: async (ctx, args) => {
    await ctx.db.insert("ticks", { id: ctx.newId(), tenantId: "sys", tag: args.tag });
    return null;
  },
});

cronJobs()
  .interval("hourly", { hours: 1 }, "tick", { tag: "h" })
  .cron("mondays", "0 9 * * 1", "tick", { tag: "l" });

migration("status_lead", {
  table: "contacts",
  batch: 2,
  handler: async (_ctx, doc) => (doc.status === undefined ? { status: "lead" } : null),
});

mutation("add", {
  access: { public: "fixture: operation, export, and import (ops.rs)" },
  args: { tenantId: v.string(), name: v.string() },
  handler: async (ctx, args) => {
    const id = ctx.newId();
    await ctx.db.insert("contacts", { id, tenantId: args.tenantId, name: args.name });
    return id;
  },
});


query("list", {
  access: { public: "fixture: operation, export, and import (ops.rs)" },
  args: { tenantId: v.string() },
  handler: async (ctx, args) => (await ctx.db.query("contacts").where({ tenantId: args.tenantId }).collect()).length,
});

// The handler writes and schedules on its own: in a dry run none of that is kept.
migration("with_effects", {
  table: "contacts",
  batch: 10,
  handler: async (ctx: any, doc) => {
    await ctx.db.insert("audit", { id: "a-" + doc.id, tenantId: "sys", of: doc.id });
    await ctx.scheduler.runAt(0, "tick", { tag: "mig" });
    return { status: "seen" };
  },
});

internalAction("ping", { args: {}, handler: async () => null });

mutation("scheduleWithKey", {
  access: { public: "fixture: operation, export, and import (ops.rs)" },
  args: { key: v.string() },
  handler: async (ctx, args) => {
    await ctx.scheduler.runAt(4102444800000, "ping", {}, { idempotencyKey: args.key });
    return null;
  },
});
