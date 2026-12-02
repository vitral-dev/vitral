import { describe, expect, test } from "bun:test";

import { InputError, MissingCredentialError, SafetyError, ToolError } from "../src/tools/errors.ts";
import { parseFilter, parseSort, plainCell } from "../src/tools/data.ts";
import { parseApiTypes, splitTypeArgs } from "../src/tools/functions.ts";
import { runTool, TOOLS } from "../src/tools/index.ts";
import { flattenMetrics } from "../src/tools/logs.ts";
import { ENV_SECRET, fakeEngine, KEY, NEW_KEY, settings, TOKEN } from "./fake-engine.ts";

function tool(name: string) {
  const found = TOOLS.find((t) => t.name === name);
  if (found === undefined) throw new Error(`no tool ${name}`);
  return found;
}

async function call(name: string, input: unknown = {}, engine = fakeEngine(), overrides: Parameters<typeof settings>[0] = {}) {
  const value = await runTool(tool(name), input, { settings: settings(overrides), transport: engine.transport });
  return { value: value as any, engine };
}

describe("status", () => {
  test("reports the engine, the token, the scenes and the components", async () => {
    const { value, engine } = await call("status");
    expect(value.engine).toMatchObject({ url: "http://127.0.0.1:8080", local: true, access: "allowed", blockedReason: null });
    expect(value.health).toEqual({ reachable: true, ok: true, detail: "ok" });
    expect(value.admin.tokenAccepted).toBe(true);
    expect(value.scenes).toMatchObject({ source: "push", functions: 5, tables: 1, deployInProgress: false });
    expect(value.components).toEqual([{ name: "members", package: "@vitral-dev/members", version: "1.0.0", mode: "library" }]);
    expect(value.credentials).toEqual({ adminToken: true, metricsToken: true, serverKey: true });
    expect(engine.seen.map((s) => s.route)).toEqual(["/health", "/admin/functions", "/admin/components"]);
    // /health is called without a credential.
    expect(engine.seen[0]!.headers.authorization).toBeUndefined();
  });

  test("a rejected token, a missing token and an unreachable engine are reported, not thrown", async () => {
    const rejected = await call("status", {}, fakeEngine({ adminToken: "another-admin-token-0123456789" }));
    expect(rejected.value.admin).toMatchObject({ tokenAccepted: false });
    expect(rejected.value.scenes).toBeNull();

    const none = await call("status", {}, fakeEngine(), { token: undefined as unknown as string });
    expect(none.value.admin.tokenAccepted).toBeNull();
    expect(none.value.admin.detail).toContain("VITRAL_ADMIN_TOKEN");
    expect(none.value.credentials.adminToken).toBe(false);

    const engine = fakeEngine();
    engine.down.value = true;
    const down = await call("status", {}, engine);
    expect(down.value.health).toMatchObject({ reachable: false });
    expect(down.value.health.detail).toContain("cannot reach the engine");
    expect(down.value.admin).toBeNull();
  });

  test("an engine with the admin routes off", async () => {
    const engine = fakeEngine();
    engine.override.set("GET /admin/functions", { status: 404, body: "" });
    const { value } = await call("status", {}, engine);
    expect(value.admin.tokenAccepted).toBeNull();
    expect(value.admin.detail).toContain("admin routes are off");
  });
});

describe("tables", () => {
  test("lists tables with columns, filter operators and indexes", async () => {
    const { value } = await call("tables");
    expect(value.tables.map((t: any) => t.name)).toEqual(["notes", "orders"]);
    const notes = value.tables[0];
    expect(notes).toMatchObject({ declared: true, strict: true, estimatedRows: 4, indexes: [{ name: "by_tenant", fields: ["tenantId"] }] });
    expect(notes.columns[2]).toEqual({
      name: "text",
      type: "text",
      kind: "string",
      refTable: null,
      optional: false,
      system: false,
      sortable: true,
      filterOps: ["eq", "contains"],
    });
  });

  test("one table, and an unknown one", async () => {
    const { value } = await call("tables", { table: "notes" });
    expect(value.tables).toHaveLength(1);
    await expect(call("tables", { table: "nope" })).rejects.toThrow(/no table named "nope"/);
  });
});

