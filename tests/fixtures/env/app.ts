// process.env in every function class (src/envvars.rs).
const atLoad = process.env.FROM_CONTAINER ?? null;

query("read", {
  access: { public: "fixture: process.env in every function class (envvars.rs)" },
  args: { name: v.string() },
  handler: async (_ctx, args) => ({ value: process.env[args.name] ?? null, atLoad }),
});

mutation("save", {
  access: { public: "fixture: process.env in every function class (envvars.rs)" },
  args: { name: v.string() },
  handler: async (ctx, args) => {
    const id = ctx.newId();
    await ctx.db.insert("seen", { id, tenantId: "t", kind: "mutation", value: process.env[args.name] ?? null });
    return { value: process.env[args.name] ?? null };
  },
});

mutation("later", {
  access: { public: "fixture: process.env in every function class (envvars.rs)" },
  args: { name: v.string() },
  handler: async (ctx, args) => {
    await ctx.scheduler.runAt(await ctx.now(), "fromAction", { name: args.name }, { idempotencyKey: "env-" + args.name });
    return null;
  },
});

internalAction("fromAction", {
  args: { name: v.string() },
  handler: async (ctx, args) => {
    await ctx.runMutation("record", { kind: "action", value: process.env[args.name] ?? null });
  },
});

internalMutation("record", {
  args: { kind: v.string(), value: v.union(v.string(), v.null()) },
  handler: async (ctx, args) => {
    await ctx.db.insert("seen", { id: ctx.newId(), tenantId: "t", kind: args.kind, value: args.value });
  },
});

query("seen", {
  access: { public: "fixture: process.env in every function class (envvars.rs)" },
  args: { kind: v.string() },
  handler: async (ctx, args) => ctx.db.query("seen").where({ tenantId: "t", kind: args.kind }).collect(),
});

query("frozen", {
  access: { public: "fixture: process.env in every function class (envvars.rs)" },
  args: {},
  handler: async () => {
    try { process.env.NEW = "x"; } catch (_e) { /* strict mode */ }
    return { added: process.env.NEW ?? null, isGlobal: typeof globalThis.process };
  },
});

httpAction({
  access: { public: "fixture: process.env in every function class (envvars.rs)" },
  path: "/env",
  method: "GET",
  handler: async () => ({ body: { value: process.env.FROM_CONTAINER ?? null } }),
});
