// Scene for tests/access.rs: one query and one mutation per `access` mode. All of them declare
// `access`, so the scene also loads under VITRAL_ACCESS=enforce.
//
// `m_*` inserts into `runs` and writes a log line: if the gate rejects the call, there is neither a
// document nor a line (the handler does not run).

const MODES = [
  ["member", "member", true],
  ["admin", "admin", true],
  ["editor", { role: ["editor"] }, true],
  ["team", { member: { table: "team", userField: "uid", role: ["editor"] } }, true],
  ["team0", { member: { table: "team", userField: "uid" } }, true],
  ["self", "self", true],
  ["user", "user", false],
  ["server", "server", true],
  ["server0", "server", false],
  ["project", "project", false],
  ["public", { public: "fixture: open on purpose" }, false],
  ["custom", { custom: "fixture: the guard lives in the handler" }, false],
];

for (const [name, access, tenant] of MODES) {
  const args = tenant ? { tenantId: v.string() } : {};
  query("q_" + name, {
    args,
    access,
    handler: async (_ctx, a) => ({ ok: name, tenantId: a.tenantId ?? null }),
  });
  mutation("m_" + name, {
    args,
    access,
    handler: async (ctx, a) => {
      console.log("ran " + name);
      await ctx.db.insert("runs", { id: ctx.newId(), tenantId: a.tenantId ?? "-", mode: name });
      return { ok: name };
    },
  });
}

// Writes membership rows (to `members`, `team`, or anywhere else) with whatever role is asked for,
// including one that is not a string.
mutation("seed", {
  args: { table: v.string(), doc: v.any() },
  access: "project",
  handler: async (ctx, args) => {
    await ctx.db.insert(args.table, args.doc);
    return null;
  },
});

// Changes fields of a document (for example the `role` of a membership row).
mutation("patchDoc", {
  args: { table: v.string(), id: v.string(), tenantId: v.string(), fields: v.any() },
  access: "project",
  handler: async (ctx, args) => {
    await ctx.db.patch(args.table, args.id, args.fields, { tenantId: args.tenantId });
    return null;
  },
});

mutation("unseed", {
  args: { table: v.string(), id: v.string(), tenantId: v.string() },
  access: "project",
  handler: async (ctx, args) => {
    await ctx.db.delete(args.table, args.id, { tenantId: args.tenantId });
    return null;
  },
});

// `custom` with a real guard in the handler: a `flags { deny: true }` row closes it. Used to
// check that the replay of a custom mutation is not delivered even if the handler would let it through today.
mutation("m_custom_flag", {
  args: { tenantId: v.string() },
  access: { custom: "fixture: the guard is a switch in flags" },
  handler: async (ctx, a) => {
    const flag = await ctx.db.query("flags").where({ tenantId: a.tenantId }).first();
    if (flag !== null && flag.deny === true) throw new Error("denied by the handler");
    console.log("ran custom_flag");
    await ctx.db.insert("runs", { id: ctx.newId(), tenantId: a.tenantId, mode: "custom_flag" });
    return { ok: "custom_flag" };
  },
});

// The gate (`member`) and the handler both read the caller's membership: a single read of `members`.
query("q_member_twice", {
  args: { tenantId: v.string() },
  access: "member",
  handler: async (ctx, a) => {
    await ctx.auth.requireMember(a.tenantId);
    return { twice: true };
  },
});

// Deletes the caller's membership row and asks for it again in the same call: after a
// write, `requireMember` sees what was written (the per-call cache does not survive a write).
mutation("m_member_revoke_self", {
  args: { tenantId: v.string() },
  access: "member",
  handler: async (ctx, a) => {
    const me = await ctx.auth.getUserIdentity();
    const row = await ctx.db.query("members").where({ tenantId: a.tenantId, userId: me.tokenIdentifier }).first();
    await ctx.db.delete("members", row.id, { tenantId: a.tenantId });
    await ctx.auth.requireMember(a.tenantId);
    return { stillMember: true };
  },
});

