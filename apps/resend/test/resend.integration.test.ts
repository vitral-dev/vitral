// @vitral-dev/resend installed for real: the package's files are copied into a temporary project's
// node_modules (what an install does), `vitral.config.ts` lists `resend({ hooks })`, and the CLI's
// own `vitral deploy` (cli/src) bundles it and pushes it to an engine started in push mode, with a
// project scene that binds `onResult`. It checks what the engine reports (the install, functions, the
// load-time hook check) and never sends an email: no function here schedules or calls the action,
// and the key is an obvious fake. Needs Postgres (VITRAL_TEST_PG, see client/auth/test/server.ts)
// and the engine binary (target/debug/vitral, see client/test/spawn-engine.ts), like the members
// package's integration test.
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
const ADMIN_TOKEN = "admin-token-for-resend-app-tests-0123";
// An obvious fake, built at run time. The app never uses it: nothing here calls the action.
const FAKE_KEY = ["re", "fake", "for", "integration", "tests"].join("_");
const PACKAGE_DIR = fileURLToPath(new URL("..", import.meta.url));
const DEFINE = fileURLToPath(new URL("../../../cli/src/define.ts", import.meta.url));

const RESULT_ARGS = `    requestId: v.string(),
    operation: v.string(),
    ok: v.boolean(),
    result: v.optional(v.any()),
    error: v.optional(v.any()),`;

// The app: one function that fits the hook, and the ways to bind it wrongly.
const APP_SCENE = `query("appPing", {
  access: { public: "integration test fixture, open on purpose" },
  args: {},
  handler: async () => "ok",
});

internalMutation("mail:onResult", {
  args: {
${RESULT_ARGS}
  },
  handler: async () => null,
});

// ok is a string: the Resend app sends a boolean.
internalMutation("mail:onResultWrongType", {
  args: {
    requestId: v.string(),
    operation: v.string(),
    ok: v.string(),
    result: v.optional(v.any()),
    error: v.optional(v.any()),
  },
  handler: async () => null,
});

// result is required: the Resend app may leave it out (an error has no result).
internalMutation("mail:onResultRequiresResult", {
  args: {
    requestId: v.string(),
    operation: v.string(),
    ok: v.boolean(),
    result: v.any(),
    error: v.optional(v.any()),
  },
  handler: async () => null,
});

// A public mutation: not the internalMutation the hook needs.
mutation("mail:onResultPublic", {
  access: { public: "integration test fixture, open on purpose" },
  args: {
${RESULT_ARGS}
  },
  handler: async () => null,
});
`;

function configWith(call: string): string {
  return `import { defineProject } from "@vitral-dev/cli/config";
import resend from "@vitral-dev/resend/component";
export default defineProject({ components: [${call}] });
`;
}
const bind = (name: string): string => configWith(`resend({ hooks: { onResult: ${JSON.stringify(name)} } })`);
const BOUND_CONFIG = bind("mail:onResult");
const UNBOUND_CONFIG = configWith("resend()");

function write(root: string, files: Record<string, string>): void {
  for (const [path, text] of Object.entries(files)) {
    const full = join(root, path);
    mkdirSync(dirname(full), { recursive: true });
    writeFileSync(full, text);
  }
}

/**
 * A project with `@vitral-dev/resend` installed from this directory (the files its package.json
 * lists, as a tarball would carry) and `@vitral-dev/cli/config` resolvable from it.
 */
function makeProject(): string {
  const root = mkdtempSync(join(tmpdir(), "vitral-resend-app-"));
  write(root, { "scenes/app.ts": APP_SCENE, "vitral.config.ts": BOUND_CONFIG });
  const installed = join(root, "node_modules/@vitral-dev/resend");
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
function request(method: "GET" | "POST", url: string, token: string, body?: unknown): Promise<Answer> {
  const text = body === undefined ? "" : JSON.stringify(body);
  const headers: Record<string, string> = { authorization: `Bearer ${token}`, accept: "application/json" };
  if (body !== undefined) {
    headers["content-type"] = "application/json";
    headers["content-length"] = String(Buffer.byteLength(text));
  }
  return new Promise((resolveDone, reject) => {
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
    req.end(text);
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
    dbPrefix: "vitral_resend_app_",
    env: {
      VITRAL_SCENES_SOURCE: "push",
      VITRAL_ADMIN_TOKEN: ADMIN_TOKEN,
      // The engine's own environment, as `process.env.RESEND_API_KEY` in scene code.
      VITRAL_ENV_RESEND_API_KEY: FAKE_KEY,
      // auth.config.json and limits.json come from here in push mode: none.
      SCENES_DIR: join(root, "scenes"),
    },
  });
}, 180_000);

afterAll(async () => {
  await server?.stop();
  if (root) rmSync(root, { recursive: true, force: true });
}, 30_000);

async function components(): Promise<Record<string, unknown>[]> {
  const answer = await request("GET", `${server.httpUrl}/admin/components`, ADMIN_TOKEN);
  expect(answer.status).toBe(200);
  return answer.body.components as Record<string, unknown>[];
}

/** Deploys with `vitral.config.ts` set to `config`, then puts the bound config back. */
async function deployWith(config: string): Promise<{ code: number; out: string; err: string }> {
  writeFileSync(join(root, "vitral.config.ts"), config);
  try {
    return await deploy(root, server.httpUrl);
  } finally {
    writeFileSync(join(root, "vitral.config.ts"), BOUND_CONFIG);
  }
}

