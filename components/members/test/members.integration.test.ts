// @vitral-dev/members installed for real: the package's files are copied into a temporary
// project's node_modules (what an install does), `vitral.config.ts` lists `members()`, and the
// CLI's own `vitral deploy` (cli/src) bundles it and pushes it to an engine started in push mode.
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
import { buildServerEntry } from "../build.ts";

// A dummy token for this test's own engine. Not a secret.
const ADMIN_TOKEN = "admin-token-for-members-component-tests-0123";
const PACKAGE_DIR = fileURLToPath(new URL("..", import.meta.url));
const DEFINE = fileURLToPath(new URL("../../../cli/src/define.ts", import.meta.url));
const LEGACY = ["memberAdd", "memberSetRole", "memberRemove", "membersList"];

const APP_SCENE = `query("appPing", {
  access: { public: "integration test fixture, open on purpose" },
  args: {},
  handler: async () => "ok",
});
`;

const MEMBERS_CONFIG = `import { defineProject } from "@vitral-dev/cli/config";
import members from "@vitral-dev/members/component";
export default defineProject({ components: [members()] });
`;

const WITH_ORGS_CONFIG = `import { defineProject } from "@vitral-dev/cli/config";
import members from "@vitral-dev/members/component";
import orgs from "@acme/orgs-stub/component";
export default defineProject({ components: [members(), orgs()] });
`;

function write(root: string, files: Record<string, string>): void {
  for (const [path, text] of Object.entries(files)) {
    const full = join(root, path);
    mkdirSync(dirname(full), { recursive: true });
    writeFileSync(full, text);
  }
}

/**
 * A project with `@vitral-dev/members` installed from this directory (the files its package.json
 * lists, as a tarball would carry), `@vitral-dev/cli/config` resolvable from it, and a stub
 * component named `orgs` for the conflict case.
 */
function makeProject(): string {
  buildServerEntry();
  const root = mkdtempSync(join(tmpdir(), "vitral-members-component-"));
  write(root, { "scenes/app.ts": APP_SCENE, "vitral.config.ts": MEMBERS_CONFIG });
  const installed = join(root, "node_modules/@vitral-dev/members");
  mkdirSync(installed, { recursive: true });
  const pkg = JSON.parse(readFileSync(join(PACKAGE_DIR, "package.json"), "utf8")) as { files: string[] };
  for (const file of [...pkg.files, "package.json"]) cpSync(join(PACKAGE_DIR, file), join(installed, file));
  write(root, {
    "node_modules/@vitral-dev/cli/package.json": JSON.stringify({
      name: "@vitral-dev/cli",
      type: "module",
      exports: { "./config": "./config.ts" },
    }),
    "node_modules/@vitral-dev/cli/config.ts": `export * from ${JSON.stringify(DEFINE)};\n`,
    "node_modules/@acme/orgs-stub/package.json": JSON.stringify({
      name: "@acme/orgs-stub",
      version: "0.0.0",
      type: "module",
      exports: { "./component": "./component.js" },
    }),
    "node_modules/@acme/orgs-stub/vitral.component.json": JSON.stringify({
      name: "orgs",
      package: "@acme/orgs-stub",
      version: "0.0.0",
      mode: "library",
    }),
    "node_modules/@acme/orgs-stub/component.js": `import { defineComponent } from "@vitral-dev/cli/config";
export default defineComponent({
  manifest: new URL("./vitral.component.json", import.meta.url),
  entry: new URL("./server.ts", import.meta.url),
});
`,
    "node_modules/@acme/orgs-stub/server.ts": `query("orgs:ping", {
  access: { public: "integration test fixture, open on purpose" },
  args: {},
  handler: async () => "orgs",
});
`,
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
    dbPrefix: "vitral_members_component_",
    env: {
      VITRAL_SCENES_SOURCE: "push",
      VITRAL_ADMIN_TOKEN: ADMIN_TOKEN,
      // auth.config.json and limits.json come from here in push mode: none.
      SCENES_DIR: join(root, "scenes"),
    },
  });
  const created = await request("POST", `${server.httpUrl}/admin/keys`, ADMIN_TOKEN, { name: "members-component-test" });
  expect(created.status).toBe(201);
  projectKey = created.body.key as string;
}, 180_000);

afterAll(async () => {
  await server?.stop();
  if (root) rmSync(root, { recursive: true, force: true });
}, 30_000);