// A membership read that is still in flight when the handler writes that same row: its result is
// from before the write and must not stay in the per-call cache (the last read sees the write).
mutation("m_member_overlap", {
  args: { tenantId: v.string() },
  access: "member",
  handler: async (ctx, a) => {
    const team = { table: "team", userField: "uid" };
    const me = await ctx.auth.getUserIdentity();
    const pending = ctx.auth.requireMember(a.tenantId, team);
    await ctx.db.patch("team", "T:" + me.subject, { role: "viewer" }, { tenantId: a.tenantId });
    await pending;
    await ctx.auth.requireMember(a.tenantId, { ...team, role: ["editor"] });
    return { stillEditor: true };
  },
});

// What a handler sees as `this`: it is not the `__handlers` entry.
query("q_this", {
  args: {},
  access: "user",
  handler: async function () {
    return { policy: typeof this.policy, run: typeof this.run, http: typeof this.http };
  },
});

// Engine helpers are not reachable from the scene.
query("q_prelude", {
  args: {},
  access: "user",
  handler: async () => ({
    seen: [typeof __accessCopy, typeof __freezePolicy, typeof __samePolicy, typeof __gate, typeof __member],
  }),
});

// A route cannot be scheduled: it would run as `system` and its gate would let it through.
mutation("schedRoute", {
  args: {},
  access: "project",
  handler: async (ctx) => {
    await ctx.scheduler.runAt(ctx.now(), "http:POST /h/project", {}, { idempotencyKey: "route" });
    return null;
  },
});

// Schedules every `m_*` as a job (null identity = `system`): the gate does not apply.
mutation("runAllAsSystem", {
  args: { tenantId: v.string() },
  access: "project",
  handler: async (ctx, args) => {
    for (const [name, , tenant] of MODES) {
      await ctx.scheduler.runAt(ctx.now(), "m_" + name, tenant ? { tenantId: args.tenantId } : {}, { idempotencyKey: "sys-" + name });
    }
    return null;
  },
});

// `requireMember(t, { role })` called by hand from the handler (custom access: the guard is the handler's own).
query("manualRole", {
  args: { tenantId: v.string(), role: v.string() },
  access: { custom: "fixture: requireMember with a role in the handler" },
  handler: async (ctx, args) => {
    const m = await ctx.auth.requireMember(args.tenantId, { role: args.role });
    return { passed: true, member: m === null ? null : m.userId };
  },
});

// The gate (`member`) and the handler read `members`; with `public` neither one marks the result as identity-dependent.
query("members_count", {
  args: { tenantId: v.string() },
  access: "member",
  handler: async (ctx, args) => (await ctx.db.query("members").where({ tenantId: args.tenantId }).list()).length,
});

query("shared_count", {
  args: { tenantId: v.string() },
  access: { public: "fixture: does not read ctx.auth, so fan-out shares it" },
  handler: async (ctx, args) => (await ctx.db.query("runs").where({ tenantId: args.tenantId }).list()).length,
});

query("who", {
  args: {},
  access: "user",
  handler: async (ctx) => {
    const me = await ctx.auth.getUserIdentity();
    return me === null ? null : me.tokenIdentifier;
  },
});

// httpActions, one per allowed mode (not `server`: a route has no tenant, so that is a load error).
for (const [name, access] of [
  ["public", { public: "fixture: webhook without credentials" }],
  ["user", "user"],
  ["project", "project"],
]) {
  httpAction({
    path: "/h/" + name,
    method: "POST",
    access,
    handler: async (ctx) => {
      console.log("http ran " + name);
      return { status: 200, body: { ok: name, kind: ctx.auth.kind } };
    },
  });
}

// An httpAction that calls a `member` mutation with the httpAction's identity.
httpAction({
  path: "/h/call",
  method: "POST",
  access: { public: "fixture: checks that runMutation inherits the identity" },
  handler: async (ctx, req) => {
    try {
      await ctx.runMutation("m_member", await req.json());
      return { status: 200, body: { error: null } };
    } catch (e) {
      return { status: 200, body: { error: String(e && e.message) } };
    }
  },
});
