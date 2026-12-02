// The Stripe app without an engine: the CLI accepts and bundles server.ts (and the action files it
// imports), the bundle is evaluated with stub globals and its actions are driven with a fake ctx (a mock `fetch`, a mock
// `runMutation`, node:crypto behind `ctx.crypto`). No network, no live key. The engine-backed test
// is stripe.integration.test.ts.
import { describe, expect, test } from "bun:test";
import { createHmac, timingSafeEqual } from "node:crypto";
import { readdirSync, readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

import { bundleEntry } from "../../../cli/src/bundle.ts";
import { defineComponent, defineProject } from "../../../cli/src/define.ts";
import { resolveComponent } from "../../../cli/src/project.ts";
import { LAST_ATTEMPT } from "../lib/attempts.ts";

const PACKAGE_DIR = fileURLToPath(new URL("..", import.meta.url));
const SERVER_ENTRY = `${PACKAGE_DIR}server.ts`;
const pkg = JSON.parse(readFileSync(`${PACKAGE_DIR}package.json`, "utf8")) as Record<string, unknown>;
const manifest = JSON.parse(readFileSync(`${PACKAGE_DIR}vitral.component.json`, "utf8")) as Record<string, any>;

// Obvious fakes, assembled at run time so no literal in this file looks like a key.
const KEY = ["sk", "test", "fake", "for", "unit", "tests"].join("_");
const WEBHOOK_SECRET = ["whsec", "fake", "for", "unit", "tests"].join("_");
const HOOK = "billing:onStripeResult";

/** The same descriptor the app's component.js builds, with `@vitral-dev/cli/config` taken from the sources. */
const stripe = defineComponent({
  manifest: new URL("../vitral.component.json", import.meta.url),
  entry: new URL("../server.ts", import.meta.url),
  optionKeys: ["hooks"],
});

describe("manifest and package", () => {
  test("the manifest names the package, its secrets and its one hook", () => {
    expect(manifest.name).toBe("stripe");
    expect(manifest.package).toBe(pkg.name);
    expect(manifest.version).toBe(pkg.version);
    expect(manifest.mode).toBe("library");
    expect(manifest.schemaVersion).toBe(1);
    expect(manifest.engine).toEqual({ requires: ["components-v1"] });
    // Neither variable is required: a missing key is reported at run time, it does not fail a deploy.
    expect(manifest.env).toEqual([
      { name: "STRIPE_SECRET_KEY", secret: true },
      { name: "STRIPE_WEBHOOK_SECRET", secret: true },
    ]);
    expect(manifest.hooks).toEqual([
      {
        name: "onResult",
        kind: "internalMutation",
        optional: true,
        args: { requestId: "string", operation: "string", ok: "boolean", result: "any?", error: "any?" },
      },
    ]);
    expect(manifest.tables).toEqual({});
  });

  test("the package is private, 0.0.0, MIT, and ships its descriptor, types, manifest, entry, actions and lib", () => {
    expect(pkg.private).toBe(true);
    expect(pkg.version).toBe("0.0.0");
    expect(pkg.license).toBe("MIT");
    expect(pkg.files).toEqual(["component.js", "component.d.ts", "vitral.component.json", "server.ts", "actions", "lib", "LICENSE", "README.md"]);
    expect((pkg.repository as { directory: string }).directory).toBe("apps/stripe");
    expect(pkg.exports).toEqual({
      "./component": { types: "./component.d.ts", default: "./component.js" },
      "./package.json": "./package.json",
    });
    expect(readFileSync(`${PACKAGE_DIR}LICENSE`, "utf8")).toBe(readFileSync(`${PACKAGE_DIR}../../components/members/LICENSE`, "utf8"));
  });

  test("component.js points at the entry and accepts only hooks", () => {
    const js = readFileSync(`${PACKAGE_DIR}component.js`, "utf8");
    expect(js).toContain('new URL("./server.ts", import.meta.url)');
    expect(js).toContain('new URL("./vitral.component.json", import.meta.url)');
    expect(js).toContain('optionKeys: ["hooks"]');
  });

  test("the CLI reads it, with and without the hook option", () => {
    const bare = resolveComponent(stripe());
    expect(bare.name).toBe("stripe");
    expect(bare.package).toBe("@vitral-dev/stripe");
    expect(bare.options).toBeUndefined();
    expect(bare.optionsJson).toBe("{}");

    const bound = resolveComponent(stripe({ hooks: { onResult: HOOK } }));
    expect(bound.options).toEqual({ hooks: { onResult: HOOK } });
    expect(bound.optionsJson).toBe(JSON.stringify({ hooks: { onResult: HOOK } }));
    expect(defineProject({ components: [stripe({ hooks: { onResult: HOOK } })] }).components).toHaveLength(1);
  });

  test("any other option is an error", () => {
    expect(() => stripe({ apiKey: "x" } as never)).toThrow('unknown component option "apiKey" (accepted: hooks');
  });
});

/** What the engine's `v` would build; only the shape matters to these tests. */
const V = {
  string: () => ({ t: "string" }),
  number: () => ({ t: "number" }),
  boolean: () => ({ t: "boolean" }),
  any: () => ({ t: "any" }),
  literal: (value: unknown) => ({ t: "literal", value }),
  optional: (inner: unknown) => ({ t: "optional", inner }),
  array: (inner: unknown) => ({ t: "array", inner }),
  record: (inner: unknown) => ({ t: "record", inner }),
  object: (fields: unknown) => ({ t: "object", fields }),
  union: (...members: unknown[]) => ({ t: "union", members }),
};

interface Definition {
  args: Record<string, { t: string }>;
  handler: (ctx: any, args: any) => Promise<any>;
}

interface Loaded {
  actions: Map<string, Definition>;
  mutations: Map<string, Definition>;
  /** The `process.env` the handlers see; tests set and unset variables in it. */
  env: Record<string, string | undefined>;
}

/** Bundles server.ts like the CLI does for a unit, and runs the bundle with stub globals. */
async function load(options: Record<string, unknown> = {}): Promise<Loaded> {
  const bundle = await bundleEntry(SERVER_ENTRY, PACKAGE_DIR, 'component "stripe": ', JSON.stringify(options));
  const actions = new Map<string, Definition>();
  const mutations = new Map<string, Definition>();
  const env: Record<string, string | undefined> = {};
  const evaluate = new Function("internalAction", "internalMutation", "v", "process", bundle.js);
  evaluate(
    (name: string, def: Definition) => actions.set(name, def),
    (name: string, def: Definition) => mutations.set(name, def),
    V,
    { env },
  );
  return { actions, mutations, env };
}

interface Sent {
  url: string;
  method: string | undefined;
  headers: Record<string, string>;
  body: string | undefined;
}

type Canned = { status: number; body?: unknown; raw?: string; headers?: Record<string, string>; bodyTooLarge?: boolean } | { throws: string };

/** A fake action ctx: `fetch` records what was sent and plays the canned answers in order. */
function actionCtx(...canned: Canned[]) {
  const sent: Sent[] = [];
  const hookCalls: { name: string; args: Record<string, unknown> }[] = [];
  const queue = [...canned];
  const ctx = {
    attempt: 0,
    auth: null,
    crypto: nodeCrypto(),
    async fetch(url: string, init: { method?: string; headers?: Record<string, string>; body?: string } = {}) {
      sent.push({ url, method: init.method, headers: init.headers ?? {}, body: init.body });
      const next = queue.shift();
      if (next === undefined) throw new Error("the test queued no answer for this fetch");
      if ("throws" in next) throw new Error(next.throws);
      return {
        status: next.status,
        headers: next.headers ?? {},
        body: next.raw ?? (next.body === undefined ? "" : JSON.stringify(next.body)),
        ...(next.bodyTooLarge ? { bodyTooLarge: true } : {}),
      };
    },
    async runMutation(name: string, args: Record<string, unknown>) {
      hookCalls.push({ name, args });
      return null;
    },
  };
  return { ctx, sent, hookCalls };
}

/** `ctx.crypto` as the engine provides it (HMAC-SHA256 hex, constant-time equality). */
function nodeCrypto() {
  return {
    hmacSha256: (key: string, text: string) => createHmac("sha256", key).update(text, "utf8").digest("hex"),
    timingSafeEqual: (a: string, b: string) => {
      const x = Buffer.from(a, "utf8");
      const y = Buffer.from(b, "utf8");
      return x.length === y.length && timingSafeEqual(x, y);
    },
  };
}

/** Every string inside `value`, to check that a secret is nowhere in it. */
function strings(value: unknown): string[] {
  if (typeof value === "string") return [value];
  if (value !== null && typeof value === "object") return Object.values(value).flatMap(strings);
  return [];
}

function expectNoSecret(value: unknown): void {
  for (const text of strings(value)) {
    expect(text.includes(KEY)).toBe(false);
    expect(text.includes(WEBHOOK_SECRET)).toBe(false);
  }
}

function authorized(headers: Record<string, string>): boolean {
  return headers.authorization === `Bearer ${KEY}`;
}

describe("the layout: one file per action", () => {
  test("actions/ has one file per action, and server.ts only imports them", () => {
    expect(readdirSync(`${PACKAGE_DIR}actions`).sort()).toEqual(["create-checkout-session.ts", "create-customer.ts", "verify-webhook.ts"]);
    const server = readFileSync(SERVER_ENTRY, "utf8");
    const imports = [...server.matchAll(/^import\s+"([^"]+)";$/gm)].map((m) => m[1]);
    expect(imports).toEqual(["./actions/create-customer.ts", "./actions/create-checkout-session.ts", "./actions/verify-webhook.ts"]);
    // Nothing else in server.ts: no code, only comments and those imports.
    expect(server.split("\n").filter((l) => l.trim() !== "" && !l.startsWith("//") && !l.startsWith("import "))).toEqual([]);
    // Each action file declares exactly its own function.
    const declared = (file: string) =>
      [...readFileSync(`${PACKAGE_DIR}actions/${file}`, "utf8").matchAll(/^(?:internalAction|internalMutation)\("([^"]+)"/gm)].map((m) => m[1]);
    expect(declared("create-customer.ts")).toEqual(["stripe:createCustomer"]);
    expect(declared("create-checkout-session.ts")).toEqual(["stripe:createCheckoutSession"]);
    expect(declared("verify-webhook.ts")).toEqual(["stripe:verifyWebhook"]);
    // The shared code declares no function.
    for (const file of readdirSync(`${PACKAGE_DIR}lib`)) {
      expect(readFileSync(`${PACKAGE_DIR}lib/${file}`, "utf8")).not.toMatch(/^\s*(internalAction|internalMutation|internalQuery|query|mutation|action)\(/m);
    }
  });
});

describe("server.ts as the CLI bundles it", () => {
  test("bundles its action files with no bare import and no module syntax left, with the options inlined", async () => {
    const bundle = await bundleEntry(SERVER_ENTRY, PACKAGE_DIR, 'component "stripe": ', JSON.stringify({ hooks: { onResult: HOOK } }));
    expect(bundle.js).not.toMatch(/^\s*(import|export)\b/m);
    for (const file of ["actions/create-customer.ts", "actions/create-checkout-session.ts", "actions/verify-webhook.ts", "lib/run.ts", "lib/http.ts"]) {
      expect(bundle.inputs).toContain(`${PACKAGE_DIR}${file}`);
    }
    expect(bundle.js).toContain(JSON.stringify(HOOK));
    expect(bundle.js).not.toContain("__VITRAL_OPTIONS__".concat("."));
    for (const name of ["stripe:createCustomer", "stripe:createCheckoutSession", "stripe:verifyWebhook"]) {
      expect(bundle.js).toContain(`"${name}"`);
    }
  });

  test("declares exactly the three actions, in the namespace, as internal functions", async () => {
    const { actions, mutations } = await load();
    expect([...actions.keys()].sort()).toEqual(["stripe:createCheckoutSession", "stripe:createCustomer"]);
    expect([...mutations.keys()]).toEqual(["stripe:verifyWebhook"]);
    // Nothing a client could call, nothing outside the namespace, no tables, routes or crons.
    for (const file of ["server.ts", ...readdirSync(`${PACKAGE_DIR}actions`).map((f) => `actions/${f}`), ...readdirSync(`${PACKAGE_DIR}lib`).map((f) => `lib/${f}`)]) {
      expect(readFileSync(`${PACKAGE_DIR}${file}`, "utf8")).not.toMatch(/^\s*(query|mutation|action|httpAction|cronJobs|migration|defineTable|index|searchIndex|vectorIndex)\(/m);
    }
    expect(Object.keys(actions.get("stripe:createCustomer")!.args)).toEqual(["requestId", "email", "name", "description", "metadata"]);
    expect(Object.keys(actions.get("stripe:createCheckoutSession")!.args)).toEqual([
      "requestId",
      "mode",
      "successUrl",
      "cancelUrl",
      "lineItems",
      "customer",
      "customerEmail",
      "clientReferenceId",
      "metadata",
    ]);
    expect(Object.keys(mutations.get("stripe:verifyWebhook")!.args)).toEqual(["payload", "signature", "toleranceSecs"]);
  });

  test("the key is read when an action runs, not when the module loads", async () => {
    const loaded = await load();
    loaded.env.STRIPE_SECRET_KEY = KEY; // set after the load
    const { ctx, sent } = actionCtx({ status: 200, body: { id: "cus_1", email: null } });
    await loaded.actions.get("stripe:createCustomer")!.handler(ctx, { requestId: "r" });
    expect(authorized(sent[0]!.headers)).toBe(true);
  });
});

describe("stripe:createCustomer", () => {
  async function setup(options: Record<string, unknown> = { hooks: { onResult: HOOK } }) {
    const loaded = await load(options);
    loaded.env.STRIPE_SECRET_KEY = KEY;
    return { handler: loaded.actions.get("stripe:createCustomer")!.handler, env: loaded.env };
  }

  test("posts a form to /v1/customers and reports { id, email }", async () => {
    const { handler } = await setup();
    const { ctx, sent, hookCalls } = actionCtx({ status: 200, body: { id: "cus_123", object: "customer", email: "ada@example.com", name: "Ada" } });
    const out = await handler(ctx, {
      requestId: "req_1",
      email: "ada@example.com",
      name: "Ada Lovelace",
      description: "a & b = c",
      metadata: { order: "42", "tier name": "pro+plus" },
    });
    expect(out).toEqual({ ok: true });
    expect(sent).toHaveLength(1);
    expect(sent[0]!.url).toBe("https://api.stripe.com/v1/customers");
    expect(sent[0]!.method).toBe("POST");
    expect(authorized(sent[0]!.headers)).toBe(true);
    expect(sent[0]!.headers["content-type"]).toBe("application/x-www-form-urlencoded");
    expect(sent[0]!.body).toBe(
      "email=ada%40example.com&name=Ada%20Lovelace&description=a%20%26%20b%20%3D%20c&metadata[order]=42&metadata[tier%20name]=pro%2Bplus",
    );
    // The engine adds the Idempotency-Key of the step; this code must not set its own.
    expect(Object.keys(sent[0]!.headers).map((h) => h.toLowerCase())).not.toContain("idempotency-key");
    expect(hookCalls).toEqual([
      {
        name: HOOK,
        args: { requestId: "req_1", operation: "createCustomer", ok: true, result: { id: "cus_123", email: "ada@example.com" } },
      },
    ]);
    expectNoSecret(hookCalls);
  });

  test("a customer with no fields is a valid request, and a missing email is null", async () => {
    const { handler } = await setup();
    const { ctx, sent, hookCalls } = actionCtx({ status: 200, body: { id: "cus_9", email: null } });
    await handler(ctx, { requestId: "r" });
    expect(sent[0]!.body).toBe("");
    expect(hookCalls[0]!.args.result).toEqual({ id: "cus_9", email: null });
  });

  test("a metadata key cannot add nested fields to the request", async () => {
    const { handler } = await setup();
    const { ctx, sent } = actionCtx({ status: 200, body: { id: "cus_1" } });
    await handler(ctx, { requestId: "r", metadata: { "a]&email[b": "x" } });
    expect(sent[0]!.body).toBe("metadata[a%5D%26email%5Bb]=x");
  });

  test("with no hook bound the action still runs and reports nothing", async () => {
    const { handler } = await setup({});
    const { ctx, sent, hookCalls } = actionCtx({ status: 200, body: { id: "cus_1", email: null } });
    expect(await handler(ctx, { requestId: "r", email: "a@b.co" })).toEqual({ ok: true });
    expect(sent).toHaveLength(1);
    expect(hookCalls).toEqual([]);
  });

  test("a 4xx other than 429 is reported, not thrown, and carries no header or key", async () => {
    const { handler } = await setup();
    for (const status of [400, 402, 404, 409]) {
      const error = { type: "invalid_request_error", code: "email_invalid", message: "Invalid email address: nope", param: "email" };
      const { ctx, hookCalls } = actionCtx({ status, body: { error }, headers: { "request-id": "req_abc" } });
      expect(await handler(ctx, { requestId: "r", email: "nope" })).toEqual({ ok: false });
      expect(hookCalls).toEqual([
        { name: HOOK, args: { requestId: "r", operation: "createCustomer", ok: false, error: { status, ...error } } },
      ]);
      expectNoSecret(hookCalls);
    }
  });

  test("a 4xx with no Stripe error body still reports the status", async () => {
    const { handler } = await setup();
    const { ctx, hookCalls } = actionCtx({ status: 403, raw: "<html>forbidden</html>" });
    await handler(ctx, { requestId: "r" });
    expect(hookCalls[0]!.args).toEqual({
      requestId: "r",
      operation: "createCustomer",
      ok: false,
      error: { status: 403, message: "Stripe answered HTTP 403" },
    });
    const large = actionCtx({ status: 400, bodyTooLarge: true });
    await handler(large.ctx, { requestId: "r" });
    expect((large.hookCalls[0]!.args.error as { status: number }).status).toBe(400);
  });

  test("a key echoed by Stripe in a 401 never reaches the hook", async () => {
    const { handler } = await setup();
    const masked = `Invalid API Key provided: ${KEY.slice(0, 8)}****${KEY.slice(-4)}`;
    const echoed = `Invalid API Key provided: ${KEY}`;
    for (const message of [echoed, masked, `bad key ${["sk", "live", "ABCdef123"].join("_")}`]) {
      const { ctx, hookCalls } = actionCtx({ status: 401, body: { error: { type: "invalid_request_error", message } } });
      await handler(ctx, { requestId: "r" });
      const error = hookCalls[0]!.args.error as { status: number; message: string };
      expect(error.status).toBe(401);
      expect(error.message).toContain("[redacted]");
      expectNoSecret(hookCalls);
      expect(JSON.stringify(hookCalls)).not.toMatch(/sk_(test|live)_/);
    }
  });

  test("429 and 5xx throw so the job retries, and report nothing", async () => {
    const { handler } = await setup();
    for (const status of [429, 500, 502, 503]) {
      const { ctx, hookCalls } = actionCtx({ status, body: { error: { message: `echo ${KEY}` } } });
      let thrown: unknown;
      try {
        await handler(ctx, { requestId: "r" });
      } catch (err) {
        thrown = err;
      }
      expect(thrown).toBeInstanceOf(Error);
      expect((thrown as Error).message).toBe(`stripe:createCustomer: Stripe answered HTTP ${status}`);
      expect(hookCalls).toEqual([]);
    }
  });

  test("a network failure throws, with the key scrubbed from the message", async () => {
    const { handler } = await setup();
    const { ctx, hookCalls } = actionCtx({ throws: `connect ECONNREFUSED api.stripe.com (Bearer ${KEY})` });
    let thrown: unknown;
    try {
      await handler(ctx, { requestId: "r" });
    } catch (err) {
      thrown = err;
    }
    expect(thrown).toBeInstanceOf(Error);
    expect((thrown as Error).message).toContain("request failed: connect ECONNREFUSED");
    expectNoSecret((thrown as Error).message);
    expect(hookCalls).toEqual([]);
  });

  test("a 2xx that is not a Stripe object throws", async () => {
    const { handler } = await setup();
    for (const answer of [{ status: 200, raw: "not json" }, { status: 200, body: { object: "customer" } }, { status: 200, body: [] }] as Canned[]) {
      const { ctx, hookCalls } = actionCtx(answer);
      await expect(handler(ctx, { requestId: "r" })).rejects.toThrow("unexpected body");
      expect(hookCalls).toEqual([]);
    }
  });

  test("an unset or empty key is reported without a request", async () => {
    const { handler, env } = await setup();
    for (const value of [undefined, ""]) {
      env.STRIPE_SECRET_KEY = value;
      const { ctx, sent, hookCalls } = actionCtx();
      expect(await handler(ctx, { requestId: "r" })).toEqual({ ok: false });
      expect(sent).toEqual([]);
      expect(hookCalls).toEqual([
        {
          name: HOOK,
          args: {
            requestId: "r",
            operation: "createCustomer",
            ok: false,
            error: { status: 0, type: "vitral_app", code: "missing_api_key", message: "STRIPE_SECRET_KEY is not set" },
          },
        },
      ]);
    }
  });

  test("bad arguments are reported without a request", async () => {
    const { handler } = await setup();
    for (const args of [{ email: "" }, { name: "" }, { description: "" }, { metadata: { "": "x" } }, { metadata: { a: 1 } }]) {
      const { ctx, sent, hookCalls } = actionCtx();
      expect(await handler(ctx, { requestId: "r", ...args })).toEqual({ ok: false });
      expect(sent).toEqual([]);
      expect((hookCalls[0]!.args.error as { code: string }).code).toBe("invalid_args");
    }
  });

  test("if the app's hook throws, the action throws (the job retries)", async () => {
    const { handler } = await setup();
    const { ctx } = actionCtx({ status: 200, body: { id: "cus_1" } });
    ctx.runMutation = async () => {
      throw new Error("the app said no");
    };
    await expect(handler(ctx, { requestId: "r" })).rejects.toThrow("the app said no");
  });
});

describe("stripe:createCheckoutSession", () => {
  async function setup(options: Record<string, unknown> = { hooks: { onResult: HOOK } }) {
    const loaded = await load(options);
    loaded.env.STRIPE_SECRET_KEY = KEY;
    return { handler: loaded.actions.get("stripe:createCheckoutSession")!.handler };
  }

  const session = { id: "cs_test_1", object: "checkout.session", url: "https://checkout.stripe.com/c/pay/cs_test_1", mode: "payment" };

  test("maps the arguments to snake_case fields and reports { id, url, mode }", async () => {
    const { handler } = await setup();
    const { ctx, sent, hookCalls } = actionCtx({ status: 200, body: session });
    const out = await handler(ctx, {
      requestId: "req_2",
      mode: "payment",
      successUrl: "https://example.com/ok?session_id={CHECKOUT_SESSION_ID}",
      cancelUrl: "https://example.com/cancel",
      lineItems: [
        { price: "price_123", quantity: 2 },
        { price: "price_456", quantity: 1 },
      ],
      customerEmail: "ada@example.com",
      clientReferenceId: "order 42",
      metadata: { order: "42" },
    });
    expect(out).toEqual({ ok: true });
    expect(sent).toHaveLength(1);
    expect(sent[0]!.url).toBe("https://api.stripe.com/v1/checkout/sessions");
    expect(sent[0]!.method).toBe("POST");
    expect(authorized(sent[0]!.headers)).toBe(true);
    expect(sent[0]!.headers["content-type"]).toBe("application/x-www-form-urlencoded");
    expect(sent[0]!.body).toBe(
      [
        "mode=payment",
        "success_url=https%3A%2F%2Fexample.com%2Fok%3Fsession_id%3D%7BCHECKOUT_SESSION_ID%7D",
        "cancel_url=https%3A%2F%2Fexample.com%2Fcancel",
        "customer_email=ada%40example.com",
        "client_reference_id=order%2042",
        "line_items[0][price]=price_123",
        "line_items[0][quantity]=2",
        "line_items[1][price]=price_456",
        "line_items[1][quantity]=1",
        "metadata[order]=42",
      ].join("&"),
    );
    expect(Object.keys(sent[0]!.headers).map((h) => h.toLowerCase())).not.toContain("idempotency-key");
    expect(hookCalls).toEqual([
      {
        name: HOOK,
        args: { requestId: "req_2", operation: "createCheckoutSession", ok: true, result: { id: "cs_test_1", url: session.url, mode: "payment" } },
      },
    ]);
    expectNoSecret(hookCalls);
  });

  test("subscription mode, and an existing customer", async () => {
    const { handler } = await setup();
    const { ctx, sent } = actionCtx({ status: 200, body: { ...session, mode: "subscription" } });
    await handler(ctx, {
      requestId: "r",
      mode: "subscription",
      successUrl: "https://example.com/ok",
      customer: "cus_123",
      lineItems: [{ price: "price_m", quantity: 1 }],
    });
    expect(sent[0]!.body).toBe(
      "mode=subscription&success_url=https%3A%2F%2Fexample.com%2Fok&customer=cus_123&line_items[0][price]=price_m&line_items[0][quantity]=1",
    );
  });

  test("setup mode needs no line items; an unset url is null", async () => {
    const { handler } = await setup();
    const { ctx, sent, hookCalls } = actionCtx({ status: 200, body: { id: "cs_2", mode: "setup" } });
    await handler(ctx, { requestId: "r", mode: "setup", successUrl: "https://example.com/ok", customer: "cus_1" });
    expect(sent[0]!.body).toBe("mode=setup&success_url=https%3A%2F%2Fexample.com%2Fok&customer=cus_1");
    expect(hookCalls[0]!.args.result).toEqual({ id: "cs_2", url: null, mode: "setup" });
  });

  test("invariants are checked before any request", async () => {
    const { handler } = await setup();
    const ok = { requestId: "r", mode: "payment", successUrl: "https://example.com/ok", lineItems: [{ price: "price_1", quantity: 1 }] };
    const cases: [string, Record<string, unknown>][] = [
      ["lineItems is required", { lineItems: undefined }],
      ["lineItems is required", { lineItems: [] }],
      ["lineItems is required", { mode: "subscription", lineItems: undefined }],
      ["customer and customerEmail", { customer: "cus_1", customerEmail: "a@b.co" }],
      ["successUrl must not be empty", { successUrl: "" }],
      ["cancel_url must not be empty", { cancelUrl: "" }],
      ["customer must not be empty", { customer: "" }],
      ["lineItems[0].price", { lineItems: [{ price: "", quantity: 1 }] }],
      ["lineItems[0].quantity", { lineItems: [{ price: "price_1", quantity: 0 }] }],
      ["lineItems[0].quantity", { lineItems: [{ price: "price_1", quantity: 1.5 }] }],
      ["lineItems[0].quantity", { lineItems: [{ price: "price_1", quantity: -1 }] }],
      ["metadata keys", { metadata: { "": "x" } }],
    ];
    for (const [message, patch] of cases) {
      const { ctx, sent, hookCalls } = actionCtx();
      expect(await handler(ctx, { ...ok, ...patch })).toEqual({ ok: false });
      expect(sent).toEqual([]);
      const error = hookCalls[0]!.args.error as { status: number; code: string; message: string };
      expect(error.status).toBe(0);
      expect(error.code).toBe("invalid_args");
      expect(error.message).toContain(message);
    }
  });

  test("the error policy is the same: 4xx reported, 429 and 5xx thrown", async () => {
    const { handler } = await setup();
    const args = { requestId: "r", mode: "payment", successUrl: "https://example.com/ok", lineItems: [{ price: "price_x", quantity: 1 }] };
    const rejected = actionCtx({
      status: 400,
      body: { error: { type: "invalid_request_error", code: "resource_missing", message: "No such price: 'price_x'", param: "line_items[0][price]" } },
    });
    expect(await handler(rejected.ctx, args)).toEqual({ ok: false });
    expect(rejected.hookCalls[0]!.args).toEqual({
      requestId: "r",
      operation: "createCheckoutSession",
      ok: false,
      error: {
        status: 400,
        type: "invalid_request_error",
        code: "resource_missing",
        message: "No such price: 'price_x'",
        param: "line_items[0][price]",
      },
    });
    for (const status of [429, 503]) {
      const { ctx, hookCalls } = actionCtx({ status });
      await expect(handler(ctx, args)).rejects.toThrow(`stripe:createCheckoutSession: Stripe answered HTTP ${status}`);
      expect(hookCalls).toEqual([]);
    }
    const down = actionCtx({ throws: "dns error" });
    await expect(handler(down.ctx, args)).rejects.toThrow("request failed: dns error");
  });

  test("a missing key is reported without a request", async () => {
    const loaded = await load({ hooks: { onResult: HOOK } });
    const { ctx, sent, hookCalls } = actionCtx();
    await loaded.actions.get("stripe:createCheckoutSession")!.handler(ctx, {
      requestId: "r",
      mode: "setup",
      successUrl: "https://example.com/ok",
    });
    expect(sent).toEqual([]);
    expect((hookCalls[0]!.args.error as { code: string }).code).toBe("missing_api_key");
  });
});

describe("stripe:verifyWebhook", () => {
  const NOW_MS = 1_800_000_000_000;
  const NOW_SECS = NOW_MS / 1000;
  const event = { id: "evt_1", object: "event", type: "checkout.session.completed", data: { object: { id: "cs_test_1" } } };
  const payload = JSON.stringify(event, null, 2); // the exact text is what is signed

  const sign = (secret: string, t: number | string, body: string) => createHmac("sha256", secret).update(`${t}.${body}`, "utf8").digest("hex");

  async function setup(secret: string | null = WEBHOOK_SECRET) {
    const loaded = await load();
    loaded.env.STRIPE_WEBHOOK_SECRET = secret ?? undefined;
    const handler = loaded.mutations.get("stripe:verifyWebhook")!.handler;
    const ctx = { crypto: nodeCrypto(), now: () => NOW_MS };
    return { verify: (args: Record<string, unknown>) => handler(ctx, args), env: loaded.env };
  }

  test("accepts a valid signature and returns the parsed event", async () => {
    const { verify } = await setup();
    const header = `t=${NOW_SECS},v1=${sign(WEBHOOK_SECRET, NOW_SECS, payload)}`;
    expect(await verify({ payload, signature: header })).toEqual({ ok: true, event });
  });

  test("ignores other schemes, tolerates spaces, and accepts any matching v1", async () => {
    const { verify } = await setup();
    const good = sign(WEBHOOK_SECRET, NOW_SECS, payload);
    const other = sign("some other secret", NOW_SECS, payload);
    for (const header of [
      `t=${NOW_SECS},v1=${good},v0=${"0".repeat(64)}`,
      `t=${NOW_SECS}, v1=${other}, v1=${good}`,
      `v0=abc,v1=${good},t=${NOW_SECS}`,
    ]) {
      expect(await verify({ payload, signature: header })).toEqual({ ok: true, event });
    }
    // A v0 that would match does not count: only v1 is a signature this code accepts.
    expect(await verify({ payload, signature: `t=${NOW_SECS},v0=${good}` })).toMatchObject({ ok: false, error: { code: "bad_header" } });
  });

  test("rejects a wrong secret, a tampered body and a changed timestamp", async () => {
    const { verify } = await setup();
    const header = `t=${NOW_SECS},v1=${sign(WEBHOOK_SECRET, NOW_SECS, payload)}`;
    const wrong = `t=${NOW_SECS},v1=${sign("whsec_other", NOW_SECS, payload)}`;
    expect(await verify({ payload, signature: wrong })).toEqual({
      ok: false,
      error: { code: "no_match", message: "the signature does not match the payload" },
    });
    expect(await verify({ payload: `${payload} `, signature: header })).toMatchObject({ ok: false, error: { code: "no_match" } });
    expect(await verify({ payload: payload.replace("evt_1", "evt_2"), signature: header })).toMatchObject({ ok: false, error: { code: "no_match" } });
    const moved = `t=${NOW_SECS + 1},v1=${sign(WEBHOOK_SECRET, NOW_SECS, payload)}`;
    expect(await verify({ payload, signature: moved })).toMatchObject({ ok: false, error: { code: "no_match" } });
    // Same text, different bytes: a re-serialised body does not verify.
    expect(await verify({ payload: JSON.stringify(event), signature: header })).toMatchObject({ ok: false, error: { code: "no_match" } });
  });

  test("rejects an old or a future timestamp, with the default and a given tolerance", async () => {
    const { verify } = await setup();
    const at = (t: number) => `t=${t},v1=${sign(WEBHOOK_SECRET, t, payload)}`;
    expect(await verify({ payload, signature: at(NOW_SECS - 300) })).toMatchObject({ ok: true });
    expect(await verify({ payload, signature: at(NOW_SECS + 300) })).toMatchObject({ ok: true });
    expect(await verify({ payload, signature: at(NOW_SECS - 301) })).toEqual({
      ok: false,
      error: { code: "outside_tolerance", message: "the signature timestamp is outside the tolerance" },
    });
    expect(await verify({ payload, signature: at(NOW_SECS + 301) })).toMatchObject({ ok: false, error: { code: "outside_tolerance" } });
    expect(await verify({ payload, signature: at(NOW_SECS - 3600), toleranceSecs: 3600 })).toMatchObject({ ok: true });
    expect(await verify({ payload, signature: at(NOW_SECS - 61), toleranceSecs: 60 })).toMatchObject({ ok: false, error: { code: "outside_tolerance" } });
    // A tolerance cannot switch the check off.
    expect(await verify({ payload, signature: at(NOW_SECS - 10), toleranceSecs: 0 })).toMatchObject({ ok: false, error: { code: "outside_tolerance" } });
    expect(await verify({ payload, signature: at(NOW_SECS), toleranceSecs: -1 })).toMatchObject({ ok: false, error: { code: "bad_args" } });
    expect(await verify({ payload, signature: at(NOW_SECS), toleranceSecs: Number.NaN })).toMatchObject({ ok: false, error: { code: "bad_args" } });
  });

  test("rejects a header with missing or malformed parts", async () => {
    const { verify } = await setup();
    const good = sign(WEBHOOK_SECRET, NOW_SECS, payload);
    for (const header of [
      "",
      "garbage",
      `v1=${good}`,
      `t=${NOW_SECS}`,
      `t=${NOW_SECS},v1=`,
      `t=,v1=${good}`,
      `t=abc,v1=${good}`,
      `t=-5,v1=${good}`,
      `t=1.5,v1=${good}`,
      `t=${"9".repeat(40)},v1=${good}`,
    ]) {
      expect(await verify({ payload, signature: header })).toEqual({
        ok: false,
        error: { code: "bad_header", message: "the signature header has no timestamp (t=) or no v1 signature" },
      });
    }
  });

  test("an unset or empty STRIPE_WEBHOOK_SECRET is an error, never a pass", async () => {
    for (const value of [null, ""]) {
      const { verify } = await setup(value);
      // What an attacker could sign without knowing the secret: HMAC with an empty key.
      const forged = `t=${NOW_SECS},v1=${sign("", NOW_SECS, payload)}`;
      expect(await verify({ payload, signature: forged })).toEqual({
        ok: false,
        error: { code: "missing_secret", message: "STRIPE_WEBHOOK_SECRET is not set" },
      });
    }
  });

  test("a valid signature on a body that is not a JSON object is refused", async () => {
    const { verify } = await setup();
    for (const body of ["not json", "[1,2]", "null", "42"]) {
      const header = `t=${NOW_SECS},v1=${sign(WEBHOOK_SECRET, NOW_SECS, body)}`;
      expect(await verify({ payload: body, signature: header })).toMatchObject({ ok: false, error: { code: "bad_payload" } });
    }
  });

  test("the secret is in no result", async () => {
    const { verify } = await setup();
    const results = [
      await verify({ payload, signature: `t=${NOW_SECS},v1=${sign(WEBHOOK_SECRET, NOW_SECS, payload)}` }),
      await verify({ payload, signature: `t=${NOW_SECS},v1=${sign("x", NOW_SECS, payload)}` }),
      await verify({ payload, signature: "garbage" }),
    ];
    expectNoSecret(results);
  });
});

describe("the last attempt of a job", () => {
  async function setup(options: Record<string, unknown> = { hooks: { onResult: HOOK } }) {
    const loaded = await load(options);
    loaded.env.STRIPE_SECRET_KEY = KEY;
    return {
      customer: loaded.actions.get("stripe:createCustomer")!.handler,
      checkout: loaded.actions.get("stripe:createCheckoutSession")!.handler,
    };
  }
  const checkoutArgs = { requestId: "r", mode: "payment", successUrl: "https://example.com/ok", lineItems: [{ price: "price_1", quantity: 1 }] };

  test("LAST_ATTEMPT is the engine's JOB_FAIL_AT minus one (an engine change breaks this test, not users)", () => {
    const limits = readFileSync(fileURLToPath(new URL("../../../src/limits.rs", import.meta.url)), "utf8");
    const failAt = limits.match(/^pub const JOB_FAIL_AT: i32 = (\d+);/m);
    expect(failAt).not.toBeNull();
    expect(Number(failAt![1])).toBe(4);
    expect(LAST_ATTEMPT).toBe(3);
    expect(LAST_ATTEMPT).toBe(Number(failAt![1]) - 1);
  });

  test("before the last attempt a transient failure still throws, hook or not", async () => {
    const { customer } = await setup();
    for (const attempt of [0, 1, 2]) {
      for (const answer of [{ status: 503 }, { status: 429 }, { throws: "connection reset" }] as Canned[]) {
        const { ctx, hookCalls } = actionCtx(answer);
        ctx.attempt = attempt;
        await expect(customer(ctx, { requestId: "r" })).rejects.toThrow("stripe:createCustomer: ");
        expect(hookCalls).toEqual([]);
      }
    }
  });

  test("on the last attempt a 429 or 5xx is reported as retries_exhausted and the action returns", async () => {
    const { customer, checkout } = await setup();
    for (const status of [429, 500, 502, 503]) {
      const a = actionCtx({ status, body: { error: { message: `echo ${KEY}` } } });
      a.ctx.attempt = LAST_ATTEMPT;
      expect(await customer(a.ctx, { requestId: "r1" })).toEqual({ ok: false });
      expect(a.hookCalls).toEqual([
        {
          name: HOOK,
          args: {
            requestId: "r1",
            operation: "createCustomer",
            ok: false,
            error: { status, type: "vitral_app", code: "retries_exhausted", message: `Stripe answered HTTP ${status}` },
          },
        },
      ]);
      expectNoSecret(a.hookCalls);

      const b = actionCtx({ status });
      b.ctx.attempt = LAST_ATTEMPT;
      expect(await checkout(b.ctx, checkoutArgs)).toEqual({ ok: false });
      expect(b.hookCalls[0]!.args).toMatchObject({ operation: "createCheckoutSession", ok: false, error: { status, code: "retries_exhausted" } });
    }
  });

  test("on the last attempt a network error has status 0 and a scrubbed message", async () => {
    const { customer } = await setup();
    const { ctx, hookCalls } = actionCtx({ throws: `connect ECONNREFUSED (Bearer ${KEY})` });
    ctx.attempt = LAST_ATTEMPT;
    expect(await customer(ctx, { requestId: "r" })).toEqual({ ok: false });
    const error = hookCalls[0]!.args.error as { status: number; code: string; message: string };
    expect(error.status).toBe(0);
    expect(error.code).toBe("retries_exhausted");
    expect(error.message).toContain("request failed: connect ECONNREFUSED");
    expectNoSecret(hookCalls);
  });

  test("on the last attempt a 2xx with an unexpected body is reported with its status", async () => {
    const { customer } = await setup();
    const { ctx, hookCalls } = actionCtx({ status: 200, raw: "not json" });
    ctx.attempt = LAST_ATTEMPT;
    await customer(ctx, { requestId: "r" });
    expect(hookCalls[0]!.args.error).toEqual({
      status: 200,
      type: "vitral_app",
      code: "retries_exhausted",
      message: "Stripe answered HTTP 200 with an unexpected body",
    });
  });

  test("with no hook bound the last attempt throws too, so the job ends failed", async () => {
    const { customer, checkout } = await setup({});
    for (const answer of [{ status: 503 }, { status: 429 }, { throws: "dns error" }] as Canned[]) {
      const a = actionCtx(answer);
      a.ctx.attempt = LAST_ATTEMPT;
      await expect(customer(a.ctx, { requestId: "r" })).rejects.toThrow("stripe:createCustomer: ");
      expect(a.hookCalls).toEqual([]);
      const b = actionCtx(answer);
      b.ctx.attempt = LAST_ATTEMPT;
      await expect(checkout(b.ctx, checkoutArgs)).rejects.toThrow("stripe:createCheckoutSession: ");
    }
  });

  test("a 4xx, a success and a bad argument are reported as usual on the last attempt", async () => {
    const { customer } = await setup();
    const rejected = actionCtx({ status: 400, body: { error: { type: "invalid_request_error", code: "email_invalid", message: "bad" } } });
    rejected.ctx.attempt = LAST_ATTEMPT;
    await customer(rejected.ctx, { requestId: "r" });
    expect(rejected.hookCalls[0]!.args.error).toEqual({ status: 400, type: "invalid_request_error", code: "email_invalid", message: "bad" });
    const fine = actionCtx({ status: 200, body: { id: "cus_1", email: null } });
    fine.ctx.attempt = LAST_ATTEMPT;
    expect(await customer(fine.ctx, { requestId: "r" })).toEqual({ ok: true });
    expect(fine.hookCalls[0]!.args.ok).toBe(true);
  });
});
