// stripe:verifyWebhook: checks the `Stripe-Signature` header of a webhook against the exact bytes of
// its body (your project's `httpAction` passes `await req.text()` and `req.headers["stripe-signature"]`).
// It is an internalMutation so that it has `ctx.crypto` and `ctx.now()`; it writes nothing. The
// result is `{ ok: true, event }` or `{ ok: false, error: { code, message } }`, `code` being
// `missing_secret` (STRIPE_WEBHOOK_SECRET is unset: a server problem), `bad_args`, `bad_header`,
// `no_match` (wrong secret or a body that is not the one signed), `outside_tolerance` (a replayed
// or very late delivery) or `bad_payload` (a good signature on something that is not a JSON object).

/** Default tolerance between the signature's timestamp and now, in seconds. */
const DEFAULT_TOLERANCE_SECS = 300;

/** `t=<unix secs>,v1=<hex>,v1=<hex>,v0=…` -> the timestamp and every `v1` value; other schemes are ignored. */
function parseSignature(header: string): { t: string; v1: string[] } | null {
  let t: string | null = null;
  const v1: string[] = [];
  for (const part of header.split(",")) {
    const eq = part.indexOf("=");
    if (eq < 0) continue;
    const name = part.slice(0, eq).trim();
    const value = part.slice(eq + 1).trim();
    if (name === "t" && t === null) t = value;
    else if (name === "v1" && value !== "") v1.push(value);
  }
  if (t === null || !/^[0-9]{1,15}$/.test(t) || v1.length === 0) return null;
  return { t, v1 };
}

internalMutation("stripe:verifyWebhook", {
  args: { payload: v.string(), signature: v.string(), toleranceSecs: v.optional(v.number()) },
  handler: async (ctx, args) => {
    const fail = (code: string, message: string) => ({ ok: false as const, error: { code, message } });
    const secret = process.env.STRIPE_WEBHOOK_SECRET;
    if (secret === undefined || secret === "") return fail("missing_secret", "STRIPE_WEBHOOK_SECRET is not set");
    const tolerance = args.toleranceSecs ?? DEFAULT_TOLERANCE_SECS;
    if (!Number.isFinite(tolerance) || tolerance < 0) return fail("bad_args", "toleranceSecs must be a number of seconds, 0 or more");
    const parsed = parseSignature(args.signature);
    if (parsed === null) return fail("bad_header", "the signature header has no timestamp (t=) or no v1 signature");
    const expected = ctx.crypto.hmacSha256(secret, `${parsed.t}.${args.payload}`);
    // Every candidate is compared (no early exit): Stripe sends several v1 while a secret rotates.
    let matched = false;
    for (const candidate of parsed.v1) {
      if (ctx.crypto.timingSafeEqual(expected, candidate)) matched = true;
    }
    if (!matched) return fail("no_match", "the signature does not match the payload");
    // `ctx.now()` is milliseconds since the epoch.
    const nowSecs = Math.floor(ctx.now() / 1000);
    if (Math.abs(nowSecs - Number(parsed.t)) > tolerance) {
      return fail("outside_tolerance", "the signature timestamp is outside the tolerance");
    }
    let event: unknown;
    try {
      event = JSON.parse(args.payload);
    } catch {
      return fail("bad_payload", "the payload is not valid JSON");
    }
    if (event === null || typeof event !== "object" || Array.isArray(event)) {
      return fail("bad_payload", "the payload is not a JSON object");
    }
    return { ok: true as const, event };
  },
});
