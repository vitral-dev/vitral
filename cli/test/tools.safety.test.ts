import { describe, expect, test } from "bun:test";

import { UsageError } from "../src/config.ts";
import { EngineApi, ROUTES } from "../src/tools/engine-api.ts";
import { InputError, MissingCredentialError, SafetyError, ToolError } from "../src/tools/errors.ts";
import { runTool, settingsFrom, startupWarnings, TOOL_NAMES, TOOLS } from "../src/tools/index.ts";
import { isLocalUrl } from "../src/tools/locality.ts";
import { authorize, DEFAULT_POLICY, isDisabled, type Policy } from "../src/tools/safety.ts";
import { scrubMessage, scrubValue } from "../src/tools/secrets.ts";
import { ENV_SECRET, fakeEngine, KEY, LOCAL, METRICS_TOKEN, REMOTE, settings, TOKEN } from "./fake-engine.ts";

/** What each tool needs to run at all, so the matrix can call every one. */
const INPUTS: Record<string, unknown> = {
  status: {},
  tables: {},
  data: { table: "notes" },
  query: { table: "notes" },
  functions: {},
  run: { function: "listNotes" },
  logs: {},
  metrics: {},
  env_list: {},
  env_get: { name: "ACME_API_KEY" },
  env_set: { name: "NEW_ONE", value: "brand-new-secret-value" },
  env_remove: { name: "ACME_API_KEY" },
  keys_list: {},
};

/** The expectation, written out by hand from the rules in the brief, not derived from `authorize`. */
const READS_DATA = new Set(["data", "query", "run", "logs"]);

const flags = (p: Partial<Policy>): Partial<Policy> => p;
const NONE = flags({});
const DANGEROUS = flags({ dangerouslyAllowRemoteEngine: true });
const DATA_ONLY = flags({ allowRemoteData: true });
const BOTH = flags({ dangerouslyAllowRemoteEngine: true, allowRemoteData: true });

async function outcome(name: string, url: string, policy: Partial<Policy>) {
  const engine = fakeEngine();
  const tool = TOOLS.find((t) => t.name === name)!;
  try {
    await runTool(tool, INPUTS[name], { settings: settings({ url, policy }), transport: engine.transport });
    return { ran: true, error: null as Error | null, engine };
  } catch (err) {
    return { ran: false, error: err as Error, engine };
  }
}

