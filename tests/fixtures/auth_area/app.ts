// Reserved `_auth` area (tests/auth_area.rs). The scene does not declare those tables.
defineTable("notes", {
  text: v.string(),
  embedding: v.optional(v.array(v.number())),
});
index("notes", "by_tenant", ["tenantId"]);
searchIndex("notes", "text");
vectorIndex("notes", "embedding", 3);

const AUTH_AREA_REASON = "fixture: the reserved _auth area is not a document table";

query("getReserved", {
  access: { public: AUTH_AREA_REASON },
  args: { table: v.string(), id: v.string() },
  handler: async (ctx, args) => {
    return await ctx.db.get(args.table, args.id);
  },
});

query("listReserved", {
  access: { public: AUTH_AREA_REASON },
  args: { table: v.string() },
  handler: async (ctx, args) => {
    return await ctx.db.query(args.table).where({ tenantId: "t1" }).list();
  },
});

query("searchReserved", {
  access: { public: AUTH_AREA_REASON },
  args: { table: v.string() },
  handler: async (ctx, args) => {
    return await ctx.db.search(args.table, { tenantId: "t1", field: "text", text: "hello" });
  },
});

query("indexReserved", {
  access: { public: AUTH_AREA_REASON },
  args: { table: v.string() },
  handler: async (ctx, args) => {
    return await ctx.db.query(args.table).withIndex("by_tenant", (q) => q.eq("tenantId", "t1")).list();
  },
});

query("vectorReserved", {
  access: { public: AUTH_AREA_REASON },
  args: { table: v.string() },
  handler: async (ctx, args) => {
    return await ctx.db.vectorSearch(args.table, {
      tenantId: "t1",
      field: "embedding",
      vector: [0, 0, 1],
    });
  },
});

mutation("insertReserved", {
  access: { public: AUTH_AREA_REASON },
  args: { table: v.string() },
  handler: async (ctx, args) => {
    const id = ctx.newId();
    await ctx.db.insert(args.table, { id, tenantId: "t1", text: "x" });
    return { id };
  },
});

mutation("patchReserved", {
  access: { public: AUTH_AREA_REASON },
  args: { table: v.string(), id: v.string() },
  handler: async (ctx, args) => {
    await ctx.db.patch(args.table, args.id, { text: "y" });
    return null;
  },
});

mutation("deleteReserved", {
  access: { public: AUTH_AREA_REASON },
  args: { table: v.string(), id: v.string() },
  handler: async (ctx, args) => {
    await ctx.db.delete(args.table, args.id);
    return null;
  },
});

mutation("addNote", {
  access: { public: AUTH_AREA_REASON },
  args: { text: v.string() },
  handler: async (ctx, args) => {
    const id = ctx.newId();
    await ctx.db.insert("notes", { id, tenantId: "t1", text: args.text, embedding: [0, 0, 1] });
    return { id };
  },
});

mutation("scheduleTouch", {
  access: { public: AUTH_AREA_REASON },
  args: {},
  handler: async (ctx) => {
    await ctx.scheduler.runAt(await ctx.now(), "touchAuth", {}, { idempotencyKey: "touch-auth-m1" });
    return null;
  },
});

internalAction("touchAuth", {
  args: {},
  handler: async (ctx) => {
    await ctx.runMutation("insertAuth", {});
  },
});

internalMutation("insertAuth", {
  args: {},
  handler: async (ctx) => {
    const id = ctx.newId();
    await ctx.db.insert("auth_sessions", { id, tenantId: "t1", text: "no" });
    return null;
  },
});