describe("@vitral-dev/resend as an app", () => {
  test("vitral deploy installs it with onResult bound, and the engine lists it", async () => {
    const result = await deploy(root, server.httpUrl);
    if (result.code !== 0) throw new Error(`vitral deploy failed:\n${result.err}`);
    // The one function is internal: nothing public is added.
    expect(result.out).toContain("component resend@0.0.0 (library, @vitral-dev/resend): no public functions");

    const list = await components();
    expect(list.map((c) => c.name)).toEqual(["resend"]);
    expect(list[0]).toMatchObject({
      package: "@vitral-dev/resend",
      version: "0.0.0",
      mode: "library",
      schemaVersion: 1,
      engineRequires: ["components-v1"],
      options: { hooks: { onResult: "mail:onResult" } },
      tables: {},
    });
    expect(list[0]!.env).toEqual([{ name: "RESEND_API_KEY", required: false, secret: true, set: true }]);
    expect(list[0]!.hooks).toEqual([
      {
        name: "onResult",
        kind: "internalMutation",
        optional: true,
        args: { requestId: "string", operation: "string", ok: "boolean", result: "any?", error: "any?" },
        target: "mail:onResult",
      },
    ]);
    // The value of the key is never listed.
    expect(JSON.stringify(list).includes(FAKE_KEY)).toBe(false);
  }, 60_000);

  test("/admin/functions lists resend:sendEmail as an internal action of the resend unit", async () => {
    const functions = await request("GET", `${server.httpUrl}/admin/functions`, ADMIN_TOKEN);
    expect(functions.status).toBe(200);
    const byName = new Map((functions.body.functions as { name: string; unit: string }[]).map((f) => [f.name, f]));
    expect(byName.get("resend:sendEmail")).toMatchObject({ unit: "resend", kind: "action", visibility: "internal", access: null });
    expect(byName.get("mail:onResult")).toMatchObject({ unit: "app", kind: "mutation", visibility: "internal" });
    expect(byName.get("appPing")?.unit).toBe("app");
    const own = [...byName.values()].filter((f) => f.unit === "resend").map((f) => f.name);
    expect(own).toEqual(["resend:sendEmail"]);
  }, 60_000);

  test("the action cannot be called from a client", async () => {
    // A server key is enough to reach the call path; the function is internal, so it is refused.
    const created = await request("POST", `${server.httpUrl}/admin/keys`, ADMIN_TOKEN, { name: "resend-app-test" });
    expect(created.status).toBe(201);
    const key = created.body.key as string;
    const called = await request("POST", `${server.httpUrl}/api/action`, key, { path: "resend:sendEmail", args: {}, format: "json" });
    // An internal function does not exist for a client.
    expect(called.status).toBe(404);
    const mutation = await request("POST", `${server.httpUrl}/api/mutation`, key, { path: "resend:sendEmail", args: {}, format: "json" });
    expect(mutation.status).not.toBe(200);
  }, 60_000);

  test("without a binding it deploys too: the hook is optional", async () => {
    const result = await deployWith(UNBOUND_CONFIG);
    if (result.code !== 0) throw new Error(`vitral deploy failed:\n${result.err}`);
    const list = await components();
    expect(list[0]!.hooks).toEqual([expect.objectContaining({ name: "onResult", target: null })]);
    // Put the bound install back for the next tests.
    const again = await deploy(root, server.httpUrl);
    expect(again.code).toBe(0);
    expect((await components())[0]!.options).toEqual({ hooks: { onResult: "mail:onResult" } });
  }, 60_000);

  test("a bound function whose validator rejects what the hook sends is refused, and nothing changes", async () => {
    const result = await deployWith(bind("mail:onResultWrongType"));
    expect(result.code).toBe(1);
    expect(result.err).toContain("component_load_error");
    expect(result.err).toContain('unit "resend": hook "onResult" is bound to "mail:onResultWrongType", whose args do not accept what the hook sends');
    expect(result.err).toContain('its validator for "ok" does not accept every boolean');
    expect((await components())[0]!.options).toEqual({ hooks: { onResult: "mail:onResult" } });
  }, 60_000);

  test("a bound function that requires result is refused: an error has no result", async () => {
    const result = await deployWith(bind("mail:onResultRequiresResult"));
    expect(result.code).toBe(1);
    expect(result.err).toContain("component_load_error");
    expect(result.err).toContain('"result" may be absent or null');
    expect(result.err).toContain("declare it with v.optional");
  }, 60_000);

  test("a public mutation is not an internalMutation, so it cannot be bound", async () => {
    const result = await deployWith(bind("mail:onResultPublic"));
    expect(result.code).toBe(1);
    expect(result.err).toContain("component_load_error");
    expect(result.err).toContain('is bound to "mail:onResultPublic", which is declared as mutation; the hook needs an internalMutation');
  }, 60_000);

  test("a function the app does not declare, or one inside the app's own namespace, is refused", async () => {
    const missing = await deployWith(bind("mail:nope"));
    expect(missing.code).toBe(1);
    expect(missing.err).toContain('is bound to "mail:nope", which the app does not declare');
    const own = await deployWith(bind("resend:sendEmail"));
    expect(own.code).toBe(1);
    expect(own.err).toContain('is bound to "resend:sendEmail", which is inside its own namespace');
    expect((await components())[0]!.options).toEqual({ hooks: { onResult: "mail:onResult" } });
  }, 60_000);

  test("the CLI refuses an option the Resend app does not take, before anything is sent", async () => {
    const result = await deployWith(configWith('resend({ apiKey: "never" } as never)'));
    expect(result.code).not.toBe(0);
    expect(result.err + result.out).toContain("apiKey");
  }, 60_000);
});
