// Scene for tests/harden.rs: ways a call could leave something behind that runs in, or is visible to, another call.
index("notes", "notes_by_tenant", ["tenantId", "tag"]);

// A callback left over from one call cannot write into the next call's transaction.
let pending = null;
let staleError = null;
mutation("arm", {
  access: { public: "fixture: isolate hardening (harden.rs)" },
  args: { tenantId: v.string() },
  handler: async (ctx, args) => {
    new Promise((resolve) => { pending = resolve; })
      .then(() => ctx.db.insert("notes", { id: ctx.newId(), tenantId: args.tenantId, tag: "stale" }))
      .catch((err) => { staleError = String(err); });
    return null;
  },
});
mutation("fire", {
  access: { public: "fixture: isolate hardening (harden.rs)" },
  args: { tenantId: v.string() },
  handler: async (ctx, args) => {
    const had = pending !== null;
    if (pending) { pending(); pending = null; }
    for (let i = 0; i < 5; i++) await Promise.resolve();
    await ctx.db.insert("notes", { id: ctx.newId(), tenantId: args.tenantId, tag: "fire" });
    return { had };
  },
});
query("staleError", { access: { public: "fixture: isolate hardening (harden.rs)" }, args: { tenantId: v.string() }, handler: async () => staleError });
query("tags", {
  access: { public: "fixture: isolate hardening (harden.rs)" },
  args: { tenantId: v.string() },
  handler: async (ctx, args) => {
    const rows = await ctx.db.query("notes").withIndex("notes_by_tenant", (q) => q.eq("tenantId", args.tenantId)).take(100).list();
    return rows.map((r) => r.tag).sort();
  },
});

// APIs that leave work for after the call or depend on the garbage collector: banned.
query("bans", {
  access: { public: "fixture: isolate hardening (harden.rs)" },
  args: { tenantId: v.string() },
  handler: async () => {
    const throws = (f) => { try { f(); return false; } catch (_e) { return true; } };
    return {
      finalization: throws(() => new FinalizationRegistry(() => {})),
      weakRef: throws(() => new WeakRef({})),
      waitAsync: throws(() => Atomics.waitAsync(new Int32Array(new SharedArrayBuffer(4)), 0, 0)),
      wasmInstantiate: throws(() => WebAssembly.instantiate(new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0]))),
      wasmCompile: throws(() => WebAssembly.compile(new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0]))),
    };
  },
});

// Things hung off intrinsic methods (beyond what the reset snapshots).
query("poison", {
  access: { public: "fixture: isolate hardening (harden.rs)" },
  args: { tenantId: v.string() },
  handler: async () => {
    try { Array.prototype.push.cache = "x"; } catch (_e) {}
    try { Object.setPrototypeOf(Array.prototype.map, { evil: 1 }); } catch (_e) {}
    try { Object.defineProperty(Object.prototype.hasOwnProperty, "leak", { value: 1 }); } catch (_e) {}
    try { Object.getOwnPropertyDescriptor(Map.prototype, "size").get.leak = 1; } catch (_e) {}
    return null;
  },
});
query("seePoison", {
  access: { public: "fixture: isolate hardening (harden.rs)" },
  args: { tenantId: v.string() },
  handler: async () => [
    Array.prototype.push.cache ?? null,
    Array.prototype.map.evil ?? null,
    Object.prototype.hasOwnProperty.leak ?? null,
    Object.getOwnPropertyDescriptor(Map.prototype, "size").get.leak ?? null,
    Object.getPrototypeOf(Array.prototype.map) === Function.prototype,
  ],
});

// Legacy RegExp statics: the last match from another call.
query("match", {
  access: { public: "fixture: isolate hardening (harden.rs)" },
  args: { tenantId: v.string() },
  handler: async () => { /(sec)ret-(\w+)/.exec("secret-" + "ana"); return null; },
});
query("lastMatch", {
  access: { public: "fixture: isolate hardening (harden.rs)" },
  args: { tenantId: v.string() },
  handler: async () => ["$1", "$2", "$3", "$9", "input", "$_", "lastMatch", "$&", "lastParen", "$+",
    "leftContext", "$`", "rightContext", "$'"].filter((k) => RegExp[k] !== undefined),
});

// Engine internals are not reachable from the scene.
const topArguments = typeof arguments;
query("internals", {
  access: { public: "fixture: isolate hardening (harden.rs)" },
  args: { tenantId: v.string() },
  handler: async () => ({
    deno: typeof globalThis.Deno,
    denoName: typeof Deno,
    topArguments,
    // The real global object (indirect eval), with no engine names.
    globalNames: Object.getOwnPropertyNames((0, eval)("this")).filter((n) => /deno|bootstrap|^__|ops/i.test(n)),
    names: [
      typeof __identity, typeof __setCaller, typeof __caller, typeof __call, typeof __opCall, typeof __ops,
      typeof __vitralInput, typeof __handlers, typeof __loadTok, typeof __loadCall, typeof __reg,
      typeof __decl, typeof __callerState, typeof __auth,
    ],
  }),
});