describe("the safety matrix", () => {
  test("every tool has an input here", () => {
    expect(Object.keys(INPUTS).sort()).toEqual([...TOOL_NAMES].sort());
  });

  test("a local engine: everything runs with no flag", async () => {
    for (const name of TOOL_NAMES) {
      const r = await outcome(name, LOCAL, NONE);
      expect(r.error?.message ?? "").toBe("");
      expect(r.ran).toBe(true);
    }
  });

  test("a remote engine with no flag: every tool is blocked and nothing is sent", async () => {
    for (const name of TOOL_NAMES) {
      const r = await outcome(name, REMOTE, NONE);
      if (name === "status") {
        // status runs, but offline: it explains the block.
        expect(r.ran).toBe(true);
        expect(r.engine.seen).toEqual([]);
        continue;
      }
      expect(r.ran).toBe(false);
      expect(r.error).toBeInstanceOf(SafetyError);
      expect(r.error!.message).toContain("--dangerously-allow-remote-engine");
      expect(r.engine.seen).toEqual([]);
    }
  });

  test("--allow-remote-data alone does not unblock a remote engine", async () => {
    for (const name of TOOL_NAMES.filter((n) => n !== "status")) {
      const r = await outcome(name, REMOTE, DATA_ONLY);
      expect(r.ran).toBe(false);
      expect(r.engine.seen).toEqual([]);
    }
  });

  test("--dangerously-allow-remote-engine alone: tools that read data stay blocked, the rest run", async () => {
    for (const name of TOOL_NAMES) {
      const r = await outcome(name, REMOTE, DANGEROUS);
      if (READS_DATA.has(name)) {
        expect(r.ran).toBe(false);
        expect(r.error).toBeInstanceOf(SafetyError);
        expect(r.error!.message).toContain("--allow-remote-data");
        expect(r.engine.seen).toEqual([]);
      } else {
        expect(r.error?.message ?? "").toBe("");
        expect(r.ran).toBe(true);
      }
    }
  });

  test("both flags: everything runs on a remote engine", async () => {
    for (const name of TOOL_NAMES) {
      const r = await outcome(name, REMOTE, BOTH);
      expect(r.error?.message ?? "").toBe("");
      expect(r.ran).toBe(true);
    }
  });

  test("the tools that write are exactly env_set, env_remove and run", () => {
    expect(TOOLS.filter((t) => t.safety.mutates).map((t) => t.name).sort()).toEqual(["env_remove", "env_set", "run"]);
    expect(TOOLS.filter((t) => t.safety.readsData).map((t) => t.name).sort()).toEqual([...READS_DATA].sort());
  });

  test("a remote engine that is allowed still gets the same requests as a local one", async () => {
    const remote = await outcome("env_set", REMOTE, DANGEROUS);
    expect(remote.engine.seen.map((s) => `${s.method} ${s.route}`)).toEqual(["PUT /admin/env/NEW_ONE"]);
  });

  test("status against a blocked engine says why and makes no request", async () => {
    const engine = fakeEngine();
    const status = TOOLS.find((t) => t.name === "status")!;
    const result = (await runTool(status, {}, { settings: settings({ url: REMOTE }), transport: engine.transport })) as any;
    expect(engine.seen).toEqual([]);
    expect(result.engine).toMatchObject({ local: false, access: "blocked", cleartextRemote: false });
    expect(result.engine.blockedReason).toContain("--dangerously-allow-remote-engine");
    expect(result.health).toBeNull();
    expect(result.credentials).toEqual({ adminToken: true, metricsToken: true, serverKey: true });
  });

  test("status warns when a remote engine is reached over http", async () => {
    const engine = fakeEngine();
    const status = TOOLS.find((t) => t.name === "status")!;
    const result = (await runTool(status, {}, {
      settings: settings({ url: "http://engine.example.com", policy: DANGEROUS }),
      transport: engine.transport,
    })) as any;
    expect(result.engine.cleartextRemote).toBe(true);
    expect(result.engine.access).toBe("allowed");
    expect(result.policy).toMatchObject({ dangerouslyAllowRemoteEngine: true, allowRemoteData: false });
  });
});

describe("--disable-tools", () => {
  test("a disabled tool never runs, even on a local engine", async () => {
    for (const name of TOOL_NAMES) {
      const r = await outcome(name, LOCAL, { disabledTools: [name] });
      expect(r.ran).toBe(false);
      expect(r.error).toBeInstanceOf(SafetyError);
      expect(r.error!.message).toContain("disabled");
      expect(r.engine.seen).toEqual([]);
    }
  });

  test("a prefix disables the group, and only the group", () => {
    expect(isDisabled("env_get", ["env"])).toBe(true);
    expect(isDisabled("env_set", ["env_get"])).toBe(false);
    expect(isDisabled("environment", ["env"])).toBe(false);
    expect(isDisabled("keys_list", ["env"])).toBe(false);
    const policy: Policy = { ...DEFAULT_POLICY, disabledTools: ["env"] };
    for (const name of ["env_list", "env_get", "env_set", "env_remove"]) {
      expect(authorize({ name, safety: { mutates: false, readsData: false } }, policy, true).allowed).toBe(false);
    }
  });

  test("--disable-tools with a name no tool has is a usage error, so a typo cannot leave a tool on", () => {
    expect(() => settingsFrom({ "disable-tools": "env_st" }, {})).toThrow(UsageError);
    expect(() => settingsFrom({ "disable-tools": "run,envv" }, {})).toThrow(/unknown tool "envv"/);
    expect(settingsFrom({ "disable-tools": "run, env" }, {}).policy.disabledTools).toEqual(["run", "env"]);
  });
});

