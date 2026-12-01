// console.* in every function class (src/logs.rs).
query("hello", {
  access: { public: "fixture: console.* in every function class (logs.rs)" },
  args: {},
  handler: async () => {
    console.log("hello", { a: 1 });
    console.warn("careful");
    return 1;
  },
});

query("boom", {
  access: { public: "fixture: console.* in every function class (logs.rs)" },
  args: {},
  handler: async () => {
    console.info("before");
    throw new Error("exploded " + process.env.SECRET);
  },
});

query("spam", {
  access: { public: "fixture: console.* in every function class (logs.rs)" },
  args: {},
  handler: async () => {
    for (let i = 0; i < 300; i++) console.log("line " + i);
    return 300;
  },
});

// A secret that straddles the 4 KiB line cut: it is masked before the line is cut.
query("straddle", {
  access: { public: "fixture: console.* in every function class (logs.rs)" },
  args: {},
  handler: async () => {
    console.log("x".repeat(4090) + process.env.SECRET);
    return 0;
  },
});

query("quiet", { access: { public: "fixture: console.* in every function class (logs.rs)" }, args: {}, handler: async () => 0 });

mutation("write", {
  access: { public: "fixture: console.* in every function class (logs.rs)" },
  args: {},
  handler: async (ctx) => {
    console.error("from mutation", process.env.SECRET);
    await ctx.scheduler.runAt(await ctx.now(), "act", {}, { idempotencyKey: "logs-act" });
    return null;
  },
});

internalAction("act", {
  args: {},
  handler: async (ctx) => {
    console.log("in action");
    await ctx.runMutation("nested", {});
  },
});

internalMutation("nested", {
  args: {},
  handler: async () => {
    console.debug("in a nested mutation");
    return null;
  },
});

httpAction({
  access: { public: "fixture: console.* in every function class (logs.rs)" },
  path: "/hello",
  method: "GET",
  handler: async () => {
    console.log("from http");
    return { body: { ok: true } };
  },
});

// An engine fault (Postgres does not accept \0 in text) that the scene catches, then a throw
// with a message the engine treats as a retry signal. It runs only once: the scene does not ask for a retry.
query("faultThen", {
  access: { public: "fixture: console.* in every function class (logs.rs)" },
  args: { message: v.string() },
  handler: async (ctx, args) => {
    console.log("run " + args.message);
    try {
      await ctx.db.get("notes", "a\u0000b");
    } catch (_) {
      // ignore
    }
    throw new Error(args.message);
  },
});
