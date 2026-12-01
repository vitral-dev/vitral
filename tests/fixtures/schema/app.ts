defineTable("contacts", {
  name: v.string(),
  status: v.union(v.literal("lead"), v.literal("customer")),
  owner: v.optional(v.id("users")),
  score: v.int64(),
  tags: v.record(v.boolean()),
  note: v.optional(v.union(v.string(), v.null())),
});
defineTable("logs", { msg: v.string() }, { strict: false });

mutation("addContact", {
  access: { public: "fixture: schema and validators (schema.rs)" },
  args: { doc: v.any() },
  returns: v.object({ id: v.id("contacts") }),
  handler: async (ctx, args) => {
    const id = ctx.newId();
    await ctx.db.insert("contacts", { id, tenantId: "t", ...args.doc });
    return { id };
  },
});

mutation("patchContact", {
  access: { public: "fixture: schema and validators (schema.rs)" },
  args: { id: v.string(), fields: v.any() },
  handler: async (ctx, args) => {
    await ctx.db.patch("contacts", args.id, args.fields);
    return null;
  },
});

mutation("addLog", {
  access: { public: "fixture: schema and validators (schema.rs)" },
  args: { doc: v.any() },
  handler: async (ctx, args) => {
    await ctx.db.insert("logs", { id: ctx.newId(), tenantId: "t", ...args.doc });
    return null;
  },
});

mutation("badReturn", {
  access: { public: "fixture: schema and validators (schema.rs)" },
  args: {},
  returns: v.string(),
  handler: async (ctx) => {
    await ctx.db.insert("logs", { id: ctx.newId(), tenantId: "t", msg: "should not remain" });
    return 5;
  },
});

// Intentionally no `access`: schema.rs checks that codegen marks it as undeclared. That is why
// schema.rs starts this scene in `warn` mode.
query("count", {
  args: {},
  returns: v.object({ contacts: v.number(), logs: v.number() }),
  handler: async (ctx) => ({
    contacts: (await ctx.db.query("contacts").where({ tenantId: "t" }).collect()).length,
    logs: (await ctx.db.query("logs").where({ tenantId: "t" }).collect()).length,
  }),
});

internalMutation("hidden", { args: {}, handler: async () => null });