describe("data and query", () => {
  test("data returns rows as plain objects and a cursor", async () => {
    const { value, engine } = await call("data", { table: "notes" });
    expect(value.columns).toEqual(["id", "tenantId", "text", "n", "big"]);
    expect(value.rows[0]).toEqual({ id: "n1", tenantId: "t1", text: "hello", n: 3, big: { a: 1 } });
    expect(value.rows[1].text).toEqual({ truncated: true, preview: "xxxx", bytes: 20000 });
    expect(value.rows[1].n).toBe(1.5);
    expect(value.rows[2].big).toEqual({ masked: "email", preview: "a•••@e•••.com" });
    expect(value.nextCursor).toBe("c2");
    const sent = engine.seen[0]!;
    expect(sent).toMatchObject({ method: "POST", route: "/admin/data/tables/notes/rows" });
    expect(sent.body).toEqual({ filters: [], limit: 50 });
  });

  test("the next page, with a number that would lose digits kept as text", async () => {
    const { value, engine } = await call("data", { table: "notes", cursor: "c2", limit: 100, tenant: "t1", columns: ["text"] });
    expect(value.rows).toEqual([{ id: "n4", tenantId: "t1", text: "last", n: "12345678901234567890", big: null }]);
    expect(value.nextCursor).toBeNull();
    expect(engine.seen[0]!.body).toEqual({ filters: [], limit: 100, cursor: "c2", tenantId: "t1", columns: ["text"] });
  });

  test("only the engine's page sizes are accepted", async () => {
    await expect(call("data", { table: "notes", limit: 77 })).rejects.toBeInstanceOf(InputError);
    await expect(call("data", {})).rejects.toThrow(/table/);
  });

  test("an unknown table is the engine's error, with its code", async () => {
    const err = await call("data", { table: "nope" }).catch((e) => e);
    expect(err).toBeInstanceOf(ToolError);
    expect(err.message).toBe("HTTP 404 unknown_table: unknown table");
    expect(err.code).toBe("unknown_table");
  });

  test("query sends filters, sort and a count, and nothing else", async () => {
    const { value, engine } = await call("query", {
      table: "notes",
      filters: [
        { column: "text", op: "contains", value: "hel" },
        { column: "id", op: "in", value: ["n1", "n2"] },
        { column: "n", op: "is_null" },
      ],
      sort: { column: "n", dir: "desc" },
      count: "exact",
      limit: 250,
    });
    expect(value.count).toEqual({ value: 4, exact: true, capped: false });
    expect(engine.seen.map((s) => `${s.method} ${s.route}`)).toEqual([
      "POST /admin/data/tables/notes/rows",
      "POST /admin/data/tables/notes/count",
    ]);
    expect(engine.seen[0]!.body).toEqual({
      filters: [
        { column: "text", op: "contains", value: "hel" },
        { column: "id", op: "in", value: ["n1", "n2"] },
        { column: "n", op: "is_null" },
      ],
      limit: 250,
      sort: { column: "n", dir: "desc" },
    });
    expect(engine.seen[1]!.body).toEqual({ filters: (engine.seen[0]!.body as any).filters, mode: "exact" });
  });

  test("query refuses what the engine would: filters without a value, a value on a nullary op, SQL-like ops", async () => {
    await expect(call("query", { table: "notes", filters: [{ column: "n", op: "eq" }] })).rejects.toThrow(/needs a value/);
    await expect(call("query", { table: "notes", filters: [{ column: "n", op: "is_null", value: 1 }] })).rejects.toThrow(/takes no value/);
    await expect(call("query", { table: "notes", filters: [{ column: "n", op: "in", value: "x" }] })).rejects.toThrow(/list/);
    await expect(call("query", { table: "notes", filters: [{ column: "n", op: "like", value: "%" }] })).rejects.toBeInstanceOf(InputError);
    await expect(call("query", { table: "notes", sql: "select 1" })).resolves.toBeDefined(); // unknown keys are dropped, not forwarded
    const many = Array.from({ length: 11 }, () => ({ column: "n", op: "is_null" }));
    await expect(call("query", { table: "notes", filters: many })).rejects.toBeInstanceOf(InputError);
  });

  test("unknown input keys never reach the engine", async () => {
    const { engine } = await call("query", { table: "notes", sql: "drop table notes", writes: [{ op: "delete" }] });
    expect(JSON.stringify(engine.seen[0]!.body)).not.toContain("drop");
    expect(Object.keys(engine.seen[0]!.body as object).sort()).toEqual(["filters", "limit"]);
  });

  test("cell and flag parsing helpers", () => {
    expect(plainCell({ t: "num", v: "007" })).toBe("007");
    expect(plainCell({ t: "num", v: "-2.50" })).toBe("-2.50");
    expect(plainCell(null)).toBeNull();
    expect(plainCell(true)).toBe(true);
    expect(parseFilter("status:eq:open")).toEqual({ column: "status", op: "eq", value: "open" });
    expect(parseFilter("url:eq:http://x:80/a")).toEqual({ column: "url", op: "eq", value: "http://x:80/a" });
    expect(parseFilter("id:in:[\"a\",\"b\"]")).toEqual({ column: "id", op: "in", value: ["a", "b"] });
    expect(parseFilter("deletedAt:is_null")).toEqual({ column: "deletedAt", op: "is_null" });
    expect(() => parseFilter("x")).toThrow(/column:op/);
    expect(() => parseFilter("x:like:1")).toThrow(/op one of/);
    expect(() => parseFilter("id:in:a,b")).toThrow(/JSON list/);
    expect(parseSort("createdAt:desc")).toEqual({ column: "createdAt", dir: "desc" });
    expect(parseSort("createdAt")).toEqual({ column: "createdAt", dir: "asc" });
    expect(() => parseSort("createdAt:up")).toThrow(/column:asc/);
  });
});

