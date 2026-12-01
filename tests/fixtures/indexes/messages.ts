index("messages", "by_channel_time", ["channel", "time"]);
index("users", "by_email", ["email"]);

mutation("send", {
  access: { public: "fixture: indexes and pagination (indexes.rs)" },
  args: { channel: v.string(), time: v.number(), kind: v.string(), author: v.string() },
  handler: async (ctx, args) => {
    const id = ctx.newId();
    await ctx.db.insert("messages", { id, tenantId: "t", ...args });
    return { id };
  },
});

mutation("move", {
  access: { public: "fixture: indexes and pagination (indexes.rs)" },
  args: { id: v.string(), channel: v.string() },
  handler: async (ctx, args) => {
    await ctx.db.patch("messages", args.id, { channel: args.channel });
    return null;
  },
});

mutation("addUser", {
  access: { public: "fixture: indexes and pagination (indexes.rs)" },
  args: { email: v.string(), name: v.string() },
  handler: async (ctx, args) => {
    const id = ctx.newId();
    await ctx.db.insert("users", { id, tenantId: "t", ...args });
    return { id };
  },
});

query("range", {
  access: { public: "fixture: indexes and pagination (indexes.rs)" },
  args: { channel: v.string(), from: v.number(), to: v.number() },
  handler: async (ctx, args) => {
    return await ctx.db
      .query("messages")
      .withIndex("by_channel_time", (q) => q.eq("channel", args.channel).gte("time", args.from).lt("time", args.to))
      .list();
  },
});

query("latest", {
  access: { public: "fixture: indexes and pagination (indexes.rs)" },
  args: { channel: v.string(), n: v.number() },
  handler: async (ctx, args) => {
    return await ctx.db
      .query("messages")
      .withIndex("by_channel_time", (q) => q.eq("channel", args.channel))
      .order("desc")
      .take(args.n)
      .list();
  },
});

query("kinds", {
  access: { public: "fixture: indexes and pagination (indexes.rs)" },
  args: { channel: v.string() },
  handler: async (ctx, args) => {
    return await ctx.db
      .query("messages")
      .withIndex("by_channel_time", (q) => q.eq("channel", args.channel))
      .filter((q) => q.or(q.eq(q.field("kind"), "a"), q.and(q.eq(q.field("kind"), "b"), q.not(q.lt(q.field("time"), 50)))))
      .list();
  },
});

query("page", {
  access: { public: "fixture: indexes and pagination (indexes.rs)" },
  args: { channel: v.string(), numItems: v.number(), cursor: v.optional(v.string()), desc: v.boolean() },
  handler: async (ctx, args) => {
    return await ctx.db
      .query("messages")
      .withIndex("by_channel_time", (q) => q.eq("channel", args.channel))
      .order(args.desc ? "desc" : "asc")
      .paginate({ numItems: args.numItems, cursor: args.cursor ?? null });
  },
});

// Index "join": for each message, look up the author by email.
query("withAuthors", {
  access: { public: "fixture: indexes and pagination (indexes.rs)" },
  args: { channel: v.string() },
  handler: async (ctx, args) => {
    const msgs = await ctx.db
      .query("messages")
      .withIndex("by_channel_time", (q) => q.eq("channel", args.channel))
      .list();
    const out = [];
    for (const m of msgs) {
      const user = await ctx.db.query("users").withIndex("by_email", (q) => q.eq("email", m.author)).unique();
      out.push({ time: m.time, author: user ? user.name : null });
    }
    return out;
  },
});

query("badIndex", {
  access: { public: "fixture: indexes and pagination (indexes.rs)" },
  args: {},
  handler: async (ctx) => ctx.db.query("messages").withIndex("nope").list(),
});
