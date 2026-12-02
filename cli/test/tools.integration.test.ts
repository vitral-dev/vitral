// The engine tools against a real engine: `target/debug/vitral` in push mode on its own database,
// like the client's integration tests (client/test/spawn-engine.ts, client/auth/test/server.ts).
// Needs the built engine binary and Postgres (VITRAL_TEST_PG); without either every test here is
// skipped, so `bun test` in cli/ stays an engine-free run (the `client` CI job). The `rust` job
// builds the binary, starts Postgres and runs this file with VITRAL_TOOLS_IT=1, which turns the
// skip into a failure.
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import http from "node:http";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";

import { startServer, type TestServer } from "../../client/auth/test/server.ts";
import { vitralDebugBin } from "../../client/test/spawn-engine.ts";
import { main } from "../src/cli.ts";
import { capture } from "./helpers.ts";

// Dummy values for this test's own engine. Not secrets.
const ADMIN_TOKEN = "admin-token-for-cli-tools-tests-0123456789";
const METRICS_TOKEN = "metrics-token-for-cli-tools-tests-0123456789";
const ENV_VALUE = "integration-secret-value-1234";

const SKIP = vitralDebugBin() === null || process.env.VITRAL_TEST_PG === undefined;
// The `rust` job sets VITRAL_TOOLS_IT=1: there a missing binary or database fails the run instead of
// skipping every test, so the step cannot go green without running anything.
const REQUIRED = process.env.VITRAL_TOOLS_IT === "1";

test.skipIf(!(REQUIRED && SKIP))("VITRAL_TOOLS_IT=1 needs the engine binary and VITRAL_TEST_PG", () => {
  throw new Error(
    `VITRAL_TOOLS_IT=1 but ${vitralDebugBin() === null ? "target/debug/vitral was not built" : "VITRAL_TEST_PG is not set"}: refusing to skip the engine tools tests`,
  );
});

const SCENE = `defineTable("notes", { text: v.string() });

query("listNotes", {
  access: { public: "integration test fixture, open on purpose" },
  args: { tenantId: v.string() },
  handler: async (ctx, args) => ctx.db.query("notes").where({ tenantId: args.tenantId }).list(),
});

mutation("addNote", {
  access: { public: "integration test fixture, open on purpose" },
  args: { tenantId: v.string(), text: v.string() },
  handler: async (ctx, args) => {
    const id = ctx.newId();
    console.log("adding a note", args.text);
    await ctx.db.insert("notes", { id, tenantId: args.tenantId, text: args.text });
    return { id };
  },
});
`;

/** One request with node:http, for the setup the tools do not offer (minting a server key). */
function createKey(url: string, name: string): Promise<string> {
  const body = JSON.stringify({ name });
  return new Promise((resolveDone, reject) => {
    const req = http.request(
      `${url}/admin/keys`,
      {
        method: "POST",
        headers: {
          authorization: `Bearer ${ADMIN_TOKEN}`,
          "content-type": "application/json",
          "content-length": String(Buffer.byteLength(body)),
        },
      },
      (res) => {
        const chunks: Buffer[] = [];
        res.on("data", (chunk: Buffer) => chunks.push(chunk));
        res.on("end", () => {
          const parsed = JSON.parse(Buffer.concat(chunks).toString("utf8")) as { key?: string };
          if (res.statusCode !== 201 || typeof parsed.key !== "string") reject(new Error(`POST /admin/keys answered ${res.statusCode}`));
          else resolveDone(parsed.key);
        });
      },
    );
    req.on("error", reject);
    req.end(body);
  });
}