describe("functions and run", () => {
  test("lists functions with their types", async () => {
    const { value } = await call("functions");
    expect(value.deploy).toMatchObject({ source: "push", deployInProgress: false, lastError: null });
    const byName = Object.fromEntries(value.functions.map((f: any) => [f.name, f]));
    expect(byName.listNotes).toMatchObject({
      unit: "app",
      kind: "query",
      visibility: "public",
      access: "public",
      args: "{ tenantId: string; limit?: number | null; }",
      returns: 'Array<{ id: Id<"notes">; text: string; }>',
    });
    // A literal with a comma inside a string does not split the arguments.
    expect(byName.addNote.args).toBe('{ text: string; tag: ("a,b") | ("c"); }');
    expect(byName.addNote.returns).toBe('Id<"notes">');
    expect(byName.cleanup.args).toBeNull();
    expect(value.tables).toEqual(["notes"]);
  });

  test("filters by kind, unit and visibility", async () => {
    expect((await call("functions", { kind: "mutation" })).value.functions.map((f: any) => f.name)).toEqual(["addNote", "cleanup"]);
    expect((await call("functions", { visibility: "http" })).value.functions.map((f: any) => f.name)).toEqual(["http:/hook"]);
    expect((await call("functions", { unit: "members" })).value.functions).toEqual([]);
  });

  test("type text parsing", () => {
    expect(splitTypeArgs('{ a: "x,y"; }, Array<{ b: number; }>')).toEqual(['{ a: "x,y"; }', "Array<{ b: number; }>"]);
    expect(splitTypeArgs("nothing")).toBeNull();
    expect(parseApiTypes("not an api").size).toBe(0);
    expect(parseApiTypes('  "a\\"b": FunctionRef<"query", {  }, null>;').get('a"b')).toEqual({ args: "{  }", returns: "null" });
  });

  test("run calls a query through /api/query with the server key, not the admin token", async () => {
    const { value, engine } = await call("run", { function: "listNotes", args: { tenantId: "t1" } });
    expect(value).toEqual({ function: "listNotes", kind: "query", value: [{ id: "n1", text: "hello" }], commit: 7, replayed: false, logLines: [] });
    const api = engine.seen.find((s) => s.route === "/api/query")!;
    expect(api.headers.authorization).toBe(`Bearer ${KEY}`);
    expect(api.body).toEqual({ path: "listNotes", args: { tenantId: "t1" }, format: "json" });
    // The admin token goes to /admin only.
    for (const s of engine.seen) {
      if (s.route.startsWith("/api/")) expect(s.headers.authorization).toBe(`Bearer ${KEY}`);
      else expect(s.headers.authorization).not.toBe(`Bearer ${KEY}`);
    }
  });

  test("run calls a mutation with an idempotency key", async () => {
    const { value, engine } = await call("run", { function: "addNote", args: { text: "x" }, idempotencyKey: "k1" });
    expect(value).toMatchObject({ kind: "mutation", value: "n2", commit: 8, replayed: true, logLines: ["console: added"] });
    const sent = engine.seen.find((s) => s.route === "/api/mutation")!;
    expect(sent.body).toEqual({ path: "addNote", args: { text: "x" }, format: "json", idempotencyKey: "k1" });
  });

  test("run refuses actions, internal functions and unknown names without calling /api", async () => {
    for (const [name, pattern] of [
      ["sendMail", /is an action.*this tool does not call actions/],
      ["cleanup", /is internal/],
      ["http:/hook", /is http/],
      ["missing", /no function named "missing"/],
    ] as const) {
      const engine = fakeEngine();
      await expect(call("run", { function: name }, engine)).rejects.toThrow(pattern);
      expect(engine.seen.some((s) => s.route.startsWith("/api/"))).toBe(false);
    }
    await expect(call("run", { function: "listNotes", idempotencyKey: "k1" })).rejects.toThrow(/only applies to a mutation/);
    await expect(call("run", { function: "addNote", idempotencyKey: "bad key" })).rejects.toBeInstanceOf(InputError);
  });

  test("run without a server key says so before any request", async () => {
    const engine = fakeEngine();
    const err = await call("run", { function: "listNotes" }, engine, { key: undefined as unknown as string }).catch((e) => e);
    expect(err).toBeInstanceOf(MissingCredentialError);
    expect(err.message).toContain("VITRAL_KEY");
    expect(err.message).toContain("never the admin token");
    expect(engine.seen).toEqual([]);
  });

  test("a function error is the engine's message", async () => {
    const engine = fakeEngine();
    engine.override.set("POST /api/query", { status: 400, body: { status: "error", errorMessage: "text is required", logLines: [] } });
    await expect(call("run", { function: "listNotes" }, engine)).rejects.toThrow("HTTP 400: text is required");
  });
});

