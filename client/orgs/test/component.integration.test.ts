// @vitral-dev/orgs installed as a component for real: the package's files are copied into a
// temporary project's node_modules (what an install does), `vitral.config.ts` lists
// `orgs({ hooks: { sendInvitation: "mail:sendInvitation" } })`, the app declares that
// internalAction, and the CLI's own `vitral deploy` (cli/src) bundles both and pushes them to an
// engine started in push mode. Users sign their own JWTs (`jwksJson`). The invitation secret is
// checked inside Postgres (its shape only): it is never read back or printed.
// Needs Postgres (VITRAL_TEST_PG, see client/auth/test/server.ts) and the engine binary
// (target/debug/vitral, see client/test/spawn-engine.ts), like the client's integration tests.
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import http from "node:http";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { main } from "../../../cli/src/cli.ts";
import { capture } from "../../../cli/test/helpers.ts";
import { buildServerEntry as buildMembersEntry } from "../../../components/members/build.ts";
import { es256Key, jwksOf, signJwt, type TestKey } from "../../auth/test/es256";
import { psql, startServer, type TestServer } from "../../auth/test/server";
import { VitralClient } from "../../vitral";
import { buildServerEntry } from "../build-component.ts";
import { createOrgsClient, type OrgsClient } from "../index";

// A dummy token for this test's own engine. Not a secret.
const ADMIN_TOKEN = "admin-token-for-orgs-component-tests-0123";
const ORGS_DIR = fileURLToPath(new URL("..", import.meta.url));
const MEMBERS_DIR = fileURLToPath(new URL("../../../components/members", import.meta.url));
const DEFINE = fileURLToPath(new URL("../../../cli/src/define.ts", import.meta.url));
const ISSUER = "https://issuer.orgs-component.test";
const AUDIENCE = "vitral-orgs-component";
const HOOK = "mail:sendInvitation";
const HOOK_ARGS = {
  tenantId: "string",
  invitationId: "string",
  token: "string",
  email: "string",
  orgName: "string",
  inviterName: "string",
  role: "string",
  expiresAt: "number",
  resend: "boolean",
};

const MAIL_SCENE = `internalAction("mail:sendInvitation", {
  args: {
    tenantId: v.string(), invitationId: v.string(), token: v.string(), email: v.string(),
    orgName: v.string(), inviterName: v.string(), role: v.string(), expiresAt: v.number(), resend: v.boolean(),
  },
  handler: async () => null,
});
`;

// The app without the function the hook is bound to.
const NO_MAIL_SCENE = `query("appPing", {
  access: { public: "integration test fixture, open on purpose" },
  args: {},
  handler: async () => "ok",
});
`;

const ORGS_CONFIG = `import { defineProject } from "@vitral-dev/cli/config";
import orgs from "@vitral-dev/orgs/component";
export default defineProject({ components: [orgs({ hooks: { sendInvitation: ${JSON.stringify(HOOK)} } })] });
`;

const WITH_MEMBERS_CONFIG = `import { defineProject } from "@vitral-dev/cli/config";
import members from "@vitral-dev/members/component";
import orgs from "@vitral-dev/orgs/component";
export default defineProject({ components: [orgs({ hooks: { sendInvitation: ${JSON.stringify(HOOK)} } }), members()] });
`;

function write(root: string, files: Record<string, string>): void {
  for (const [path, text] of Object.entries(files)) {
    const full = join(root, path);
    mkdirSync(dirname(full), { recursive: true });
    writeFileSync(full, text);
  }
}

/** Copies a package the way a tarball would carry it: the files its package.json lists. */
function install(root: string, from: string, name: string): void {
  const into = join(root, "node_modules", name);
  mkdirSync(into, { recursive: true });
  const pkg = JSON.parse(readFileSync(join(from, "package.json"), "utf8")) as { files: string[] };
  for (const file of [...pkg.files, "package.json"]) {
    // `dist/` (the client helpers) is built by scripts/sdk/build.ts; the component does not need it.
    if (file === "dist" && !existsSync(join(from, file))) continue;
    cpSync(join(from, file), join(into, file), { recursive: true });
  }
}