describe.skipIf(SKIP)("the engine tools against a real engine", () => {
  let server: TestServer;
  let root: string;
  let key: string;
  /** Everything the commands printed, to check that no secret is in it. */
  const printed: string[] = [];

  async function vitral(argv: string[], options: { env?: Record<string, string>; stdin?: string; record?: boolean } = {}) {
    const stdout = capture();
    const stderr = capture();
    const env = { VITRAL_URL: server.httpUrl, VITRAL_ADMIN_TOKEN: ADMIN_TOKEN, VITRAL_METRICS_TOKEN: METRICS_TOKEN, VITRAL_KEY: key, ...options.env };
    const io: Parameters<typeof main>[1] = { stdout, stderr, env, cwd: root };
    if (options.stdin !== undefined) {
      const { Readable } = await import("node:stream");
      io.stdin = Readable.from([options.stdin]);
    }
    const code = await main(argv, io);
    // A call that is meant to print a secret (a revealed value) is not part of the "nothing leaks" check.
    if (options.record !== false) printed.push(stdout.text(), stderr.text());
    return { code, out: stdout.text(), err: stderr.text() };
  }

  async function json(argv: string[]): Promise<any> {
    const r = await vitral([...argv, "--json"]);
    if (r.code !== 0) throw new Error(`vitral ${argv.join(" ")} exited ${r.code}: ${r.out}${r.err}`);
    return JSON.parse(r.out);
  }

  beforeAll(async () => {
    root = mkdtempSync(join(tmpdir(), "vitral-cli-tools-"));
    mkdirSync(join(root, "scenes"), { recursive: true });
    writeFileSync(join(root, "scenes/app.ts"), SCENE);
    server = await startServer({
      // startServer appends 32 hex chars and the engine rejects database names over 48 bytes
      // (the browser role must fit in 63), so the prefix must stay at 16 characters or fewer.
      dbPrefix: "vitral_tools_",
      env: {
        VITRAL_SCENES_SOURCE: "push",
        VITRAL_ADMIN_TOKEN: ADMIN_TOKEN,
        VITRAL_METRICS_TOKEN: METRICS_TOKEN,
        // auth.config.json and limits.json come from here in push mode: none.
        SCENES_DIR: join(root, "scenes"),
      },
    });
    key = await createKey(server.httpUrl, "cli-tools-test");
    const deployed = await main(["deploy", "--url", server.httpUrl], {
      stdout: capture(),
      stderr: capture(),
      env: { VITRAL_ADMIN_TOKEN: ADMIN_TOKEN },
      cwd: root,
    });
    if (deployed !== 0) throw new Error("vitral deploy failed");
  }, 180_000);

  afterAll(async () => {
    await server?.stop();
    if (root) rmSync(root, { recursive: true, force: true });
  }, 30_000);

  test("status: a local push engine that accepts the token", async () => {
    const status = await json(["status"]);
    expect(status.engine).toMatchObject({ url: server.httpUrl, local: true, access: "allowed" });
    expect(status.health).toMatchObject({ reachable: true, ok: true });
    expect(status.admin.tokenAccepted).toBe(true);
    expect(status.scenes.source).toBe("push");
    expect(status.scenes.functions).toBeGreaterThanOrEqual(2);
    expect(status.components).toEqual([]);
    expect(status.credentials).toEqual({ adminToken: true, metricsToken: true, serverKey: true });
  }, 60_000);

  test("status with a wrong token says so", async () => {
    const r = await vitral(["status", "--json"], { env: { VITRAL_ADMIN_TOKEN: "another-admin-token-0123456789" } });
    expect(r.code).toBe(0);
    expect(JSON.parse(r.out).admin.tokenAccepted).toBe(false);
  }, 60_000);

  test("tables and functions describe what was deployed", async () => {
    const tables = await json(["tables", "notes"]);
    expect(tables.tables).toHaveLength(1);
    expect(tables.tables[0]).toMatchObject({ name: "notes", declared: true });
    expect(tables.tables[0].columns.map((c: { name: string }) => c.name)).toEqual(expect.arrayContaining(["id", "tenantId", "text"]));

    const functions = await json(["functions"]);
    const byName = Object.fromEntries(functions.functions.map((f: { name: string }) => [f.name, f]));
    expect(byName.listNotes).toMatchObject({ unit: "app", kind: "query", visibility: "public", access: "public" });
    expect(byName.addNote).toMatchObject({ kind: "mutation", visibility: "public" });
    // The types come from the engine's generated `api` text.
    expect(byName.addNote.args).toContain("text: string");
    expect(byName.addNote.args).toContain("tenantId: string");
    expect(functions.tables).toContain("notes");
    expect(functions.deploy.source).toBe("push");
  }, 60_000);

  test("run a mutation and a query with a server key", async () => {
    const added = await json(["run", "addNote", "--args", '{"tenantId":"t1","text":"hello from the cli"}']);
    expect(added).toMatchObject({ function: "addNote", kind: "mutation" });
    expect(typeof added.value.id).toBe("string");
    const listed = await json(["run", "listNotes", "--args", '{"tenantId":"t1"}']);
    expect(listed.kind).toBe("query");
    expect(listed.value.map((n: { text: string }) => n.text)).toContain("hello from the cli");
  }, 60_000);

  test("run without a server key is refused before the engine is asked", async () => {
    const r = await vitral(["run", "listNotes"], { env: { VITRAL_KEY: "" } });
    expect(r.code).toBe(2);
    expect(r.err).toContain("missing server key");
  }, 60_000);

  test("data and query read the row back", async () => {
    const data = await json(["data", "notes"]);
    expect(data.columns).toEqual(expect.arrayContaining(["id", "tenantId", "text"]));
    expect(data.rows.map((r: { text: string }) => r.text)).toContain("hello from the cli");

    const found = await json(["query", "notes", "--filter", "text:eq:hello from the cli", "--sort", "id:desc", "--count", "exact"]);
    expect(found.rows).toHaveLength(1);
    expect(found.count).toMatchObject({ value: 1, exact: true });
    const none = await json(["query", "notes", "--filter", "text:eq:nothing like this", "--count", "exact"]);
    expect(none.rows).toEqual([]);
    expect(none.count.value).toBe(0);
    const other = await json(["data", "notes", "--tenant", "t2"]);
    expect(other.rows).toEqual([]);
  }, 60_000);

  test("data of an unknown table is the engine's error", async () => {
    const r = await vitral(["data", "no_such_table", "--json"]);
    expect(r.code).toBe(1);
    expect(JSON.parse(r.out).error).toMatchObject({ code: "unknown_table", status: 404 });
  }, 60_000);

  test("logs show what the mutation logged", async () => {
    // The engine writes log lines in the background: wait for them.
    let lines: { message: string; function: string; level: string }[] = [];
    for (let i = 0; i < 100 && lines.length === 0; i++) {
      lines = (await json(["logs", "--function", "addNote", "--since", "1h"])).logs;
      if (lines.length === 0) await Bun.sleep(100);
    }
    expect(lines.length).toBeGreaterThan(0);
    expect(lines[0]).toMatchObject({ function: "addNote" });
    expect(lines.map((l) => l.message).join("\n")).toContain("adding a note");
    const errors = await json(["logs", "--level", "error", "--function", "addNote"]);
    expect(errors.logs).toEqual([]);
  }, 60_000);

  test("logs --follow prints a line logged while it runs, then stops when told to", async () => {
    const out = capture();
    const err = capture();
    let stop!: () => void;
    const followStop = new Promise<void>((resolveStop) => {
      stop = resolveStop;
    });
    const env = { VITRAL_URL: server.httpUrl, VITRAL_ADMIN_TOKEN: ADMIN_TOKEN, VITRAL_KEY: key };
    const done = main(["logs", "--follow", "--function", "addNote", "--limit", "1"], { stdout: out, stderr: err, env, cwd: root }, { followStop });
    try {
      const marker = `followed-${Date.now()}`;
      const added = await vitral(["run", "addNote", "--args", JSON.stringify({ tenantId: "t1", text: marker }), "--json"]);
      expect(added.code).toBe(0);
      // The engine stores log lines in the background, shows a follower only rows older than two
      // seconds, and polls every half second: a line takes a few seconds to arrive.
      for (let i = 0; i < 300 && !out.text().includes(marker); i++) await Bun.sleep(100);
      expect(out.text()).toContain(`adding a note ${marker}`);
    } finally {
      stop();
    }
    expect(await done).toBe(0);
    expect(out.text()).not.toContain("last id");
    expect(err.text()).toBe("");
    printed.push(out.text(), err.text());
  }, 60_000);

  test("metrics with the metrics token, and a clear message without it", async () => {
    const metrics = await json(["metrics"]);
    expect(metrics.metrics).not.toBeNull();
    expect(typeof metrics.metrics).toBe("object");
    const missing = await vitral(["metrics"], { env: { VITRAL_METRICS_TOKEN: "" } });
    expect(missing.code).toBe(2);
    expect(missing.err).toContain("VITRAL_METRICS_TOKEN");
    const wrong = await vitral(["metrics"], { env: { VITRAL_METRICS_TOKEN: "another-metrics-token-0123456789" } });
    expect(wrong.code).toBe(1);
    expect(wrong.err).toContain("rejected the metrics token");
  }, 60_000);

  test("env: set, list, masked get, revealed get, remove", async () => {
    const set = await vitral(["env", "set", "CLI_TOOLS_TEST", "-", "--json"], { stdin: `${ENV_VALUE}\n` });
    expect(set.code).toBe(0);
    expect(JSON.parse(set.out)).toEqual({ name: "CLI_TOOLS_TEST", set: true });

    const list = await json(["env", "list"]);
    expect(list.vars).toContainEqual(expect.objectContaining({ name: "CLI_TOOLS_TEST", source: "table" }));

    // Masked: the length, never a character of the value.
    const masked = await json(["env", "get", "CLI_TOOLS_TEST"]);
    expect(masked).toEqual({ name: "CLI_TOOLS_TEST", source: "table", value: "••••", length: ENV_VALUE.length, revealed: false });
    const printedSoFar = printed.join("\n");
    expect(printedSoFar).not.toContain(ENV_VALUE);

    // Revealed: only with the flag, on this local engine.
    const shown = await vitral(["env", "get", "CLI_TOOLS_TEST", "--reveal-env-values", "--json"], { record: false });
    expect(JSON.parse(shown.out)).toMatchObject({ value: ENV_VALUE, revealed: true });

    const removed = await json(["env", "unset", "CLI_TOOLS_TEST"]);
    expect(removed).toEqual({ name: "CLI_TOOLS_TEST", removed: true });
    const gone = await vitral(["env", "get", "CLI_TOOLS_TEST", "--json"]);
    expect(gone.code).toBe(1);
    expect(JSON.parse(gone.out).error.message).toContain("CLI_TOOLS_TEST is not set");
    const again = await vitral(["env", "remove", "CLI_TOOLS_TEST", "--json"]);
    expect(again.code).toBe(1);
  }, 60_000);

  test("keys list shows the key's name and never the key", async () => {
    const keys = await json(["keys", "list"]);
    const mine = keys.keys.find((k: { name: string }) => k.name === "cli-tools-test");
    expect(mine).toMatchObject({ active: true, tenant: "*" });
    expect(JSON.stringify(keys)).not.toContain("vtk_");
  }, 60_000);

  test("an engine that is not on this machine is blocked without a request", async () => {
    const r = await vitral(["tables", "--url", "http://engine.invalid:8080", "--json"]);
    expect(r.code).toBe(1);
    expect(JSON.parse(r.out).error.message).toContain("--dangerously-allow-remote-engine");
    const disabled = await vitral(["env", "list", "--disable-tools", "env", "--json"]);
    expect(disabled.code).toBe(1);
  }, 60_000);

  test("nothing any command printed contains a token, the server key or the environment value", () => {
    const everything = printed.join("\n");
    expect(everything.length).toBeGreaterThan(0);
    for (const secret of [ADMIN_TOKEN, METRICS_TOKEN, key, ENV_VALUE]) expect(everything).not.toContain(secret);
  });
});