describe("--reveal-env-values", () => {
  test("is honored for a local engine only", () => {
    const get = TOOLS.find((t) => t.name === "env_get")!;
    expect(authorize(get, { ...DEFAULT_POLICY, revealEnvValues: true }, true).reveal).toBe(true);
    expect(authorize(get, { ...DEFAULT_POLICY, revealEnvValues: false }, true).reveal).toBe(false);
    expect(authorize(get, { ...BOTH, ...DEFAULT_POLICY, dangerouslyAllowRemoteEngine: true, allowRemoteData: true, revealEnvValues: true }, false).reveal).toBe(false);
    const list = TOOLS.find((t) => t.name === "env_list")!;
    expect(authorize(list, { ...DEFAULT_POLICY, revealEnvValues: true }, true).reveal).toBe(false);
  });

  test("a remote engine returns a masked value even with the flag", async () => {
    const r = await runTool(TOOLS.find((t) => t.name === "env_get")!, { name: "ACME_API_KEY" }, {
      settings: settings({ url: REMOTE, policy: { ...BOTH, revealEnvValues: true } }),
      transport: fakeEngine().transport,
    });
    expect(r).toMatchObject({ value: "••••", revealed: false });
    expect(JSON.stringify(r)).not.toContain(ENV_SECRET);
  });

  test("startup warnings name the flags that were ignored or are risky", () => {
    const warn = (url: string, p: Partial<Policy>) => startupWarnings(settings({ url, policy: p }), "mcp").join("\n");
    expect(warn(REMOTE, NONE)).toContain("every tool is blocked");
    expect(warn(REMOTE, { ...BOTH, revealEnvValues: true })).toContain("--reveal-env-values is ignored");
    expect(warn("http://engine.example.com", DANGEROUS)).toContain("cross the network in clear");
    expect(warn("http://engine.example.com", DANGEROUS)).toContain("--allow-remote-data");
    expect(warn(LOCAL, NONE)).toBe("");
    expect(startupWarnings(settings({ url: REMOTE }), "cli")).toEqual([]);
  });
});

describe("which engine is local", () => {
  test("loopback addresses and localhost are local", () => {
    for (const url of [
      "http://127.0.0.1:8080",
      "http://127.1.2.3",
      "http://localhost:3000",
      "http://LOCALHOST",
      "http://[::1]:8080",
      "http://[::ffff:127.0.0.1]:8080",
    ]) {
      expect(isLocalUrl(url)).toBe(true);
    }
  });

  test("anything else is remote: names, private networks, 0.0.0.0, look-alikes", () => {
    for (const url of [
      "https://engine.example.com",
      "http://10.0.0.5:8080",
      "http://192.168.1.10",
      "http://0.0.0.0:8080",
      "http://127.0.0.1.example.com",
      "http://localhost.example.com",
      "http://notlocalhost",
      "http://dev.localhost:8080",
      "http://localhost.example.com",
      "http://128.0.0.1",
      "http://[::2]",
      "http://[::ffff:10.0.0.1]",
      "http://2130706433.example.com",
    ]) {
      expect(isLocalUrl(url)).toBe(false);
    }
  });

  test("a URL with credentials or a query is refused before locality matters", () => {
    expect(() => settingsFrom({ url: "http://127.0.0.1@evil.example.com" }, {})).toThrow(/credentials/);
    expect(() => settingsFrom({ url: "http://evil.example.com?@127.0.0.1" }, {})).toThrow(/no query/);
  });
});

