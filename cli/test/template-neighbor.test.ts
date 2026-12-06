// The tenant-isolation checks of templates/scenes-repo, tested here because the template is copied
// to other repositories and has no test setup of its own:
//   - scripts/check-secrets.mjs (the key scan) and the pure parts of scripts/neighbor-test.mjs run
//     everywhere, with no engine;
//   - the engine part starts `target/debug/vitral` with the template's scenes on its own database
//     (like tools.integration.test.ts), runs the neighbor test and expects success, then adds a leaky
//     scene and expects failure, and runs the engine's `access check --strict` the workflow runs.
// Without the engine binary or VITRAL_TEST_PG the engine tests are skipped, so `bun test` in cli/
// stays an engine-free run (the `client` CI job). The workflow template-checks.yml builds the binary
// and runs this file with VITRAL_TEMPLATE_IT=1, which turns the skip into a failure.
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { execFile } from "node:child_process";
import { createServer as httpServer } from "node:http";
import { cpSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

import { psql, startServer, type TestServer } from "../../client/auth/test/server.ts";
import { vitralDebugBin } from "../../client/test/spawn-engine.ts";

// @ts-expect-error plain .mjs files with no declarations: the template has no TypeScript setup.
import * as neighbor from "../../templates/scenes-repo/scripts/neighbor-test.mjs";
// @ts-expect-error see above
import * as secrets from "../../templates/scenes-repo/scripts/check-secrets.mjs";

const repo = fileURLToPath(new URL("../..", import.meta.url));
const template = join(repo, "templates/scenes-repo");
const NEIGHBOR = join(template, "scripts/neighbor-test.mjs");
const SECRETS = join(template, "scripts/check-secrets.mjs");

// A dummy token for this test's own engines. Not a secret.
const ADMIN_TOKEN = "admin-token-for-template-neighbor-0123456789";

/** Runs a command and returns its exit code and output, whatever the code. */
function run(cmd: string, args: string[], env: Record<string, string> = {}, cwd = repo): Promise<{ code: number; out: string; err: string }> {
  return new Promise((resolveDone) => {
    execFile(cmd, args, { cwd, env: { ...process.env, ...env }, timeout: 120_000 }, (error, stdout, stderr) => {
      const code = error === null ? 0 : typeof error.code === "number" ? error.code : 1;
      resolveDone({ code, out: String(stdout), err: String(stderr) });
    });
  });
}

// ---- the key scan -----------------------------------------------------------------------------

describe("scripts/check-secrets.mjs", () => {
  const fake = (prefix: string) => `${prefix}${"0123456789abcdef".repeat(2)}`;

  test("finds what looks like a Vitral credential, with the line and never the value", () => {
    const text = [
      "const ok = 1;",
      `const key = "${fake("vtk_")}";`,
      `const browser = "${fake("vak_")}";`,
      `const jwt = "eyJhbGciOiJFUzI1NiJ9.eyJzdWIiOiJndWVzdC0xIn0.c2lnbmF0dXJlLWJ5dGVz";`,
      `{ "kty": "EC", "d": "${"A1b2C3d4".repeat(5)}" }`,
      `VITRAL_ADMIN_TOKEN=${"q7".repeat(12)}`,
      `  "VITRAL_KEY": "${"z9".repeat(12)}",`,
    ].join("\n");
    const found = secrets.scanText(text);
    expect(found.map((f: { line: number }) => f.line)).toEqual([2, 3, 4, 5, 6, 7]);
    expect(JSON.stringify(found)).not.toContain("0123456789abcdef");
  });

  test("allows references, placeholders, the public development token and marked lines", () => {
    const text = [
      'export VITRAL_ADMIN_TOKEN="${VITRAL_ADMIN_TOKEN}"',
      "VITRAL_KEY=$VITRAL_KEY",
      '"VITRAL_ADMIN_TOKEN": "${env:VITRAL_ADMIN_TOKEN}"',
      "VITRAL_ADMIN_TOKEN=<your admin token>",
      "VITRAL_ADMIN_TOKEN=vitral-dev-admin-token-do-not-use",
      "a server key starts with vtk_ and a data-browser key with vak_",
      `const fixture = "${fake("vtk_")}"; // vitral-secrets:allow fake key of a unit test`,
    ].join("\n");
    expect(secrets.scanText(text)).toEqual([]);
  });

  test("scans a directory, skips node_modules, generated and binary files, and reports relative paths", () => {
    const dir = mkdtempSync(join(tmpdir(), "vitral-secrets-"));
    try {
      mkdirSync(join(dir, "scenes"), { recursive: true });
      mkdirSync(join(dir, "node_modules/x"), { recursive: true });
      writeFileSync(join(dir, "scenes/a.ts"), `// clean\nconst k = "${fake("vtk_")}";\n`);
      writeFileSync(join(dir, "node_modules/x/b.js"), `"${fake("vtk_")}"`);
      writeFileSync(join(dir, "blob.bin"), Buffer.concat([Buffer.from([0]), Buffer.from(fake("vtk_"))]));
      expect(secrets.scanDir(dir, { useGit: false })).toEqual([{ file: "scenes/a.ts", line: 2, kind: "server key (vtk_)" }]);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });

  test("the command exits 1 on a finding, prints no value, and 0 on the template itself", async () => {
    const dir = mkdtempSync(join(tmpdir(), "vitral-secrets-"));
    try {
      writeFileSync(join(dir, "x.ts"), `const k = "${fake("vak_")}";\n`);
      const bad = await run("node", [SECRETS, dir]);
      expect(bad.code).toBe(1);
      expect(bad.err).toContain("x.ts:1: data-browser key (vak_)");
      expect(bad.err + bad.out).not.toContain("0123456789abcdef");
      const good = await run("node", [SECRETS], {}, template);
      expect({ code: good.code, err: good.err }).toEqual({ code: 0, err: "" });
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});

// ---- the pure parts of the neighbor test ------------------------------------------------------

describe("scripts/neighbor-test.mjs without an engine", () => {
  test("arguments are built from the engine's own type text, with tenantId set", () => {
    const text = '{ tenantId: string; text: string; n?: number | null; tags: Array<string>; "a-b": (boolean) | (null); kind: ("x") | ("y"); ref: Id<"notes">; meta: Record<string, any>; }';
    expect(neighbor.buildArgs(text, "b")).toEqual({
      tenantId: "b",
      text: "neighbor-test",
      tags: [],
      "a-b": false,
      kind: "x",
      ref: "neighbor-test",
      meta: {},
    });
    expect(neighbor.buildArgs("{ }", "b")).toBeNull(); // no tenantId: the tenant is not an argument
    expect(neighbor.buildArgs("{ tenantId: string; v: never; }", "b")).toBeNull();
    expect(neighbor.buildArgs("{ tenantId: string; v: unknown; }", "b")).toBeNull();
    expect(neighbor.buildArgs(undefined, "b")).toBeNull();
  });

  test("the argument types are read from the engine's api declarations", () => {
    const api = [
      "export interface Api {",
      '  /** access: member */',
      '  "listNotes": FunctionRef<"query", { tenantId: string; }, Array<{ id: string; }>>;',
      '  "addNote": FunctionRef<"mutation", { tenantId: string; text: string; }, { id: string; }>;',
      "}",
    ].join("\n");
    const types = neighbor.apiArgTypes(api);
    expect(types.get("listNotes")).toBe("{ tenantId: string; }");
    expect(types.get("addNote")).toBe("{ tenantId: string; text: string; }");
  });

  test("a success is a leak; a refusal is covered; bad arguments and server errors are not covered", () => {
    expect(neighbor.verdict(200, { status: "success", value: [] }).result).toBe("LEAK");
    expect(neighbor.verdict(400, { status: "error", errorMessage: "no access to this tenant" }).result).toBe("refused");
    expect(neighbor.verdict(400, { status: "error", errorMessage: "argument text is required" }).result).toBe("not covered");
    expect(neighbor.verdict(400, { status: "error", errorMessage: "n: expected number" }).result).toBe("not covered");
    for (const m of ["a: b: expected string", "a: unexpected argument: x", "a: argument x is required"]) {
      expect(neighbor.verdict(400, { status: "error", errorMessage: m }).result).toBe("not covered");
    }
    expect(neighbor.verdict(500, { status: "error", errorMessage: "internal error" }).result).toBe("not covered");
    expect(neighbor.verdict(429, null).result).toBe("not covered");
  });

  test("modes a tenant key never passes, actions and functions without tenantId are reported, not called", () => {
    const fn = (kind: string, access: string) => ({ name: "f", kind, visibility: "public", access });
    const args = { tenantId: "b" };
    expect(neighbor.skipReason(fn("query", "member"), args)).toBeNull();
    expect(neighbor.skipReason(fn("mutation", "custom"), args)).toBeNull();
    expect(neighbor.skipReason(fn("query", "none"), args)).toBeNull();
    for (const mode of ["admin", "role", "self", "user", "project"]) expect(neighbor.skipReason(fn("query", mode), args)).toContain("needs a user identity");
    expect(neighbor.skipReason(fn("action", "member"), null)).toContain("action");
    expect(neighbor.skipReason(fn("query", "member"), null)).toContain("no tenantId");
  });

  test("only an engine on this machine is accepted", () => {
    for (const url of ["http://127.0.0.1:8787", "http://localhost:1", "http://[::1]:8787"]) expect(neighbor.isLocalUrl(url)).toBe(true);
    for (const url of ["https://example.com", "http://10.0.0.5:8787", "http://127.0.0.1.example.com", "nonsense"]) expect(neighbor.isLocalUrl(url)).toBe(false);
  });

  test("a run where every call is inconclusive fails instead of passing", async () => {
    // A stand-in engine that lists one member function and answers every call with 403.
    const api = '  "listNotes": FunctionRef<"query", { tenantId: string; }, unknown>;';
    const fake = httpServer((req, res) => {
      const send = (status: number, body: unknown) => res.writeHead(status, { "content-type": "application/json" }).end(JSON.stringify(body));
      if (req.url === "/admin/functions") send(200, { functions: [{ name: "listNotes", kind: "query", visibility: "public", access: "member" }], api });
      else if (req.url === "/admin/keys" && req.method === "POST") send(201, { id: "k1", key: "stand-in" });
      else if (req.url?.startsWith("/admin/keys/")) send(200, {});
      else send(403, { status: "error", errorMessage: "browser request" });
    });
    await new Promise<void>((r) => fake.listen(0, "127.0.0.1", r));
    try {
      const url = `http://127.0.0.1:${(fake.address() as { port: number }).port}`;
      const r = await run("node", [NEIGHBOR, "--url", url], { VITRAL_ADMIN_TOKEN: ADMIN_TOKEN });
      expect(r.code).toBe(1);
      expect(r.out).toContain("NOT COVERED listNotes");
      expect(r.out).toContain("FAILED: every call was inconclusive");
    } finally {
      fake.close();
    }
  });

  test("the command refuses a remote engine and a missing token before any request", async () => {
    const remote = await run("node", [NEIGHBOR, "--url", "https://example.com"], { VITRAL_ADMIN_TOKEN: ADMIN_TOKEN });
    expect(remote.code).toBe(2);
    expect(remote.err).toContain("not an engine on this machine");
    const none = await run("node", [NEIGHBOR], { VITRAL_ADMIN_TOKEN: "" });
    expect(none.code).toBe(2);
    expect(none.err).toContain("VITRAL_ADMIN_TOKEN is not set");
  });
});

// ---- against a real engine --------------------------------------------------------------------

const SKIP = vitralDebugBin() === null || process.env.VITRAL_TEST_PG === undefined;
const REQUIRED = process.env.VITRAL_TEMPLATE_IT === "1";

test.skipIf(!(REQUIRED && SKIP))("VITRAL_TEMPLATE_IT=1 needs the engine binary and VITRAL_TEST_PG", () => {
  throw new Error(
    `VITRAL_TEMPLATE_IT=1 but ${vitralDebugBin() === null ? "target/debug/vitral was not built" : "VITRAL_TEST_PG is not set"}: refusing to skip the template engine tests`,
  );
});

// In `warn` mode only a public function without `access` would load; `enforce` (what the template's
// docs start the engine with) rejects it. A function with `custom` access and no check of its own is
// the mistake that gets through: the gate lets everyone in and the handler never looks at the tenant.
const LEAKY = `query("leakyList", {
  args: { tenantId: v.string() },
  access: { custom: "integration test fixture: no tenant check on purpose" },
  handler: async (ctx, args) => ctx.db.query("notes").where({ tenantId: args.tenantId }).list(),
});

mutation("leakyAdd", {
  args: { tenantId: v.string(), text: v.string() },
  access: { custom: "integration test fixture: no tenant check on purpose" },
  handler: async (ctx, args) => {
    await ctx.db.insert("notes", { id: ctx.newId(), tenantId: args.tenantId, text: args.text, at: ctx.now() });
    return null;
  },
});
`;

describe.skipIf(SKIP)("the neighbor test against a real engine", () => {
  let root: string;
  let good: TestServer;
  let leaky: TestServer;

  const start = (scenes: string, prefix: string) =>
    startServer({ dbPrefix: prefix, env: { SCENES_DIR: scenes, VITRAL_ADMIN_TOKEN: ADMIN_TOKEN } });
  const neighborOn = (server: TestServer, extra: string[] = []) =>
    run("node", [NEIGHBOR, "--url", server.httpUrl, ...extra], { VITRAL_ADMIN_TOKEN: ADMIN_TOKEN });
  const count = async (server: TestServer, tenant: string) =>
    Number((await psql(server.dbUrl, ["-tAc", `select count(*) from documents where tenant_id = '${tenant}'`])).trim());

  beforeAll(async () => {
    root = mkdtempSync(join(tmpdir(), "vitral-template-neighbor-"));
    // A copy of the template's scenes, as a developer's repo has them, and the same plus a leaky one.
    for (const name of ["good", "leaky"]) cpSync(join(template, "scenes"), join(root, name), { recursive: true });
    writeFileSync(join(root, "leaky/leaky.ts"), LEAKY);
    // startServer appends 32 hex chars to the prefix and the engine rejects database names over 48 bytes.
    [good, leaky] = await Promise.all([start(join(root, "good"), "vitral_nbr_g_"), start(join(root, "leaky"), "vitral_nbr_l_")]);
  }, 240_000);

  afterAll(async () => {
    await Promise.all([good?.stop(), leaky?.stop()]);
    if (root) rmSync(root, { recursive: true, force: true });
  }, 60_000);

  test("the template's scenes pass: tenant b is refused, and what cannot be tested is listed", async () => {
    const r = await neighborOn(good);
    expect({ code: r.code, err: r.err }).toEqual({ code: 0, err: "" });
    for (const name of ["listNotes", "addNote", "membersList"]) expect(r.out).toMatch(new RegExp(`REFUSED +${name} .*no access to this tenant`));
    // memberAdd and the others need the `admin` role of a user: a tenant key never passes, so they are not covered.
    for (const name of ["memberAdd", "memberSetRole", "memberRemove"]) expect(r.out).toMatch(new RegExp(`NOT COVERED +${name} .*needs a user identity`));
    expect(r.out).toContain("summary: 3 refused, 0 leak, 0 allowed, 3 not covered");
  }, 120_000);

  test("a refused run leaves nothing in tenant b and revokes its key", async () => {
    expect(await count(good, "b")).toBe(0);
    const res = await fetch(`${good.httpUrl}/admin/keys`, { headers: { authorization: `Bearer ${ADMIN_TOKEN}` } });
    const keys = ((await res.json()) as { keys: { name: string; tenant: string | null; revokedAt: string | null }[] }).keys;
    const mine = keys.filter((k) => k.name.startsWith("neighbor-test-"));
    expect(mine.length).toBeGreaterThan(0);
    expect(mine.every((k) => k.tenant === "a" && k.revokedAt !== null)).toBe(true);
  }, 60_000);

  test("a function with access but no tenant check of its own fails the run", async () => {
    const r = await neighborOn(leaky);
    expect(r.code).toBe(1);
    expect(r.out).toMatch(/LEAK +leakyList \(query, access custom\)/);
    expect(r.out).toMatch(/LEAK +leakyAdd \(mutation, access custom\)/);
    expect(r.out).toMatch(/REFUSED +listNotes /);
    // The leaky mutation did write for tenant b: that is what the report is about.
    expect(await count(leaky, "b")).toBeGreaterThan(0);
  }, 120_000);

  test("--allow turns a function that is public on purpose into `allowed`", async () => {
    const r = await neighborOn(leaky, ["--allow", "leakyList,leakyAdd"]);
    expect(r.code).toBe(0);
    expect(r.out).toMatch(/ALLOWED +leakyList /);
  }, 120_000);

  test("the access lint of the workflow: `access check --strict` passes on the template and fails without access", async () => {
    const bin = vitralDebugBin()!;
    const env = { DATABASE_URL: good.dbUrl };
    const ok = await run(bin, ["access", "check", join(template, "scenes"), "--strict"], env);
    expect({ code: ok.code, err: ok.err }).toEqual({ code: 0, err: "" });
    expect(ok.out).toContain("summary:");
    expect(ok.out).not.toContain("MISSING");

    mkdirSync(join(root, "missing"), { recursive: true });
    writeFileSync(
      join(root, "missing/open.ts"),
      'query("openList", { args: { tenantId: v.string() }, handler: async (ctx, args) => ctx.db.query("notes").where({ tenantId: args.tenantId }).list() });\n',
    );
    const bad = await run(bin, ["access", "check", join(root, "missing"), "--strict"], env);
    expect(bad.code).not.toBe(0);
    expect(bad.out).toMatch(/openList\tquery\tMISSING/);
    expect(bad.err).toContain("without access");
    // Without --strict the same directory exits 0: it only reports.
    expect((await run(bin, ["access", "check", join(root, "missing")], env)).code).toBe(0);
  }, 120_000);
});
