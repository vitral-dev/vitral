// The Stripe app (@vitral-dev/stripe) installed for real: the package's files are copied into a temporary project's
// node_modules (what an install does), `vitral.config.ts` lists `stripe({ hooks })`, and the CLI's
// own `vitral deploy` (cli/src) bundles it and pushes it to an engine started in push mode. The project
// binds the `onResult` hook to its own internalMutation; the engine checks that binding at load.
// No call to Stripe is made: no action is scheduled, and the key in the engine's environment is a
// fake. Needs Postgres (VITRAL_TEST_PG, see client/auth/test/server.ts) and the engine binary
// (target/debug/vitral, see client/test/spawn-engine.ts), like the client's integration tests.
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { cpSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import http from "node:http";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { main } from "../../../cli/src/cli.ts";
import { capture } from "../../../cli/test/helpers.ts";
import { startServer, type TestServer } from "../../../client/auth/test/server.ts";

// A dummy token for this test's own engine. Not a secret.
const ADMIN_TOKEN = "admin-token-for-stripe-app-tests-0123";
// Obvious fakes for the engine's environment, assembled at run time. Neither works against Stripe.
const FAKE_KEY = ["sk", "test", "fake", "for", "integration", "tests"].join("_");
const FAKE_WEBHOOK_SECRET = ["whsec", "fake", "for", "integration", "tests"].join("_");
const PACKAGE_DIR = fileURLToPath(new URL("..", import.meta.url));
const DEFINE = fileURLToPath(new URL("../../../cli/src/define.ts", import.meta.url));
const FUNCTIONS = ["stripe:createCustomer", "stripe:createCheckoutSession", "stripe:verifyWebhook"];

/** The project's hook function. Its args are what the manifest's `onResult` declares the Stripe app sends. */
function appScene(hook: string): string {
  return `query("appPing", {
  access: { public: "integration test fixture, open on purpose" },
  args: {},
  handler: async () => "ok",
});

${hook}
`;
}

const GOOD_HOOK = `internalMutation("billing:onStripeResult", {
  args: {
    requestId: v.string(),
    operation: v.string(),
    ok: v.boolean(),
    result: v.optional(v.any()),
    error: v.optional(v.any()),
  },
  handler: async () => null,
});`;

// requestId is a number: it does not accept every string the Stripe app sends.
const WRONG_TYPE_HOOK = `internalMutation("billing:onStripeResult", {
  args: {
    requestId: v.number(),
    operation: v.string(),
    ok: v.boolean(),
    result: v.optional(v.any()),
    error: v.optional(v.any()),
  },
  handler: async () => null,
});`;

// The right arguments, but a public mutation: the hook needs an internalMutation.
const WRONG_KIND_HOOK = `mutation("billing:onStripeResult", {
  access: { public: "integration test fixture, open on purpose" },
  args: {
    requestId: v.string(),
    operation: v.string(),
    ok: v.boolean(),
    result: v.optional(v.any()),
    error: v.optional(v.any()),
  },
  handler: async () => null,
});`;

const CONFIG_BOUND = `import { defineProject } from "@vitral-dev/cli/config";
import stripe from "@vitral-dev/stripe/component";
export default defineProject({ components: [stripe({ hooks: { onResult: "billing:onStripeResult" } })] });
`;

const CONFIG_UNBOUND = `import { defineProject } from "@vitral-dev/cli/config";
import stripe from "@vitral-dev/stripe/component";
export default defineProject({ components: [stripe()] });
`;

function write(root: string, files: Record<string, string>): void {
  for (const [path, text] of Object.entries(files)) {
    const full = join(root, path);
    mkdirSync(dirname(full), { recursive: true });
    writeFileSync(full, text);
  }
}

/**
 * A project with `@vitral-dev/stripe` installed from this directory (the files its package.json
 * lists, as a tarball would carry) and `@vitral-dev/cli/config` resolvable from it.
 */
function makeProject(): string {
  const root = mkdtempSync(join(tmpdir(), "vitral-stripe-app-"));
  write(root, { "scenes/app.ts": appScene(GOOD_HOOK), "vitral.config.ts": CONFIG_BOUND });
  const installed = join(root, "node_modules/@vitral-dev/stripe");
  mkdirSync(installed, { recursive: true });
  const pkg = JSON.parse(readFileSync(join(PACKAGE_DIR, "package.json"), "utf8")) as { files: string[] };
  for (const file of [...pkg.files, "package.json"]) cpSync(join(PACKAGE_DIR, file), join(installed, file), { recursive: true });
  write(root, {
    "node_modules/@vitral-dev/cli/package.json": JSON.stringify({
      name: "@vitral-dev/cli",
      type: "module",
      exports: { "./config": "./config.ts" },
    }),
    "node_modules/@vitral-dev/cli/config.ts": `export * from ${JSON.stringify(DEFINE)};\n`,
  });
  return root;
}

interface Answer {
  status: number;
  body: Record<string, unknown>;
}

/** One request with node:http: only a bearer and JSON, nothing a browser would add. */
function request(method: "GET", url: string, token: string): Promise<Answer> {
  return new Promise((resolveDone, reject) => {
    const headers = { authorization: `Bearer ${token}`, accept: "application/json" };
    const req = http.request(url, { method, headers }, (res) => {
      const chunks: Buffer[] = [];
      res.on("data", (chunk: Buffer) => chunks.push(chunk));
      res.on("error", reject);
      res.on("end", () => {
        const raw = Buffer.concat(chunks).toString("utf8");
        let parsed: Record<string, unknown> = {};
        try {
          parsed = raw === "" ? {} : (JSON.parse(raw) as Record<string, unknown>);
        } catch {
          parsed = { raw };
        }
        resolveDone({ status: res.statusCode ?? 0, body: parsed });
      });
    });
    req.on("error", reject);
    req.end();
  });
}

async function deploy(root: string, url: string): Promise<{ code: number; out: string; err: string }> {
  const stdout = capture();
  const stderr = capture();
  const code = await main(["deploy", "--url", url], { stdout, stderr, env: { VITRAL_ADMIN_TOKEN: ADMIN_TOKEN }, cwd: root });
  return { code, out: stdout.text(), err: stderr.text() };
}

let server: TestServer;
let root: string;

beforeAll(async () => {
  root = makeProject();
  server = await startServer({
    dbPrefix: "vitral_stripe_app_",
    env: {
      VITRAL_SCENES_SOURCE: "push",
      VITRAL_ADMIN_TOKEN: ADMIN_TOKEN,
      // auth.config.json and limits.json come from here in push mode: none.
      SCENES_DIR: join(root, "scenes"),
      // process.env.STRIPE_SECRET_KEY / STRIPE_WEBHOOK_SECRET of the Stripe app's code.
      VITRAL_ENV_STRIPE_SECRET_KEY: FAKE_KEY,
      VITRAL_ENV_STRIPE_WEBHOOK_SECRET: FAKE_WEBHOOK_SECRET,
    },
  });
}, 180_000);

afterAll(async () => {
  await server?.stop();
  if (root) rmSync(root, { recursive: true, force: true });
}, 30_000);

async function components(): Promise<Record<string, any>[]> {
  const answer = await request("GET", `${server.httpUrl}/admin/components`, ADMIN_TOKEN);
  expect(answer.status).toBe(200);
  return answer.body.components as Record<string, any>[];
}

describe("the Stripe app (@vitral-dev/stripe) installed through vitral.config.ts", () => {
  test("vitral deploy installs it as the stripe unit, with its hook bound to the project's mutation", async () => {
    const result = await deploy(root, server.httpUrl);
    if (result.code !== 0) throw new Error(`vitral deploy failed:\n${result.err}`);
    // Every function of the Stripe app is internal: a client can call none of them.
    expect(result.out).toContain("component stripe@0.0.0 (library, @vitral-dev/stripe): no public functions");

    const list = await components();
    expect(list.map((c) => c.name)).toEqual(["stripe"]);
    expect(list[0]).toMatchObject({
      package: "@vitral-dev/stripe",
      version: "0.0.0",
      mode: "library",
      schemaVersion: 1,
      engineRequires: ["components-v1"],
      options: { hooks: { onResult: "billing:onStripeResult" } },
    });
    expect(list[0]!.hooks).toEqual([
      {
        name: "onResult",
        kind: "internalMutation",
        optional: true,
        args: { requestId: "string", operation: "string", ok: "boolean", result: "any?", error: "any?" },
        target: "billing:onStripeResult",
      },
    ]);
    // Both variables are declared secret, neither is required, and the engine sees them set.
    const env = list[0]!.env as { name: string; required?: boolean; secret?: boolean; set: boolean }[];
    expect(env.map((e) => [e.name, e.required === true, e.secret, e.set])).toEqual([
      ["STRIPE_SECRET_KEY", false, true, true],
      ["STRIPE_WEBHOOK_SECRET", false, true, true],
    ]);
    // The key is an environment variable, never an option: it is nowhere in what the engine lists.
    expect(JSON.stringify(list)).not.toContain(FAKE_KEY);
    expect(JSON.stringify(list)).not.toContain(FAKE_WEBHOOK_SECRET);

    const functions = await request("GET", `${server.httpUrl}/admin/functions`, ADMIN_TOKEN);
    expect(functions.status).toBe(200);
    const byName = new Map((functions.body.functions as { name: string; unit: string }[]).map((f) => [f.name, f]));
    expect(byName.get("stripe:createCustomer")).toMatchObject({ unit: "stripe", kind: "action", visibility: "internal" });
    expect(byName.get("stripe:createCheckoutSession")).toMatchObject({ unit: "stripe", kind: "action", visibility: "internal" });
    expect(byName.get("stripe:verifyWebhook")).toMatchObject({ unit: "stripe", kind: "mutation", visibility: "internal" });
    expect(byName.get("billing:onStripeResult")).toMatchObject({ unit: "app", kind: "mutation", visibility: "internal" });
    expect(byName.get("appPing")?.unit).toBe("app");
    for (const name of FUNCTIONS) expect(byName.get(name)?.unit).toBe("stripe");
    // No table, route or cron of its own.
    expect((functions.body.tables as string[]).filter((t) => t.startsWith("stripe"))).toEqual([]);
    expect([...byName.values()].filter((f) => f.unit === "stripe" && f.visibility === "http")).toEqual([]);
    expect([...byName.values()].filter((f) => f.unit === "stripe")).toHaveLength(FUNCTIONS.length);
  }, 60_000);

  test("a hook bound to a function with the wrong argument types is refused, and nothing changes", async () => {
    write(root, { "scenes/app.ts": appScene(WRONG_TYPE_HOOK) });
    try {
      const result = await deploy(root, server.httpUrl);
      expect(result.code).toBe(1);
      expect(result.err).toContain("component_load_error");
      expect(result.err).toContain('unit "stripe": hook "onResult" is bound to "billing:onStripeResult", whose args do not accept what the hook sends');
      expect(result.err).toContain('its validator for "requestId" does not accept every string');
    } finally {
      write(root, { "scenes/app.ts": appScene(GOOD_HOOK) });
    }
    const list = await components();
    expect(list.map((c) => c.name)).toEqual(["stripe"]);
    expect(list[0]!.options).toEqual({ hooks: { onResult: "billing:onStripeResult" } });
  }, 60_000);

  test("a hook bound to a function of the wrong kind is refused", async () => {
    write(root, { "scenes/app.ts": appScene(WRONG_KIND_HOOK) });
    try {
      const result = await deploy(root, server.httpUrl);
      expect(result.code).toBe(1);
      expect(result.err).toContain("component_load_error");
      expect(result.err).toContain('is bound to "billing:onStripeResult", which is declared as mutation; the hook needs an internalMutation');
    } finally {
      write(root, { "scenes/app.ts": appScene(GOOD_HOOK) });
    }
  }, 60_000);

  test("a hook bound to a function the project does not declare is refused", async () => {
    write(root, {
      "vitral.config.ts": CONFIG_BOUND.replace("billing:onStripeResult", "billing:missing"),
    });
    try {
      const result = await deploy(root, server.httpUrl);
      expect(result.code).toBe(1);
      expect(result.err).toContain('is bound to "billing:missing", which the app does not declare');
    } finally {
      write(root, { "vitral.config.ts": CONFIG_BOUND });
    }
  }, 60_000);

  test("installed without the hook it deploys: the hook is optional", async () => {
    write(root, { "vitral.config.ts": CONFIG_UNBOUND });
    try {
      const result = await deploy(root, server.httpUrl);
      if (result.code !== 0) throw new Error(`vitral deploy failed:\n${result.err}`);
      const list = await components();
      expect(list.map((c) => c.name)).toEqual(["stripe"]);
      expect(list[0]!.options).toBeNull();
      expect((list[0]!.hooks as { target: unknown }[]).map((h) => h.target)).toEqual([null]);
    } finally {
      write(root, { "vitral.config.ts": CONFIG_BOUND });
    }
  }, 60_000);

  test("the project cannot declare anything in the stripe namespace", async () => {
    write(root, {
      "scenes/app.ts": appScene(GOOD_HOOK) + `\ninternalAction("stripe:refund", { args: {}, handler: async () => null });\n`,
    });
    try {
      const result = await deploy(root, server.httpUrl);
      expect(result.code).toBe(1);
      expect(result.err).toContain("component_load_error");
      expect(result.err).toContain("refund");
    } finally {
      write(root, { "scenes/app.ts": appScene(GOOD_HOOK) });
    }
  }, 60_000);
});