describe("the engine allow-list", () => {
  const api = (blocked: string | null = null) => new EngineApi(LOCAL, { admin: TOKEN, metrics: METRICS_TOKEN, key: KEY }, fakeEngine().transport, blocked);

  test("data-browser writes, reveal, metrics reset, actions, deploy and key management are unreachable", async () => {
    const forbidden: [string, string][] = [
      ["POST", "/admin/data/tables/notes/writes"],
      ["POST", "/admin/data/tables/notes/reveal"],
      ["GET", "/admin/data/tables/notes/rows/n1"],
      ["GET", "/admin/data/audit"],
      ["POST", "/metrics"],
      ["POST", "/api/action"],
      ["POST", "/admin/deploy"],
      ["POST", "/admin/codegen"],
      ["POST", "/admin/keys"],
      ["DELETE", "/admin/keys/ci"],
      ["POST", "/admin/admin-keys"],
      ["GET", "/admin/admin-keys"],
      ["GET", "/admin/sql-readers"],
      ["GET", "/admin/export"],
      ["GET", "/admin/auth/users"],
      ["PUT", "/admin/env"],
      ["DELETE", "/admin/env"],
      ["GET", "/admin/env/../keys"],
      ["GET", "/admin/env/A/B"],
      ["GET", "/admin/functions?x=1"],
      ["POST", "/admin/data/tables/a/b/rows"],
      ["GET", "/"],
    ];
    for (const [method, route] of forbidden) {
      await expect(api().request({ method: method as "GET", route })).rejects.toThrow(/engine route not allowed/);
    }
  });

  test("the routes that write are the env routes and /api/mutation, nothing else", () => {
    // The data browser's rows and count are POSTs that only read (a read-only transaction).
    const writes = ROUTES.filter((r) => r.method !== "GET" && !r.path.source.includes("data"));
    expect(writes.map((r) => `${r.method} ${r.path.source}`).sort()).toEqual([
      "DELETE ^\\/admin\\/env\\/[A-Za-z0-9_]+$",
      "POST ^\\/api\\/(query|mutation)$",
      "PUT ^\\/admin\\/env\\/[A-Za-z0-9_]+$",
    ]);
  });

  test("each credential goes only to its own routes", async () => {
    const engine = fakeEngine();
    const client = new EngineApi(LOCAL, { admin: TOKEN, metrics: METRICS_TOKEN, key: KEY }, engine.transport);
    await client.request({ method: "GET", route: "/admin/functions" });
    await client.request({ method: "GET", route: "/metrics" });
    await client.request({ method: "POST", route: "/api/query", body: { path: "listNotes", args: {} } });
    await client.request({ method: "GET", route: "/health" });
    expect(engine.seen.map((s) => s.headers.authorization)).toEqual([`Bearer ${TOKEN}`, `Bearer ${METRICS_TOKEN}`, `Bearer ${KEY}`, undefined]);
  });

  test("the admin token alone is never sent to /api, and a server key alone never to /admin", async () => {
    const engine = fakeEngine();
    const adminOnly = new EngineApi(LOCAL, { admin: TOKEN }, engine.transport);
    await expect(adminOnly.request({ method: "POST", route: "/api/query", body: {} })).rejects.toBeInstanceOf(MissingCredentialError);
    const keyOnly = new EngineApi(LOCAL, { key: KEY }, engine.transport);
    await expect(keyOnly.request({ method: "GET", route: "/admin/functions" })).rejects.toBeInstanceOf(MissingCredentialError);
    expect(engine.seen).toEqual([]);
  });

  test("a blocked api sends nothing, whatever is asked", async () => {
    const engine = fakeEngine();
    const blocked = new EngineApi(LOCAL, { admin: TOKEN }, engine.transport, "blocked for a test");
    await expect(blocked.request({ method: "GET", route: "/health" })).rejects.toBeInstanceOf(SafetyError);
    await expect(blocked.request({ method: "GET", route: "/admin/functions" })).rejects.toThrow("blocked for a test");
    expect(engine.seen).toEqual([]);
  });
});

