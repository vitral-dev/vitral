internalMutation("record", {
  args: { event: v.string(), amount: v.number() },
  handler: async (ctx, args) => {
    const id = ctx.newId();
    await ctx.db.insert("events", { id, tenantId: "t", ...args });
    return { id };
  },
});

query("events", {
  access: { public: "fixture: anonymous httpAction routes (http_routes.rs)" },
  args: {},
  handler: async (ctx) => ctx.db.query("events").where({ tenantId: "t" }).collect(),
});

httpAction({
  access: { public: "fixture: anonymous httpAction routes (http_routes.rs)" },
  path: "/hooks/pay",
  method: "POST",
  handler: async (ctx, req) => {
    if (req.headers["x-signature"] !== "s3cret") return { status: 401, body: "invalid signature" };
    const event = await req.json();
    const out = await ctx.runMutation("record", { event: event.id, amount: event.amount });
    return { status: 200, body: { ok: true, id: out.id }, headers: { "x-hook": "1" } };
  },
});

httpAction({
  access: { public: "fixture: anonymous httpAction routes (http_routes.rs)" },
  pathPrefix: "/files/",
  method: "GET",
  handler: async (ctx, req) => {
    const who = await ctx.auth.getUserIdentity();
    return { body: { path: req.path, q: req.query.q || null, who: who && who.subject } };
  },
});

httpAction({
  access: { public: "fixture: anonymous httpAction routes (http_routes.rs)" },
  path: "/boom",
  method: "POST",
  handler: async () => { throw new Error("internal secret 42"); },
});