describe("logs and metrics", () => {
  test("logs pass the filters as the ops CLI names them", async () => {
    const { value, engine } = await call("logs", { function: "addNote", tenant: "t1", level: "warn", since: "2h", limit: 20, after: 5 });
    const sent = engine.seen[0]!;
    expect(sent.route).toBe("/admin/logs");
    expect(Object.fromEntries(sent.query)).toEqual({ function: "addNote", tenant: "t1", level: "warn", since: "2h", limit: "20", after: "5" });
    expect(value.logs).toHaveLength(2);
    expect(value.logs[1]).toMatchObject({ id: 12, level: "error", function: "listNotes", tenant: null, ok: false });
    expect(value.lastId).toBe(12);
  });

  test("logs default to 100 lines and reject a bad level or limit", async () => {
    const { engine } = await call("logs");
    expect(Object.fromEntries(engine.seen[0]!.query)).toEqual({ limit: "100" });
    await expect(call("logs", { level: "trace" })).rejects.toBeInstanceOf(InputError);
    await expect(call("logs", { limit: 5000 })).rejects.toBeInstanceOf(InputError);
  });

  test("metrics uses the metrics token, not the admin token", async () => {
    const { value, engine } = await call("metrics");
    expect(value.metrics.jobs_pending).toBe(2);
    expect(engine.seen[0]!.headers.authorization).toBe("Bearer metrics-token-for-tool-tests-0123456789");
    expect(flattenMetrics(value.metrics)).toEqual([
      ["client.db_acquire", "count 3, p50 0.5 ms, p99 1 ms, max 0.8 ms"],
      ["jobs_pending", "2"],
    ]);
  });

  test("metrics without the token is a clear message and sends nothing", async () => {
    const engine = fakeEngine();
    const err = await call("metrics", {}, engine, { metricsToken: undefined as unknown as string }).catch((e) => e);
    expect(err).toBeInstanceOf(MissingCredentialError);
    expect(err.message).toContain("VITRAL_METRICS_TOKEN");
    expect(err.message).toContain("not the admin token");
    expect(engine.seen).toEqual([]);
  });

  test("metrics against an engine without the route, or with another token", async () => {
    await expect(call("metrics", {}, fakeEngine({ metricsToken: null }))).rejects.toThrow(/\/metrics is off.*VITRAL_METRICS_TOKEN/s);
    await expect(call("metrics", {}, fakeEngine({ metricsToken: "someone-elses-metrics-token-0123" }))).rejects.toThrow(/rejected the metrics token/);
  });
});