/**
 * A project with `@vitral-dev/orgs` and `@vitral-dev/members` installed from this repository,
 * `@vitral-dev/cli/config` resolvable from it, the app's mail hook, and our JWT provider.
 */
function makeProject(key: TestKey): string {
  buildServerEntry();
  buildMembersEntry();
  const root = mkdtempSync(join(tmpdir(), "vitral-orgs-component-"));
  write(root, {
    "scenes/mail.ts": MAIL_SCENE,
    "scenes/auth.config.json": JSON.stringify({ providers: [{ issuer: ISSUER, applicationID: AUDIENCE, jwksJson: jwksOf(key) }] }),
    "vitral.config.ts": ORGS_CONFIG,
    "node_modules/@vitral-dev/cli/package.json": JSON.stringify({
      name: "@vitral-dev/cli",
      type: "module",
      exports: { "./config": "./config.ts" },
    }),
    "node_modules/@vitral-dev/cli/config.ts": `export * from ${JSON.stringify(DEFINE)};\n`,
  });
  install(root, ORGS_DIR, "@vitral-dev/orgs");
  install(root, MEMBERS_DIR, "@vitral-dev/members");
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
let key: TestKey;
const clients: VitralClient[] = [];

beforeAll(async () => {
  key = await es256Key("orgs-component-k1");
  root = makeProject(key);
  server = await startServer({
    dbPrefix: "vitral_orgs_component_",
    env: {
      VITRAL_SCENES_SOURCE: "push",
      VITRAL_ADMIN_TOKEN: ADMIN_TOKEN,
      // auth.config.json and limits.json come from here in push mode.
      SCENES_DIR: join(root, "scenes"),
    },
  });
}, 180_000);

afterAll(async () => {
  for (const client of clients.splice(0)) client.dispose();
  await server?.stop();
  if (root) rmSync(root, { recursive: true, force: true });
}, 30_000);

async function user(sub: string): Promise<OrgsClient> {
  const now = Math.floor(Date.now() / 1000);
  const token = await signJwt(key, {
    iss: ISSUER,
    aud: AUDIENCE,
    sub,
    name: sub,
    email: `${sub}@example.test`,
    email_verified: true,
    iat: now,
    exp: now + 3600,
  });
  const client = new VitralClient(server.wsUrl);
  client.setAuth(() => token);
  clients.push(client);
  return createOrgsClient(client);
}

/** One value from Postgres (`psql -tA`). The SQL never selects the token itself. */
async function sql(query: string): Promise<string> {
  return (await psql(server.dbUrl, ["-tAc", query])).trim();
}

function quote(text: string): string {
  return `'${text.replaceAll("'", "''")}'`;
}

async function until(check: () => Promise<boolean>, ms = 15_000): Promise<void> {
  const start = Date.now();
  while (!(await check())) {
    if (Date.now() - start > ms) throw new Error("timed out");
    await Bun.sleep(50);
  }
}

describe("@vitral-dev/orgs as a component", () => {
  test("vitral deploy installs it as the orgs unit with the hook bound", async () => {
    const result = await deploy(root, server.httpUrl);
    if (result.code !== 0) throw new Error(`vitral deploy failed:\n${result.err}`);
    expect(result.out).toContain("component orgs@0.0.0 (library, @vitral-dev/orgs): 20 public functions:");

    const components = await request("GET", `${server.httpUrl}/admin/components`, ADMIN_TOKEN);
    expect(components.status).toBe(200);
    const list = components.body.components as Record<string, unknown>[];
    expect(list.map((c) => c.name)).toEqual(["orgs"]);
    expect(list[0]).toMatchObject({
      package: "@vitral-dev/orgs",
      version: "0.0.0",
      mode: "library",
      schemaVersion: 1,
      engineRequires: ["components-v1"],
      conflicts: ["members"],
      tables: { members: "shared" },
      legacyNames: [],
      options: { hooks: { sendInvitation: HOOK } },
    });
    expect(list[0]!.hooks).toEqual([
      { name: "sendInvitation", kind: "internalAction", optional: false, args: HOOK_ARGS, target: HOOK },
    ]);

    const functions = await request("GET", `${server.httpUrl}/admin/functions`, ADMIN_TOKEN);
    expect(functions.status).toBe(200);
    const all = functions.body.functions as { name: string; unit: string; visibility: string }[];
    const orgs = all.filter((f) => f.name.startsWith("orgs:"));
    expect(orgs).toHaveLength(20);
    for (const f of orgs) expect(f.unit).toBe("orgs");
    expect(orgs.find((f) => f.name === "orgs:invite")).toMatchObject({ kind: "mutation", visibility: "public" });
    expect(all.find((f) => f.name === HOOK)).toMatchObject({ unit: "app", visibility: "internal" });
    // The app no longer registers anything in the component's namespace.
    expect(all.find((f) => f.name === "orgs:sendInvitation")).toBeUndefined();
    for (const table of ["orgs", "members", "orgs_invitations", "orgs_audit"]) expect(functions.body.tables).toContain(table);
  }, 60_000);

  test("inviting schedules the app function the hook is bound to", async () => {
    const ana = await user("ana");
    const created = await ana.create({ name: "Acme", slug: "acme" });
    if (!created.ok) throw new Error(created.error.message);
    const orgId = created.value.orgId;

    const invited = await ana.invite(orgId, "beto@example.test", "member");
    if (!invited.ok) throw new Error(invited.error.message);
    const id = quote(invited.value.invitationId);

    expect(await sql(`SELECT count(*) FROM jobs WHERE name = ${quote(HOOK)} AND args->>'invitationId' = ${id}`)).toBe("1");
    expect(await sql(`SELECT count(*) FROM jobs WHERE name = 'orgs:sendInvitation'`)).toBe("0");
    // The args the hook declares, and a well-formed secret (checked in SQL, never read back).
    const fields = await sql(
      `SELECT string_agg(k, ',' ORDER BY k) FROM jobs, jsonb_object_keys(args::jsonb) AS k WHERE name = ${quote(HOOK)} AND args->>'invitationId' = ${id}`,
    );
    expect(fields).toBe(Object.keys(HOOK_ARGS).sort().join(","));
    expect(
      await sql(
        `SELECT (args->>'token') ~ '^[0-9A-Z]{32}$' AND args->>'tenantId' = ${quote(orgId)} AND args->>'orgName' = 'Acme' AND (args->>'resend')::boolean = false ` +
          `FROM jobs WHERE name = ${quote(HOOK)} AND args->>'invitationId' = ${id}`,
      ),
    ).toBe("t");
    // The engine runs it: the app's function exists under that name and accepts the args.
    await until(async () => (await sql(`SELECT status FROM jobs WHERE name = ${quote(HOOK)} AND args->>'invitationId' = ${id}`)) === "done");
  }, 60_000);

  test("a deploy whose app lacks the bound function is refused and changes nothing", async () => {
    rmSync(join(root, "scenes/mail.ts"));
    writeFileSync(join(root, "scenes/app.ts"), NO_MAIL_SCENE);
    try {
      const result = await deploy(root, server.httpUrl);
      expect(result.code).toBe(1);
      expect(result.err).toContain("component_load_error");
      expect(result.err).toContain(`unit "orgs": hook "sendInvitation" is bound to "${HOOK}", which the app does not declare`);
    } finally {
      rmSync(join(root, "scenes/app.ts"));
      writeFileSync(join(root, "scenes/mail.ts"), MAIL_SCENE);
    }
    const functions = await request("GET", `${server.httpUrl}/admin/functions`, ADMIN_TOKEN);
    const names = (functions.body.functions as { name: string }[]).map((f) => f.name);
    expect(names).toContain(HOOK);
    expect(names).not.toContain("appPing");
  }, 60_000);

  test("installing it next to the members component is refused and changes nothing", async () => {
    writeFileSync(join(root, "vitral.config.ts"), WITH_MEMBERS_CONFIG);
    try {
      const result = await deploy(root, server.httpUrl);
      expect(result.code).toBe(1);
      expect(result.err).toContain("component_load_error");
      expect(result.err).toContain('unit "orgs": conflicts with component "members"');
    } finally {
      writeFileSync(join(root, "vitral.config.ts"), ORGS_CONFIG);
    }
    const components = await request("GET", `${server.httpUrl}/admin/components`, ADMIN_TOKEN);
    expect((components.body.components as { name: string }[]).map((c) => c.name)).toEqual(["orgs"]);
  }, 60_000);
});