async function call(kind: "query" | "mutation", path: string, args: unknown, key = projectKey): Promise<Answer> {
  return request("POST", `${server.httpUrl}/api/${kind}`, key, { path, args, format: "json" });
}

describe("@vitral-dev/members as a component", () => {
  test("vitral deploy installs it as the members unit", async () => {
    const result = await deploy(root, server.httpUrl);
    if (result.code !== 0) throw new Error(`vitral deploy failed:\n${result.err}`);
    expect(result.out).toContain("component members@0.0.0 (library, @vitral-dev/members): 4 public functions:");

    const components = await request("GET", `${server.httpUrl}/admin/components`, ADMIN_TOKEN);
    expect(components.status).toBe(200);
    const list = components.body.components as Record<string, unknown>[];
    expect(list.map((c) => c.name)).toEqual(["members"]);
    expect(list[0]).toMatchObject({
      package: "@vitral-dev/members",
      version: "0.0.0",
      mode: "library",
      schemaVersion: 1,
      conflicts: ["orgs"],
      legacyNames: LEGACY,
    });

    const functions = await request("GET", `${server.httpUrl}/admin/functions`, ADMIN_TOKEN);
    expect(functions.status).toBe(200);
    const byName = new Map((functions.body.functions as { name: string; unit: string }[]).map((f) => [f.name, f]));
    for (const name of LEGACY) expect(byName.get(name)?.unit).toBe("members");
    expect(byName.get("memberAdd")).toMatchObject({ kind: "mutation", visibility: "public", access: "role" });
    expect(byName.get("appPing")?.unit).toBe("app");
    expect(functions.body.tables).toContain("members");
  }, 60_000);

  test("a project-wide key adds a member and lists it", async () => {
    const userId = "https://issuer.example|user_1";
    const added = await call("mutation", "memberAdd", { tenantId: "acme", userId, role: "admin" });
    expect(added.status).toBe(200);
    expect(added.body.value).toEqual({ id: "acme:https%3A%2F%2Fissuer.example%7Cuser_1", userId, role: "admin", created: true });

    const again = await call("mutation", "memberAdd", { tenantId: "acme", userId });
    expect(again.status).toBe(200);
    expect((again.body.value as Record<string, unknown>).created).toBe(false);

    const listed = await call("query", "membersList", { tenantId: "acme" });
    expect(listed.status).toBe(200);
    const value = listed.body.value as { members: Record<string, unknown>[]; isDone: boolean };
    expect(value.members).toHaveLength(1);
    expect(value.members[0]).toMatchObject({ userId, role: "admin" });
    expect(value.isDone).toBe(true);

    // Another tenant sees none of it.
    const other = await call("query", "membersList", { tenantId: "other" });
    expect(other.status).toBe(200);
    expect((other.body.value as { members: unknown[] }).members).toEqual([]);
  }, 60_000);

  test("a key scoped to the tenant does not manage members", async () => {
    const scoped = await request("POST", `${server.httpUrl}/admin/keys`, ADMIN_TOKEN, { name: "members-acme", tenant: "acme" });
    expect(scoped.status).toBe(201);
    const key = scoped.body.key as string;
    const denied = await call("mutation", "memberAdd", { tenantId: "acme", userId: "https://issuer.example|user_2" }, key);
    expect(denied.status).not.toBe(200);
    const listed = await call("query", "membersList", { tenantId: "acme" }, key);
    expect(listed.status).toBe(200);
    expect((listed.body.value as { members: unknown[] }).members).toHaveLength(1);
  }, 60_000);

  test("installing it next to a conflicting component is refused and changes nothing", async () => {
    writeFileSync(join(root, "vitral.config.ts"), WITH_ORGS_CONFIG);
    try {
      const result = await deploy(root, server.httpUrl);
      expect(result.code).toBe(1);
      expect(result.err).toContain("component_load_error");
      expect(result.err).toContain('unit "members": conflicts with component "orgs"');
    } finally {
      writeFileSync(join(root, "vitral.config.ts"), MEMBERS_CONFIG);
    }
    const components = await request("GET", `${server.httpUrl}/admin/components`, ADMIN_TOKEN);
    expect((components.body.components as { name: string }[]).map((c) => c.name)).toEqual(["members"]);
    const listed = await call("query", "membersList", { tenantId: "acme" });
    expect((listed.body.value as { members: unknown[] }).members).toHaveLength(1);
  }, 60_000);
});
