mutation("startExchange", {
  access: { public: "fixture: effects retention (effects_retention.rs)" },
  args: { tenantId: v.string(), url: v.string(), sensitive: v.boolean(), failFirst: v.boolean() },
  handler: async (ctx, args) => {
    const id = ctx.newId();
    await ctx.scheduler.runAt(ctx.now(), "exchange", { ...args, id }, { idempotencyKey: id });
    return { id };
  },
});

internalAction("exchange", {
  args: { tenantId: v.string(), url: v.string(), sensitive: v.boolean(), failFirst: v.boolean(), id: v.string() },
  handler: async (ctx, args) => {
    const res = await ctx.fetch(args.url, { method: "POST", sensitive: args.sensitive });
    if (args.failFirst && ctx.attempt === 0) throw new Error("failed on purpose");
    await ctx.runMutation("record", {
      tenantId: args.tenantId,
      id: args.id,
      body: res.body,
      redacted: res.redacted === true,
      cookie: res.headers["set-cookie"],
    });
  },
});

internalMutation("record", {
  args: { tenantId: v.string(), id: v.string(), body: v.string(), redacted: v.boolean(), cookie: v.optional(v.string()) },
  handler: async (ctx, args) => {
    await ctx.db.insert("records", { ...args });
    return { ok: true };
  },
});

query("records", {
  access: { public: "fixture: effects retention (effects_retention.rs)" },
  args: { tenantId: v.string() },
  handler: async (ctx, args) => ctx.db.query("records").where({ tenantId: args.tenantId }).list(),
});