describe("secrets never appear in output, errors or requests to the wrong place", () => {
  const SECRETS = [TOKEN, METRICS_TOKEN, KEY, ENV_SECRET];

  function expectClean(text: string) {
    for (const secret of SECRETS) expect(text).not.toContain(secret);
  }

  async function everything(engine = fakeEngine()): Promise<string[]> {
    const out: string[] = [];
    for (const tool of TOOLS) {
      try {
        out.push(JSON.stringify(await runTool(tool, INPUTS[tool.name], { settings: settings(), transport: engine.transport })));
      } catch (err) {
        out.push(String((err as Error).message));
      }
    }
    return out;
  }

  test("no tool prints a credential or an environment value on the happy path", async () => {
    const outputs = await everything();
    expect(outputs).toHaveLength(TOOLS.length);
    for (const text of outputs) expectClean(text);
    // env_set above wrote its own value; the other secrets are the point here.
  });

  test("an engine that echoes a credential in an error does not get it through", async () => {
    for (const [route, status, body] of [
      ["GET /admin/data/tables", 500, { error: `failed for ${TOKEN}` }],
      ["GET /admin/logs", 400, { error: { code: "x", message: `bad ${KEY} and ${METRICS_TOKEN}` } }],
      ["GET /admin/keys", 502, `upstream said ${TOKEN}`],
      ["GET /admin/env", 500, { error: `${KEY} ${TOKEN}` }],
    ] as const) {
      const engine = fakeEngine();
      engine.override.set(route, { status, body });
      const tool = TOOLS.find((t) => t.name === { "GET /admin/data/tables": "tables", "GET /admin/logs": "logs", "GET /admin/keys": "keys_list", "GET /admin/env": "env_list" }[route])!;
      const err = await runTool(tool, INPUTS[tool.name], { settings: settings(), transport: engine.transport }).catch((e) => e);
      expect(err).toBeInstanceOf(ToolError);
      expectClean(err.message);
      expect(err.message).toContain("[redacted]");
    }
  });

  test("a transport failure that mentions a credential does not get it through", async () => {
    const err = await runTool(TOOLS.find((t) => t.name === "tables")!, {}, {
      settings: settings(),
      transport: async () => {
        throw new Error(`socket hang up (Authorization: Bearer ${TOKEN})`);
      },
    }).catch((e) => e);
    expect(err.message).toContain("cannot reach the engine");
    expectClean(err.message);
  });

  test("a row, a log line or a function result that contains a credential is scrubbed", async () => {
    const engine = fakeEngine();
    engine.override.set("GET /admin/logs", {
      status: 200,
      body: { logs: [{ id: 1, ts: "t", execId: "e", function: "f", kind: "query", tenant: null, level: "info", message: `token ${TOKEN}`, ok: true }] },
    });
    const logs = await runTool(TOOLS.find((t) => t.name === "logs")!, {}, { settings: settings(), transport: engine.transport });
    expectClean(JSON.stringify(logs));
    engine.override.set("POST /api/query", { status: 200, body: { status: "success", value: { leaked: KEY }, commit: 1, logLines: [] } });
    const run = await runTool(TOOLS.find((t) => t.name === "run")!, { function: "listNotes" }, { settings: settings(), transport: engine.transport });
    expectClean(JSON.stringify(run));
  });

  test("an env value that the engine echoes back after env_set is scrubbed", async () => {
    const engine = fakeEngine();
    engine.override.set("PUT /admin/env/NEW_ONE", { status: 400, body: { error: "NEW_ONE: bad value brand-new-secret-value" } });
    const err = await runTool(TOOLS.find((t) => t.name === "env_set")!, INPUTS.env_set, { settings: settings(), transport: engine.transport }).catch((e) => e);
    expect(err.message).not.toContain("brand-new-secret-value");
    expect(err.message).toContain("[redacted]");
  });

  test("the credentials appear only in the Authorization header, never in a URL or a body", async () => {
    const engine = fakeEngine();
    await everything(engine);
    for (const seen of engine.seen) {
      const rest = JSON.stringify({ route: seen.route, query: [...seen.query], body: seen.body });
      for (const secret of [TOKEN, METRICS_TOKEN, KEY]) {
        if (seen.route !== "/admin/env/NEW_ONE") expect(rest).not.toContain(secret);
      }
      expect(Object.keys(seen.headers).sort()).toEqual(
        ["accept", "authorization", "content-length", "content-type", "user-agent"].filter((h) => h !== "authorization" || seen.route !== "/health"),
      );
    }
  });

  test("scrubbing helpers: short values are left alone, keys are scrubbed too, and the input is not changed", () => {
    expect(scrubValue({ a: "true", b: "x" }, ["true"])).toEqual({ a: "true", b: "x" });
    const input = { [`k-${TOKEN}`]: [`v ${TOKEN} w`, 3, null, true] };
    const out = scrubValue(input, [TOKEN, undefined]);
    expect(JSON.stringify(out)).not.toContain(TOKEN);
    expect(JSON.stringify(input)).toContain(TOKEN);
    expect(scrubMessage(`a ${KEY} b ${KEY}`, [KEY])).toBe("a [redacted] b [redacted]");
  });

  test("the stack of an unexpected error is scrubbed too, not only its message", async () => {
    const engine = fakeEngine();
    const boom = new Error(`boom with ${TOKEN} and ${KEY}`);
    const failing = { ...TOOLS.find((t) => t.name === "env_list")!, handler: async () => { throw boom; } };
    const err = await runTool(failing, {}, { settings: settings(), transport: engine.transport }).catch((e) => e);
    expect(err).toBe(boom);
    expect(err.message).not.toContain(TOKEN);
    expect(err.message).not.toContain(KEY);
    expect(String(err.stack)).not.toContain(TOKEN);
    expect(String(err.stack)).not.toContain(KEY);
    expect(String(err.stack)).toContain("[redacted]");
  });

  test("a bad input does not echo a credential either", async () => {
    const err = await runTool(TOOLS.find((t) => t.name === "env_get")!, { name: TOKEN }, { settings: settings(), transport: fakeEngine().transport }).catch((e) => e);
    expect(err).toBeInstanceOf(InputError);
    expectClean(err.message);
  });
});
