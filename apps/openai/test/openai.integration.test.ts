// The OpenAI app (@vitral-dev/openai) installed for real: the package's files are copied into a
// temporary project's node_modules (what an install does), `vitral.config.ts` lists `openai({ hooks })`,
// and the CLI's own `vitral deploy` (cli/src) bundles it and pushes it to an engine started in push
// mode, with a fake OPENAI_API_KEY in the engine's environment. What it checks is the load: the
// app's unit, its manifest (env, hook), the engine's check of the function the hook is bound to, and
// the README's example app. It never schedules an action, so nothing here reaches api.openai.com.
// Needs Postgres (VITRAL_TEST_PG, see client/auth/test/server.ts) and the engine binary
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

// Dummy values for this test's own engine. Not secrets: the key is made up and never sent anywhere.
const ADMIN_TOKEN = "admin-token-for-openai-app-tests-0123";
const FAKE_KEY = ["sk", "fake", "for", "integration", "tests"].join("-");
const PACKAGE_DIR = fileURLToPath(new URL("..", import.meta.url));
const DEFINE = fileURLToPath(new URL("../../../cli/src/define.ts", import.meta.url));
const EXAMPLE_APP = readFileSync(join(PACKAGE_DIR, "test/example.app.ts"), "utf8");

const PING = `query("appPing", {
  access: { public: "integration test fixture, open on purpose" },
  args: {},
  handler: async () => "ok",
});
`;

/** The function the hook is bound to, with validators that accept every call the app makes. */
const HOOK_FUNCTION = `internalMutation("ai:onResult", {
  args: {
    requestId: v.string(),
    operation: v.string(),
    ok: v.boolean(),
    result: v.optional(v.any()),
    error: v.optional(v.any()),
  },
  handler: async () => null,
});
`;

const APP_SCENE = PING + HOOK_FUNCTION;

const config = (call: string): string => `import { defineProject } from "@vitral-dev/cli/config";
import openai from "@vitral-dev/openai/component";
export default defineProject({ components: [${call}] });
`;

const BOUND_CONFIG = config('openai({ hooks: { onResult: "ai:onResult" } })');

function write(root: string, files: Record<string, string>): void {
  for (const [path, text] of Object.entries(files)) {
    const full = join(root, path);
    mkdirSync(dirname(full), { recursive: true });
    writeFileSync(full, text);
  }
}

