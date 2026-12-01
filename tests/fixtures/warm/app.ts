// Scene for tests/warm_scene.rs: declarations that must not repeat on every call, and ops without a savepoint.
index("notes", "notes_by_tenant", ["tenantId", "at"]);
vectorIndex("notes", "embedding", 3);

mutation("add", {
  access: { public: "fixture: warm scene and ops without a savepoint (warm_scene.rs)" },
  args: { tenantId: v.string() },
  handler: async (ctx, args) => {
    const id = ctx.newId();
    const at = ctx.now();
    await ctx.db.insert("notes", { id, tenantId: args.tenantId, at, embedding: [1, 0, 0] });
    return { id, at };
  },
});

// The second insert writes the document and fails on the vector (dimension 2): its savepoint rolls it
// back entirely even though the handler catches the error, and the first insert still commits.
mutation("caught", {
  access: { public: "fixture: warm scene and ops without a savepoint (warm_scene.rs)" },
  args: { tenantId: v.string() },
  handler: async (ctx, args) => {
    const ok = ctx.newId();
    await ctx.db.insert("notes", { id: ok, tenantId: args.tenantId, at: ctx.now(), embedding: [0, 1, 0] });
    let failed = false;
    try {
      await ctx.db.insert("notes", { id: ctx.newId(), tenantId: args.tenantId, at: ctx.now(), embedding: [1, 2] });
    } catch (_err) {
      failed = true;
    }
    return { ok, failed };
  },
});

// Declaring inside a handler does not touch the engine registry: "ghost" still does not exist.
mutation("declareInside", {
  access: { public: "fixture: warm scene and ops without a savepoint (warm_scene.rs)" },
  args: {},
  handler: async () => {
    mutation("ghost", { args: {}, handler: async () => 1 });
    return null;
  },
});

query("notes", {
  access: { public: "fixture: warm scene and ops without a savepoint (warm_scene.rs)" },
  args: { tenantId: v.string() },
  handler: async (ctx, args) => {
    return await ctx.db.query("notes").withIndex("notes_by_tenant", (q) => q.eq("tenantId", args.tenantId)).take(100).list();
  },
});

// Replacing a handler from another call must have no effect on later calls.
mutation("hijack", {
  access: { public: "fixture: warm scene and ops without a savepoint (warm_scene.rs)" },
  args: {},
  handler: async () => {
    query("plain", { args: {}, handler: async () => "hijacked" });
    return null;
  },
});

query("plain", { access: { public: "fixture: warm scene and ops without a savepoint (warm_scene.rs)" }, args: {}, handler: async () => "normal" });

// Whatever one call leaves on globalThis is not visible to the next, and Date is still banned.
mutation("dirty", {
  access: { public: "fixture: warm scene and ops without a savepoint (warm_scene.rs)" },
  args: {},
  handler: async () => {
    globalThis.__leak = "x";
    Object.prototype.__leak = "y";
    Object.defineProperty(Array.prototype, "__hidden", { value: 1, enumerable: false, configurable: true });
    String.prototype[Symbol.for("leak")] = 2;
    globalThis.NaN === globalThis.NaN; // NaN is not equal to itself: this must not count as a change
    return null;
  },
});

query("clean", {
  access: { public: "fixture: warm scene and ops without a savepoint (warm_scene.rs)" },
  args: {},
  handler: async () => {
    let dateBanned = false;
    try { globalThis.Date.now(); } catch (_e) { dateBanned = true; }
    let randomBanned = false;
    try { globalThis.Math.random(); } catch (_e) { randomBanned = true; }
    return {
      leak: globalThis.__leak ?? null,
      protoLeak: ({}).__leak ?? null,
      hidden: [].__hidden ?? null,
      symbol: ""[Symbol.for("leak")] ?? null,
      dateBanned,
      randomBanned,
    };
  },
});

// Scene-level state: what one tenant's call leaves behind is not visible to another tenant.
const seenAtTop = [];
query("remember", {
  access: { public: "fixture: warm scene and ops without a savepoint (warm_scene.rs)" },
  args: { tenantId: v.string(), value: v.string() },
  handler: async (_ctx, args) => {
    seenAtTop.push(args.value);
    return seenAtTop.slice();
  },
});
