query("proto", {
  access: { public: "fixture: isolate security limits (security.rs)" },
  args: { x: v.any() },
  handler: async (_ctx, args) => ({
    admin: (args.x as any).admin === true,
    own: Object.keys(args.x as object),
    plain: Object.getPrototypeOf(args.x) === Object.prototype,
  }),
});

// Every run must see a clean globalThis.
query("leak", {
  access: { public: "fixture: isolate security limits (security.rs)" },
  args: {},
  handler: async () => {
    const g = globalThis as any;
    const before = g.__leak === undefined ? null : g.__leak;
    g.__leak = "other tenant";
    Object.prototype.toString = () => "pwned";
    return before;
  },
});

query("bomb", {
  access: { public: "fixture: isolate security limits (security.rs)" },
  args: {},
  handler: async () => {
    const parts: string[] = [];
    for (;;) parts.push("x".repeat(1 << 20) + parts.length);
  },
});

// A scene error that talks about time is still the scene's own error: it is not a timeout.
query("throwsText", {
  access: { public: "fixture: isolate security limits (security.rs)" },
  args: { message: v.string() },
  handler: async (_ctx, args) => {
    throw new Error(args.message);
  },
});

// A route that throws whatever text it is given: a "server busy" from the scene is not a 503.
httpAction({
  access: { public: "fixture: isolate security limits (security.rs)" },
  path: "/throw",
  method: "GET",
  handler: async (_ctx, req) => {
    throw new Error(req.query.message);
  },
});

query("spin", {
  access: { public: "fixture: isolate security limits (security.rs)" },
  args: {},
  handler: async () => {
    for (;;) {}
  },
});

query("ok", { access: { public: "fixture: isolate security limits (security.rs)" }, args: {}, handler: async () => String({}) });

httpAction({
  access: { public: "fixture: isolate security limits (security.rs)" },
  path: "/fetch",
  method: "GET",
  handler: async (ctx, req) => {
    try {
      const r = await ctx.fetch(req.query.url);
      return { body: { ok: true, status: (r as any).status } };
    } catch (e) {
      return { body: { ok: false, message: String((e as Error).message ?? e) } };
    }
  },
});

httpAction({
  access: { public: "fixture: isolate security limits (security.rs)" },
  path: "/slow",
  method: "GET",
  handler: async () => {
    let n = 0;
    for (let i = 0; i < 3e8; i++) n += i & 1;
    return { body: { ok: true } };
  },
});

vectorIndex("vecs", "emb", 3);

// The insert writes the row and then the vector fails: the handler catches the error and carries on.
mutation("halfWrite", {
  access: { public: "fixture: isolate security limits (security.rs)" },
  args: {},
  handler: async (ctx) => {
    try {
      await ctx.db.insert("vecs", { id: "v1", tenantId: "A", emb: [1, 2] });
    } catch (_) {
      // ignore
    }
    await ctx.db.insert("vecs", { id: "v2", tenantId: "A", emb: [1, 2, 3] });
    return null;
  },
});

// Access by id with a tenantId: another tenant's documents look like they do not exist.
mutation("tenantProbe", {
  access: { public: "fixture: isolate security limits (security.rs)" },
  args: {},
  handler: async (ctx) => {
    const err = async (f: () => Promise<unknown>) => {
      try {
        await f();
        return "ok";
      } catch (e) {
        return String((e as Error).message ?? e);
      }
    };
    await ctx.db.insert("notes", { id: "n1", tenantId: "A", text: "secret" });
    const file = await ctx.storage.reserve({ tenantId: "A", contentType: "text/plain" });
    return {
      getOther: await ctx.db.get("notes", "n1", { tenantId: "B" }),
      getOwn: (await ctx.db.get("notes", "n1", { tenantId: "A" }) as any)?.text ?? null,
      patchOther: await err(() => ctx.db.patch("notes", "n1", { text: "x" }, { tenantId: "B" })),
      moveTenant: await err(() => ctx.db.patch("notes", "n1", { tenantId: "B" })),
      sameTenant: await err(() => ctx.db.patch("notes", "n1", { tenantId: "A", text: "y" })),
      deleteOther: await err(() => ctx.db.delete("notes", "n1", { tenantId: "B" })),
      fileOther: await ctx.storage.get(file.fileId, { tenantId: "B" }),
      fileOwn: (await ctx.storage.get(file.fileId, { tenantId: "A" })) !== null,
      fileDeleteOther: await err(() => ctx.storage.delete(file.fileId, { tenantId: "B" })),
      after: (await ctx.db.get("notes", "n1") as any)?.tenantId ?? null,
    };
  },
});

mutation("reserveFile", {
  access: { public: "fixture: isolate security limits (security.rs)" },
  args: { tenantId: v.string(), contentType: v.string() },
  handler: async (ctx, args) => await ctx.storage.reserve(args),
});

query("fileUrl", {
  access: { public: "fixture: isolate security limits (security.rs)" },
  args: { fileId: v.string(), tenantId: v.string() },
  handler: async (ctx, args) => await ctx.storage.getUrl(args.fileId, { tenantId: args.tenantId }),
});

// Postgres rejects \u0000 in jsonb: that is an engine fault and its text does not reach the client.
mutation("sqlFail", {
  access: { public: "fixture: isolate security limits (security.rs)" },
  args: {},
  handler: async (ctx) => {
    await ctx.db.insert("notes", { id: "z", tenantId: "A", text: "a\u0000b" });
    return null;
  },
});

mutation("userFail", {
  access: { public: "fixture: isolate security limits (security.rs)" },
  args: {},
  handler: async () => {
    throw new Error("scene message");
  },
});

query("big", { access: { public: "fixture: isolate security limits (security.rs)" }, args: { n: v.number() }, handler: async (_ctx, args) => "x".repeat(1 << 20) + args.n });

mutation("slowMut", {
  access: { public: "fixture: isolate security limits (security.rs)" },
  args: {},
  handler: async () => {
    let n = 0;
    for (let i = 0; i < 2e8; i++) n += i & 1;
    return n;
  },
});

httpAction({
  access: { public: "fixture: isolate security limits (security.rs)" },
  path: "/kind",
  method: "GET",
  handler: async (ctx) => ({ body: { kind: ctx.auth.kind, user: (await ctx.auth.getUserIdentity()) !== null } }),
});

query("kindQ", { access: { public: "fixture: isolate security limits (security.rs)" }, args: {}, handler: async (ctx) => ctx.auth.kind });