/** A project with the OpenAI app (`@vitral-dev/openai`) installed from this directory (the files its package.json lists, as a tarball would carry) and `@vitral-dev/cli/config` resolvable from it. */
function makeProject(): string {
  const root = mkdtempSync(join(tmpdir(), "vitral-openai-app-"));
  write(root, { "scenes/app.ts": APP_SCENE, "vitral.config.ts": BOUND_CONFIG });
  const installed = join(root, "node_modules/@vitral-dev/openai");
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
let projectKey: string;

beforeAll(async () => {
  root = makeProject();
  server = await startServer({
    dbPrefix: "vitral_openai_app_",
    env: {
      VITRAL_SCENES_SOURCE: "push",
      VITRAL_ADMIN_TOKEN: ADMIN_TOKEN,
      // auth.config.json and limits.json come from here in push mode: none.
      SCENES_DIR: join(root, "scenes"),
      // The app's secret, as a container variable (`vitral env set OPENAI_API_KEY` is the other way).
      VITRAL_ENV_OPENAI_API_KEY: FAKE_KEY,
    },
  });
  const created = await request("POST", `${server.httpUrl}/admin/keys`, ADMIN_TOKEN, { name: "openai-app-test" });
  expect(created.status).toBe(201);
  projectKey = created.body.key as string;
}, 180_000);

afterAll(async () => {
  await server?.stop();
  if (root) rmSync(root, { recursive: true, force: true });
}, 30_000);

const listed = async (): Promise<Record<string, any>[]> => {
  const components = await request("GET", `${server.httpUrl}/admin/components`, ADMIN_TOKEN);
  expect(components.status).toBe(200);
  return components.body.components as Record<string, any>[];
};

/** Deploys `scene` and `configText` and restores the good ones afterwards, whatever happens. */
async function deployWith(scene: string, configText: string): Promise<{ code: number; out: string; err: string }> {
  write(root, { "scenes/app.ts": scene, "vitral.config.ts": configText });
  try {
    return await deploy(root, server.httpUrl);
  } finally {
    write(root, { "scenes/app.ts": APP_SCENE, "vitral.config.ts": BOUND_CONFIG });
  }
}

const HOOK_LISTING = {
  name: "onResult",
  kind: "internalMutation",
  optional: true,
  args: { requestId: "string", operation: "string", ok: "boolean", result: "any?", error: "any?" },
};

describe("the OpenAI app (@vitral-dev/openai) installed through vitral.config.ts", () => {
  test("vitral deploy installs it as the openai unit, with its key declared and its hook bound", async () => {
    const result = await deploy(root, server.httpUrl);
    if (result.code !== 0) throw new Error(`vitral deploy failed:\n${result.err}`);
    // Both actions are internal: the app adds nothing a client can call.
    expect(result.out).toContain("component openai@0.0.0 (library, @vitral-dev/openai): no public functions");

    const components = await listed();
    expect(components.map((c) => c.name)).toEqual(["openai"]);
    expect(components[0]).toMatchObject({
      package: "@vitral-dev/openai",
      version: "0.0.0",
      mode: "library",
      schemaVersion: 1,
      env: [{ name: "OPENAI_API_KEY", required: false, secret: true, set: true }],
      hooks: [{ ...HOOK_LISTING, target: "ai:onResult" }],
      options: { hooks: { onResult: "ai:onResult" } },
      conflicts: [],
      legacyNames: [],
    });
    // The listing says whether the variable is set, never its value.
    expect(JSON.stringify(components).includes(FAKE_KEY)).toBe(false);

    const functions = await request("GET", `${server.httpUrl}/admin/functions`, ADMIN_TOKEN);
    expect(functions.status).toBe(200);
    const byName = new Map((functions.body.functions as { name: string; unit: string }[]).map((f) => [f.name, f]));
    for (const name of ["openai:createChatCompletion", "openai:createEmbedding"]) {
      expect(byName.get(name)).toMatchObject({ unit: "openai", kind: "action", visibility: "internal" });
    }
    expect(byName.get("ai:onResult")).toMatchObject({ unit: "app", kind: "mutation", visibility: "internal" });
    expect(byName.get("appPing")).toMatchObject({ unit: "app", visibility: "public" });
  }, 60_000);

  test("the key is an environment variable of the engine, listed without its value", async () => {
    const env = await request("GET", `${server.httpUrl}/admin/env`, ADMIN_TOKEN);
    expect(env.status).toBe(200);
    const vars = env.body.vars as { name: string; source: string }[];
    expect(vars.find((entry) => entry.name === "OPENAI_API_KEY")?.source).toBe("container");
    expect(JSON.stringify(env.body).includes(FAKE_KEY)).toBe(false);
  }, 60_000);

  test("a client cannot call the actions", async () => {
    for (const kind of ["mutation", "query"] as const) {
      const denied = await request("POST", `${server.httpUrl}/api/${kind}`, projectKey, {
        path: "openai:createEmbedding",
        args: { requestId: "r", input: ["a"] },
        format: "json",
      });
      expect(denied.status).toBeGreaterThanOrEqual(400);
    }
  }, 60_000);

  test("the hook stays unbound when the project does not bind it", async () => {
    const result = await deployWith(APP_SCENE, config("openai()"));
    if (result.code !== 0) throw new Error(`vitral deploy failed:\n${result.err}`);
    const [component] = await listed();
    expect(component!.hooks).toEqual([{ ...HOOK_LISTING, target: null }]);
    expect(component!.options).toBeNull();
    // And back to the bound config for the cases below.
    const again = await deploy(root, server.httpUrl);
    expect(again.code).toBe(0);
    expect((await listed())[0]!.hooks[0].target).toBe("ai:onResult");
  }, 60_000);

  describe("the engine checks the function the hook is bound to, at deploy, and refuses with nothing changed", () => {
    const cases: { label: string; scene: string; config?: string; needles: string[] }[] = [
      {
        label: "ok is not a boolean in the app function",
        scene: PING + HOOK_FUNCTION.replace("ok: v.boolean()", "ok: v.string()"),
        needles: ['hook "onResult" is bound to "ai:onResult", whose args do not accept what the hook sends', 'its validator for "ok" does not accept every boolean'],
      },
      {
        label: "the app function requires `result`, which an error does not carry",
        scene: PING + HOOK_FUNCTION.replace("result: v.optional(v.any())", "result: v.any()"),
        needles: ['"result" may be absent or null (any?) but it requires it'],
      },
      {
        label: "the app function lacks an argument the hook sends",
        scene: PING + HOOK_FUNCTION.replace("    operation: v.string(),\n", ""),
        needles: ['it has no argument "operation", which the hook sends (string)'],
      },
      {
        label: "the app function takes an argument the hook does not send",
        scene: PING + HOOK_FUNCTION.replace("    ok: v.boolean(),\n", "    ok: v.boolean(),\n    tenantId: v.string(),\n"),
        needles: ['it requires "tenantId", which the hook does not send'],
      },
      {
        label: "the hook is bound to a public mutation",
        // Public, with an `access`, so that the load gets as far as the hook check.
        scene:
          PING +
          HOOK_FUNCTION.replace("internalMutation(", "mutation(").replace(
            "  args: {",
            '  access: { public: "integration test fixture, open on purpose" },\n  args: {',
          ),
        needles: ["the hook needs an internalMutation"],
      },
      {
        label: "the hook is bound to an action",
        scene: PING + HOOK_FUNCTION.replace("internalMutation(", "internalAction("),
        needles: ["the hook needs an internalMutation"],
      },
      {
        label: "the bound function does not exist",
        scene: PING,
        needles: ['hook "onResult" is bound to "ai:onResult", which the app does not declare'],
      },
      {
        label: "the hook is bound inside the app's own namespace",
        scene: APP_SCENE,
        config: config('openai({ hooks: { onResult: "openai:createEmbedding" } })'),
        needles: ['is bound to "openai:createEmbedding", which is inside its own namespace'],
      },
      {
        label: "the project binds a hook the app does not declare",
        scene: APP_SCENE,
        config: config('openai({ hooks: { onResult: "ai:onResult", onDone: "ai:onResult" } })'),
        needles: ["options.hooks.onDone binds a hook its manifest does not declare (declared: onResult)"],
      },
    ];

    for (const { label, scene, config: configText, needles } of cases) {
      test(label, async () => {
        const result = await deployWith(scene, configText ?? BOUND_CONFIG);
        expect(result.code).toBe(1);
        expect(result.err).toContain("component_load_error");
        for (const needle of needles) expect(result.err).toContain(needle);
        // Nothing changed: the good deploy is still the live one.
        const [component] = await listed();
        expect(component!.hooks[0].target).toBe("ai:onResult");
        expect(component!.options).toEqual({ hooks: { onResult: "ai:onResult" } });
      }, 60_000);
    }
  });

  test("an option the app does not take is refused by the CLI before anything is sent", async () => {
    const result = await deployWith(APP_SCENE, config('openai({ apiKey: "never an option" })'));
    expect(result.code).toBe(1);
    expect(result.err).toContain('unknown component option "apiKey"');
    expect(result.err.includes("never an option")).toBe(false);
  }, 60_000);

  test("the README's example app deploys with the hook bound to it, vector index included", async () => {
    const result = await deployWith(EXAMPLE_APP, BOUND_CONFIG);
    if (result.code !== 0) throw new Error(`vitral deploy failed:\n${result.err}`);
    const functions = await request("GET", `${server.httpUrl}/admin/functions`, ADMIN_TOKEN);
    const byName = new Map((functions.body.functions as { name: string; unit: string }[]).map((f) => [f.name, f]));
    expect(byName.get("addChunks")).toMatchObject({ unit: "app", kind: "mutation", visibility: "public", access: "member" });
    expect(byName.get("startSearch")).toMatchObject({ unit: "app", kind: "mutation", visibility: "public" });
    expect(byName.get("searchResults")).toMatchObject({ unit: "app", kind: "query", visibility: "public" });
    expect(byName.get("ai:onResult")).toMatchObject({ unit: "app", visibility: "internal" });
    expect(byName.get("openai:createEmbedding")).toMatchObject({ unit: "openai", visibility: "internal" });
    expect((await listed())[0]!.hooks[0].target).toBe("ai:onResult");
  }, 90_000);
});
