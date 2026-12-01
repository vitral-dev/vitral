query("whoami", {
  access: { public: "fixture: user identity without an access rule (auth.rs)" },
  args: {},
  handler: async (ctx) => {
    return await ctx.auth.getUserIdentity();
  },
});

query("myNotes", {
  access: { public: "fixture: user identity without an access rule (auth.rs)" },
  args: {},
  handler: async (ctx) => {
    const me = await ctx.auth.getUserIdentity();
    if (me === null) throw new Error("not authenticated");
    return await ctx.db.query("notes").where({ tenantId: me.subject }).list();
  },
});

mutation("addNote", {
  access: { public: "fixture: user identity without an access rule (auth.rs)" },
  args: { text: v.string() },
  handler: async (ctx, args) => {
    const me = await ctx.auth.getUserIdentity();
    if (me === null) throw new Error("not authenticated");
    const id = ctx.newId();
    await ctx.db.insert("notes", { id, tenantId: me.subject, text: args.text });
    return { id, owner: me.tokenIdentifier };
  },
});

internalMutation("secretWipe", {
  args: {},
  handler: async () => {
    return "should not run";
  },
});

internalQuery("secretRead", {
  args: {},
  handler: async () => "should not run",
});

query("claimProto", {
  access: { public: "fixture: user identity without an access rule (auth.rs)" },
  args: {},
  handler: async (ctx) => {
    const me = (await ctx.auth.getUserIdentity()) as any;
    const addr = me === null ? null : me.address;
    return { isAdmin: addr != null && addr.isAdmin === true, keys: addr == null ? [] : Object.keys(addr) };
  },
});

// requireMember: members live in `members` { tenantId, userId: tokenIdentifier, role }.
mutation("joinTenant", {
  access: { public: "fixture: user identity without an access rule (auth.rs)" },
  args: { tenantId: v.string(), role: v.string() },
  handler: async (ctx, args) => {
    const me = await ctx.auth.getUserIdentity();
    if (!me) throw new Error("not authenticated");
    await ctx.db.insert("members", {
      id: `${args.tenantId}:${me.subject}`,
      tenantId: args.tenantId,
      userId: me.tokenIdentifier,
      role: args.role,
    });
    return null;
  },
});

query("tenantSecret", {
  access: { custom: "requireMember inside the handler, with a variable role" },
  args: { tenantId: v.string(), role: v.optional(v.string()) },
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId, args.role ? { role: args.role } : undefined);
    return { ok: args.tenantId, server: ctx.auth.serverKey(), user: await ctx.auth.getUserIdentity() !== null };
  },
});

// Shared fan-out (tests/auth.rs): without ctx.auth the result is the same for everyone.
query("allNotes", {
  access: { public: "fixture: user identity without an access rule (auth.rs)" },
  args: {},
  handler: async (ctx) => (await ctx.db.query("notes").where({ tenantId: "ana" }).list()).length,
});

// Reads ctx.auth only when there are notes: it starts out shared and stops being shared.
query("sometimes", {
  access: { public: "fixture: user identity without an access rule (auth.rs)" },
  args: {},
  handler: async (ctx) => {
    const n = (await ctx.db.query("notes").where({ tenantId: "ana" }).list()).length;
    if (n === 0) return null;
    const me = await ctx.auth.getUserIdentity();
    return me === null ? "nobody" : me.subject;
  },
});

// Scene-level state (tests/auth.rs): passing someone else's tenantId does not give you their scene.
const kept = [];
query("keep", {
  access: { public: "fixture: user identity without an access rule (auth.rs)" },
  args: { tenantId: v.string(), value: v.string() },
  handler: async (_ctx, args) => {
    kept.push(args.value);
    return kept.slice();
  },
});
