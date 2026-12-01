query("hmac", {
  access: { public: "fixture: ctx.crypto in every function class (crypto.rs)" },
  args: { key: v.string(), text: v.string() },
  handler: async (ctx, args) => ctx.crypto.hmacSha256(args.key, args.text),
});

query("same", {
  access: { public: "fixture: ctx.crypto in every function class (crypto.rs)" },
  args: { a: v.string(), b: v.string() },
  handler: async (ctx, args) => ctx.crypto.timingSafeEqual(args.a, args.b),
});

query("badArgs", {
  access: { public: "fixture: ctx.crypto in every function class (crypto.rs)" },
  args: {},
  handler: async (ctx) => {
    try {
      ctx.crypto.hmacSha256("k", 42);
      return "passed";
    } catch (e) {
      return String(e.message);
    }
  },
});

// The global `crypto` is still banned.
query("globalCrypto", {
  access: { public: "fixture: ctx.crypto in every function class (crypto.rs)" },
  args: {},
  handler: async () => {
    try {
      return String(crypto.subtle);
    } catch (e) {
      return String(e.message);
    }
  },
});

mutation("signInMutation", {
  access: { public: "fixture: ctx.crypto in every function class (crypto.rs)" },
  args: { key: v.string(), text: v.string() },
  handler: async (ctx, args) => ({ sig: ctx.crypto.hmacSha256(args.key, args.text) }),
});

httpAction({
  access: { public: "fixture: ctx.crypto in every function class (crypto.rs)" },
  path: "/verify",
  method: "POST",
  handler: async (ctx, req) => {
    const body = await req.text();
    const want = ctx.crypto.hmacSha256("secret", body);
    const ok = ctx.crypto.timingSafeEqual(want, req.headers["x-sig"] || "");
    return { status: ok ? 200 : 401, body: { ok } };
  },
});