describe("env", () => {
  test("env_list shows names and sources, never values", async () => {
    const { value } = await call("env_list");
    expect(value.vars).toEqual([
      { name: "ACME_API_KEY", source: "table", updatedAt: "2026-12-01T09:00:00+00:00" },
      { name: "LOG_LEVEL", source: "container", updatedAt: null },
    ]);
    expect(JSON.stringify(value)).not.toContain(ENV_SECRET);
  });

  test("env_get masks the value: no character, only the length", async () => {
    const { value } = await call("env_get", { name: "ACME_API_KEY" });
    expect(value).toEqual({ name: "ACME_API_KEY", source: "table", value: "••••", length: ENV_SECRET.length, revealed: false });
    expect(JSON.stringify(value)).not.toContain(ENV_SECRET.slice(0, 3));
  });

  test("env_get shows the value only with --reveal-env-values on a local engine", async () => {
    const shown = await call("env_get", { name: "ACME_API_KEY" }, fakeEngine(), { policy: { revealEnvValues: true } });
    expect(shown.value).toMatchObject({ value: ENV_SECRET, revealed: true });
  });

  test("env_get of a name that is not set, and of an invalid name", async () => {
    await expect(call("env_get", { name: "NOPE" })).rejects.toThrow("NOPE is not set");
    const engine = fakeEngine();
    await expect(call("env_get", { name: "../admin/keys" }, engine)).rejects.toBeInstanceOf(InputError);
    await expect(call("env_get", { name: "1ABC" }, engine)).rejects.toBeInstanceOf(InputError);
    expect(engine.seen).toEqual([]);
  });

  test("env_get and env_remove say the admin routes are off when the 404 has no message", async () => {
    const engine = fakeEngine();
    engine.override.set("GET /admin/env/ACME_API_KEY", { status: 404, body: "" });
    engine.override.set("DELETE /admin/env/ACME_API_KEY", { status: 404, body: "" });
    const got = await call("env_get", { name: "ACME_API_KEY" }, engine).catch((e) => e);
    expect(got).toBeInstanceOf(ToolError);
    expect(got.message).toContain("VITRAL_ADMIN_TOKEN (16+ characters)");
    expect(got.message).not.toContain("is not set");
    const removed = await call("env_remove", { name: "ACME_API_KEY" }, engine).catch((e) => e);
    expect(removed).toBeInstanceOf(ToolError);
    expect(removed.message).toContain("VITRAL_ADMIN_TOKEN (16+ characters)");
    expect(removed.message).not.toContain("not in the engine's table");
  });

  test("env_set puts the value and never echoes it", async () => {
    const { value, engine } = await call("env_set", { name: "NEW_ONE", value: "brand-new-secret-value" });
    expect(value).toEqual({ name: "NEW_ONE", set: true });
    expect(engine.seen[0]).toMatchObject({ method: "PUT", route: "/admin/env/NEW_ONE", body: { value: "brand-new-secret-value" } });
    expect(engine.env.get("NEW_ONE")).toEqual({ value: "brand-new-secret-value", source: "table" });
  });

  test("env_remove removes from the table; a container variable cannot be removed", async () => {
    const { value, engine } = await call("env_remove", { name: "ACME_API_KEY" });
    expect(value).toEqual({ name: "ACME_API_KEY", removed: true });
    expect(engine.env.has("ACME_API_KEY")).toBe(false);
    await expect(call("env_remove", { name: "LOG_LEVEL" })).rejects.toThrow(/not in the engine's table/);
  });
});

describe("keys_list", () => {
  test("lists keys without a prefix, a hash or a secret", async () => {
    const { value } = await call("keys_list");
    expect(value.keys).toEqual([
      { id: "k1", name: "ci", project: "p", tenant: "*", createdAt: "2026-11-01T00:00:00Z", revokedAt: null, lastUsedAt: null, active: true },
      { id: "k2", name: "old", project: "p", tenant: "t1", createdAt: "2026-10-01T00:00:00Z", revokedAt: "2026-11-02T00:00:00Z", lastUsedAt: "2026-10-30T00:00:00Z", active: false },
    ]);
    const text = JSON.stringify(value);
    expect(text).not.toContain("deadbeef");
    expect(text).not.toContain("prefix");
  });

  test("is unchanged by the opt-in: same rows with key management on", async () => {
    const off = await call("keys_list");
    const on = await call("keys_list", {}, fakeEngine(), { policy: { allowKeyManagement: true } });
    expect(on.value).toEqual(off.value);
  });
});

const ON = { policy: { allowKeyManagement: true } };

describe("keys_create", () => {
  test("sends POST /admin/keys with {name} and returns the plaintext once, in `key`", async () => {
    const { value, engine } = await call("keys_create", { name: "deploy-bot" }, fakeEngine(), ON);
    expect(engine.seen).toHaveLength(1);
    expect(engine.seen[0]).toMatchObject({ method: "POST", route: "/admin/keys", body: { name: "deploy-bot" } });
    expect(engine.seen[0]!.headers.authorization).toBe(`Bearer ${TOKEN}`);
    // The key is in the result as the engine sent it, not "[redacted]": it is not added to ctx.secrets on success.
    expect(value).toEqual({ id: "k3", name: "deploy-bot", tenant: "*", key: NEW_KEY });
    // No prefix, no hash, nothing else of the engine's answer.
    expect(JSON.stringify(value)).not.toContain("prefix");
    expect(JSON.stringify(value)).not.toContain("[redacted]");
  });

  test("sends {name, tenant} for a tenant key, and the new key shows up in the list without its secret", async () => {
    const engine = fakeEngine();
    const { value } = await call("keys_create", { name: "acme-ci", tenant: "acme" }, engine, ON);
    expect(engine.seen[0]!.body).toEqual({ name: "acme-ci", tenant: "acme" });
    expect(value).toMatchObject({ name: "acme-ci", tenant: "acme", key: NEW_KEY });
    const listed = (await call("keys_list", {}, engine)).value;
    expect(listed.keys.map((k: { name: string }) => k.name)).toEqual(["ci", "old", "acme-ci"]);
    expect(JSON.stringify(listed)).not.toContain(NEW_KEY);
  });

  test("a bad name or tenant is refused before anything is sent", async () => {
    const engine = fakeEngine();
    for (const input of [{}, { name: "" }, { name: "has space" }, { name: "x".repeat(65) }, { name: "ok", tenant: "" }, { name: "ok", tenant: "no/slash" }, { name: "ok", tenant: "t".repeat(65) }, { name: 5 }]) {
      const err = await call("keys_create", input, engine, ON).catch((e) => e);
      expect({ input, error: err instanceof InputError }).toEqual({ input, error: true });
      expect(err.message).not.toContain(NEW_KEY);
    }
    expect(engine.seen).toEqual([]);
    // An unknown field is dropped, as for every tool, and never forwarded.
    await call("keys_create", { name: "ok", extra: 1 }, engine, ON);
    expect(engine.seen.map((s) => s.body)).toEqual([{ name: "ok" }]);
  });

  test("a taken name (409) and an engine's refusal (400) are mapped clearly, with no key anywhere", async () => {
    const engine = fakeEngine();
    const taken = await call("keys_create", { name: "ci" }, engine, ON).catch((e) => e);
    expect(taken).toBeInstanceOf(ToolError);
    expect(taken.status).toBe(409);
    expect(taken.message).toContain('a key named "ci" is already active');
    engine.override.set("POST /admin/keys", { status: 400, body: { error: "invalid name" } });
    const refused = await call("keys_create", { name: "fine" }, engine, ON).catch((e) => e);
    expect(refused.status).toBe(400);
    expect(refused.message).toContain("the engine refused the name or tenant: invalid name");
    engine.override.set("POST /admin/keys", { status: 413, body: { error: "body too large" } });
    const big = await call("keys_create", { name: "fine" }, engine, ON).catch((e) => e);
    expect(big.status).toBe(413);
    for (const err of [taken, refused, big]) expect(`${err.message}\n${err.stack}`).not.toContain(NEW_KEY);
  });

  test("a rejected admin token and a missing one fail without a key", async () => {
    const rejected = await call("keys_create", { name: "a" }, fakeEngine({ adminToken: "another-admin-token-0123456789" }), ON).catch((e) => e);
    expect(rejected.status).toBe(401);
    expect(rejected.message).toContain("rejected the admin token");
    const engine = fakeEngine();
    const none = await call("keys_create", { name: "a" }, engine, { ...ON, token: undefined as unknown as string }).catch((e) => e);
    expect(none).toBeInstanceOf(MissingCredentialError);
    expect(engine.seen).toEqual([]);
  });

  test("a 201 that is rejected afterwards never puts the key in the message, the stack or the scrubbed context", async () => {
    const KEY2 = NEW_KEY;
    const bodies: [string, unknown][] = [
      ["not an object", [KEY2]],
      ["no id", { name: "a", prefix: "vtk_fake", key: KEY2 }],
      ["an empty id", { id: "", name: "a", key: KEY2 }],
      ["no key", { id: "k9", name: "a", prefix: "vtk_fake" }],
      ["a key that is not a string", { id: "k9", name: "a", key: { value: KEY2 } }],
      ["another name", { id: "k9", name: KEY2, key: KEY2 }],
      ["another name, longer than a name", { id: "k9", name: `${KEY2}${KEY2}`, key: KEY2 }],
      ["text, not JSON", `created: ${KEY2}`],
    ];
    for (const [why, body] of bodies) {
      const engine = fakeEngine();
      engine.override.set("POST /admin/keys", { status: 201, body });
      const err = await call("keys_create", { name: "a" }, engine, ON).catch((e) => e);
      expect({ why, isError: err instanceof ToolError }).toEqual({ why, isError: true });
      expect({ why, text: `${err.message}\n${err.stack}` }).toEqual({ why, text: expect.not.stringContaining(KEY2) });
    }
  });

  test("when the engine echoes the key as the name, the error does not repeat the name, nor any 60- or 64-character prefix of the key", async () => {
    const engine = fakeEngine();
    expect(NEW_KEY).toHaveLength(68);
    engine.override.set("POST /admin/keys", { status: 201, body: { id: "k9", name: NEW_KEY, key: NEW_KEY } });
    const err = await call("keys_create", { name: "a" }, engine, ON).catch((e) => e);
    expect(err).toBeInstanceOf(ToolError);
    expect(err.message).toContain("a different name");
    expect(err.message).toContain("keys_list");
    for (const text of [err.message, err.stack]) {
      expect(text).not.toContain(NEW_KEY);
      expect(text).not.toContain(NEW_KEY.slice(0, 64));
      expect(text).not.toContain(NEW_KEY.slice(0, 60));
    }
  });

  test("a transport failure after the request was sent says the key may exist; a 409 and a 400 do not", async () => {
    const engine = fakeEngine();
    engine.down.value = true;
    const lost = await call("keys_create", { name: "a" }, engine, ON).catch((e) => e);
    expect(lost).toBeInstanceOf(ToolError);
    expect(lost.status).toBe(0);
    expect(lost.message).toContain("cannot reach the engine at http://127.0.0.1:8080: connect ECONNREFUSED");
    expect(lost.message).toContain("may have been created");
    expect(lost.message).toContain("keys_list");
    expect(lost.message).toContain("keys_revoke");
    const live = fakeEngine();
    const taken = await call("keys_create", { name: "ci" }, live, ON).catch((e) => e);
    live.override.set("POST /admin/keys", { status: 400, body: { error: "invalid name" } });
    const refused = await call("keys_create", { name: "fine" }, live, ON).catch((e) => e);
    for (const err of [taken, refused]) expect(err.message).not.toContain("may have been created");
  });

  test("the plaintext is not put in the environment, and the success result is the only place it appears", async () => {
    const before = JSON.stringify(process.env);
    const engine = fakeEngine();
    const { value } = await call("keys_create", { name: "env-check" }, engine, ON);
    expect(JSON.stringify(process.env)).toBe(before);
    expect(JSON.stringify(process.env)).not.toContain(NEW_KEY);
    expect(engine.seen.map((s) => JSON.stringify(s.body ?? "") + s.route).join("\n")).not.toContain(NEW_KEY);
    expect(value.key).toBe(NEW_KEY);
  });

  test("the CLI text shows the key once and says it will not be shown again", async () => {
    const { value } = await call("keys_create", { name: "once" }, fakeEngine(), ON);
    const text = tool("keys_create").format(value);
    expect(text.split(NEW_KEY)).toHaveLength(2);
    expect(text).toContain(`key: ${NEW_KEY}`);
    expect(text).toContain("only time the key is shown");
    expect(text).toContain("vitral keys revoke once");
  });
});

describe("keys_revoke", () => {
  test("sends DELETE /admin/keys/<name> and returns the list-shaped metadata, with no prefix, hash or key", async () => {
    const { value, engine } = await call("keys_revoke", { nameOrId: "ci" }, fakeEngine(), ON);
    expect(engine.seen).toHaveLength(1);
    expect(engine.seen[0]).toMatchObject({ method: "DELETE", route: "/admin/keys/ci" });
    expect(engine.seen[0]!.headers.authorization).toBe(`Bearer ${TOKEN}`);
    expect(value).toEqual({ id: "k1", name: "ci", project: "p", tenant: "*", createdAt: "2026-11-01T00:00:00Z", revokedAt: "2026-12-02T01:00:00Z", lastUsedAt: null, active: false });
    expect(JSON.stringify(value)).not.toContain("prefix");
    expect(JSON.stringify(value)).not.toContain("deadbeef");
    expect(tool("keys_revoke").format(value)).toContain("cannot be undone");
  });

  test("by id; revoking again by id does not change the date", async () => {
    const engine = fakeEngine();
    const first = (await call("keys_revoke", { nameOrId: "k1" }, engine, ON)).value;
    const again = (await call("keys_revoke", { nameOrId: "k1" }, engine, ON)).value;
    expect(first.revokedAt).toBe(again.revokedAt);
    expect(engine.seen.map((s) => s.route)).toEqual(["/admin/keys/k1", "/admin/keys/k1"]);
    // An id of a key revoked long ago answers with its own date.
    expect((await call("keys_revoke", { nameOrId: "k2" }, engine, ON)).value.revokedAt).toBe("2026-11-02T00:00:00Z");
  });

  test("a name with dots, dashes and underscores is sent as it is; the path is percent-encoded", async () => {
    const engine = fakeEngine();
    engine.keys.push({ id: "k7", project: "p", name: "a.b-c_D9", prefix: "vtk_x", tenant: "*", createdAt: null, revokedAt: null, lastUsedAt: null });
    await call("keys_revoke", { nameOrId: "a.b-c_D9" }, engine, ON);
    expect(engine.seen[0]!.route).toBe("/admin/keys/a.b-c_D9");
    expect(encodeURIComponent("a.b-c_D9")).toBe("a.b-c_D9");
  });

  test("404 and 409 are mapped clearly", async () => {
    const engine = fakeEngine();
    const missing = await call("keys_revoke", { nameOrId: "ghost" }, engine, ON).catch((e) => e);
    expect(missing).toBeInstanceOf(ToolError);
    expect(missing.status).toBe(404);
    expect(missing.message).toBe('no key has the name or id "ghost" (keys_list shows them)');
    // One key's id is another active key's name.
    engine.keys.push({ id: "k5", project: "p", name: "k1", prefix: "vtk_y", tenant: "*", createdAt: null, revokedAt: null, lastUsedAt: null });
    const ambiguous = await call("keys_revoke", { nameOrId: "k1" }, engine, ON).catch((e) => e);
    expect(ambiguous.status).toBe(409);
    expect(ambiguous.message).toContain("is ambiguous");
    expect(ambiguous.message).toContain("revoke by id");
    // An unmounted route (404 with no message) is not "no such key".
    engine.override.set("DELETE /admin/keys/x", { status: 404, body: "" });
    const off = await call("keys_revoke", { nameOrId: "x" }, engine, ON).catch((e) => e);
    expect(off.message).toContain("VITRAL_ADMIN_TOKEN");
  });

  test("refuses ., .., an empty value, a path, an over-long value and a key itself, before any URL is built", async () => {
    const engine = fakeEngine();
    const cut = `vtk_${"0f".repeat(16)}`;
    for (const nameOrId of [".", "..", "", "a/b", "../keys", "a b", "%2e%2e", "a%2Fb", "a?x=1", "x".repeat(65), KEY, `vak_${"ab".repeat(32)}`, cut, `vak_${"ab".repeat(16)}`, `vtk_${"0f".repeat(4)}`, `vak_${"AB".repeat(5)}`, "name\n"]) {
      const err = await call("keys_revoke", { nameOrId }, engine, ON).catch((e) => e);
      const shown = nameOrId.length > 20 ? "(long)" : nameOrId;
      expect({ nameOrId: shown, error: err instanceof InputError }).toEqual({ nameOrId: shown, error: true });
      // The message never repeats what was given (it might be a key).
      if (nameOrId.length > 5) expect(err.message).not.toContain(nameOrId);
    }
    expect((await call("keys_revoke", {}, engine, ON).catch((e) => e)) instanceof InputError).toBe(true);
    expect(engine.seen).toEqual([]);
    // A name that merely starts with vtk_ is a name.
    const named = await call("keys_revoke", { nameOrId: "vtk_ci" }, engine, ON).catch((e) => e);
    expect(named.status).toBe(404);
    // So does a short hex tail (under 8 characters) after the prefix.
    const short = await call("keys_revoke", { nameOrId: "vtk_abc1234" }, engine, ON).catch((e) => e);
    expect(short.status).toBe(404);
  });
});

describe("the key tools with the opt-in off", () => {
  test("neither runs, and nothing reaches the engine", async () => {
    for (const [name, input] of [["keys_create", { name: "a" }], ["keys_revoke", { nameOrId: "ci" }]] as const) {
      const engine = fakeEngine();
      const err = await call(name, input, engine).catch((e) => e);
      expect(err).toBeInstanceOf(SafetyError);
      expect(err.message).toContain("VITRAL_ALLOW_KEY_MANAGEMENT");
      expect(engine.seen).toEqual([]);
    }
  });
});

describe("engine errors", () => {
  test("a rejected admin token is explained, and the token is not in the message", async () => {
    const err = await call("tables", {}, fakeEngine({ adminToken: "another-admin-token-0123456789" })).catch((e) => e);
    expect(err).toBeInstanceOf(ToolError);
    expect(err.status).toBe(401);
    expect(err.message).toContain("rejected the admin token");
  });

  test("admin routes that are off", async () => {
    const engine = fakeEngine();
    engine.override.set("GET /admin/env", { status: 404, body: "" });
    await expect(call("env_list", {}, engine)).rejects.toThrow(/VITRAL_ADMIN_TOKEN \(16\+ characters\)/);
  });

  test("an unreachable engine", async () => {
    const engine = fakeEngine();
    engine.down.value = true;
    const err = await call("tables", {}, engine).catch((e) => e);
    expect(err).toBeInstanceOf(ToolError);
    expect(err.status).toBe(0);
    expect(err.message).toBe("cannot reach the engine at http://127.0.0.1:8080: connect ECONNREFUSED");
  });

  test("a missing admin token is a usage error", async () => {
    const engine = fakeEngine();
    const err = await call("tables", {}, engine, { token: undefined as unknown as string }).catch((e) => e);
    expect(err).toBeInstanceOf(MissingCredentialError);
    expect(err.message).toContain("VITRAL_ADMIN_TOKEN");
    expect(engine.seen).toEqual([]);
  });
});
