query("listPings", {
  args: { tenantId: v.string() },
  access: "member",
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId);
    return await ctx.db.query("pings").where({ tenantId: args.tenantId }).list();
  },
});

mutation("requestPing", {
  args: {
    tenantId: v.string(),
    url: v.string(),
    fail: v.boolean(),
    failFirstAttempt: v.boolean(),
  },
  access: "member",
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId);
    const id = ctx.newId();
    await ctx.db.insert("pings", {
      id,
      tenantId: args.tenantId,
      url: args.url,
      status: "requested",
      failFirstAttempt: args.failFirstAttempt,
    });
    await ctx.scheduler.runAt(
      ctx.now(),
      "deliverPing",
      {
        tenantId: args.tenantId,
        pingId: id,
        url: args.url,
        failFirstAttempt: args.failFirstAttempt,
      },
      { idempotencyKey: id },
    );
    if (args.fail) throw new Error("fail");
    return { id };
  },
});

internalAction("deliverPing", {
  args: {
    tenantId: v.string(),
    pingId: v.string(),
    url: v.string(),
    failFirstAttempt: v.boolean(),
  },
  handler: async (ctx, args) => {
    const res = await ctx.fetch(args.url, {
      method: "POST",
      body: JSON.stringify({ pingId: args.pingId }),
    });
    if (args.failFirstAttempt && ctx.attempt === 0) throw new Error("failed on purpose");
    await ctx.runMutation("recordPing", {
      tenantId: args.tenantId,
      pingId: args.pingId,
      httpStatus: res.status,
    });
  },
});

internalMutation("recordPing", {
  args: {
    tenantId: v.string(),
    pingId: v.string(),
    httpStatus: v.number(),
  },
  handler: async (ctx, args) => {
    const doc = await ctx.db.get("pings", args.pingId);
    if (!doc || doc.tenantId !== args.tenantId) throw new Error("does not exist");
    await ctx.db.patch("pings", args.pingId, {
      status: "sent",
      httpStatus: args.httpStatus,
    });
  },
});
