query("listTasks", {
  args: { tenantId: v.string() },
  access: "member",
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId);
    return await ctx.db.query("tasks").where({ tenantId: args.tenantId }).list();
  },
});

query("getTask", {
  args: { tenantId: v.string(), id: v.string() },
  access: "member",
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId);
    const doc = await ctx.db.get("tasks", args.id);
    if (!doc || doc.tenantId !== args.tenantId) return null;
    return doc;
  },
});

mutation("addTask", {
  args: { tenantId: v.string(), title: v.string() },
  access: "member",
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId);
    const id = ctx.newId();
    await ctx.db.insert("tasks", {
      id,
      tenantId: args.tenantId,
      title: args.title,
      createdAt: ctx.now(),
    });
    return { id };
  },
});

mutation("scheduleReminder", {
  args: {
    tenantId: v.string(),
    title: v.string(),
    runAt: v.number(),
    fail: v.boolean(),
  },
  access: "member",
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId);
    const id = ctx.newId();
    await ctx.db.insert("reminders", {
      id,
      tenantId: args.tenantId,
      title: args.title,
      due: false,
      fires: 0,
    });
    await ctx.scheduler.runAt(args.runAt, "markReminderDue", {
      tenantId: args.tenantId,
      reminderId: id,
    });
    if (args.fail) throw new Error("fail");
    return { id };
  },
});

internalMutation("markReminderDue", {
  args: { tenantId: v.string(), reminderId: v.string() },
  handler: async (ctx, args) => {
    const doc = await ctx.db.get("reminders", args.reminderId);
    if (!doc || doc.tenantId !== args.tenantId) throw new Error("does not exist");
    await ctx.db.patch("reminders", args.reminderId, {
      due: true,
      fires: doc.fires + 1,
    });
  },
});
