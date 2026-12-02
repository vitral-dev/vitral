import { afterEach, describe, expect, test } from "bun:test";
import { spawn } from "node:child_process";
import http from "node:http";
import type { AddressInfo } from "node:net";
import { PassThrough } from "node:stream";

import { main } from "../src/cli.ts";
import { createMcpServer, MAX_OUTPUT_CHARS } from "../src/mcp.ts";
import { TOOLS } from "../src/tools/index.ts";
import { capture } from "./helpers.ts";
import { ENV_SECRET, fakeEngine, KEY, METRICS_TOKEN, NEW_KEY, REMOTE, settings, TOKEN } from "./fake-engine.ts";
import { Client, type Message } from "./mcp-client.ts";

const open: Client[] = [];
async function client(options: ConstructorParameters<typeof Client>[0] = {}): Promise<Client> {
  const c = new Client(options);
  open.push(c);
  await c.start();
  return c;
}
afterEach(async () => {
  while (open.length > 0) {
    const c = open.pop()!;
    c.stop();
    await c.done;
  }
});

describe("the MCP server", () => {
  test("the handshake names the server and offers tools", async () => {
    const c = new Client();
    open.push(c);
    const init = await c.start();
    expect(init.result.serverInfo).toEqual({ name: "vitral", version: "0.0.0" });
    expect(init.result.capabilities.tools).toBeDefined();
    expect(init.result.instructions).toContain("Start with `status`");
  });

  test("lists exactly the registry's tools, with descriptions, schemas and honest annotations", async () => {
    const c = await client();
    const listed = await c.tools();
    expect(listed.map((t) => t.name)).toEqual(TOOLS.map((t) => t.name));
    for (const tool of TOOLS) {
      const entry = listed.find((t) => t.name === tool.name);
      expect(entry.description).toBe(tool.description);
      expect(entry.inputSchema.type).toBe("object");
      expect(entry.annotations).toMatchObject({ readOnlyHint: !tool.safety.mutates, openWorldHint: false });
      expect(entry.annotations.destructiveHint).toBe(tool.safety.mutates);
    }
    const data = listed.find((t) => t.name === "data");
    expect(data.inputSchema.required).toEqual(["table"]);
    expect(data.inputSchema.properties.limit.enum).toEqual([50, 100, 250, 500]);
    expect(data.inputSchema.properties.table.description).toContain("Table name");
    const query = listed.find((t) => t.name === "query");
    expect(query.inputSchema.properties.filters.maxItems).toBe(10);
    expect(query.inputSchema.properties.filters.items.properties.op.enum).toContain("starts_with");
    // There is no field that takes SQL, a function name or a write.
    expect(Object.keys(query.inputSchema.properties).sort()).toEqual(["columns", "count", "cursor", "filters", "limit", "sort", "table", "tenant"]);
  });

  test("a call returns the tool's JSON as text, and the engine saw the same request the CLI would send", async () => {
    const engine = fakeEngine();
    const c = await client({ engine });
    const r = await c.call("data", { table: "notes", limit: 100 });
    expect(r.isError).toBe(false);
    const result = JSON.parse(r.text);
    expect(result.rows[0]).toEqual({ id: "n1", tenantId: "t1", text: "hello", n: 3, big: { a: 1 } });
    expect(result.nextCursor).toBe("c2");
    expect(engine.seen[0]).toMatchObject({ method: "POST", route: "/admin/data/tables/notes/rows", body: { filters: [], limit: 100 } });
  });

  test("a failure is an error result with the engine's message, not a protocol error", async () => {
    const c = await client();
    const r = await c.call("data", { table: "nope" });
    expect(r.isError).toBe(true);
    expect(r.message.error).toBeUndefined();
    expect(r.text).toBe("HTTP 404 unknown_table: unknown table");
  });

  test("bad input is refused before anything reaches the engine", async () => {
    const engine = fakeEngine();
    const c = await client({ engine });
    expect((await c.call("data", { table: "notes", limit: 7 })).isError).toBe(true);
    expect((await c.call("data", {})).isError).toBe(true);
    expect((await c.call("env_get", { name: "../keys" })).isError).toBe(true);
    expect((await c.call("query", { table: "notes", filters: [{ column: "a", op: "eq" }] })).isError).toBe(true);
    expect((await c.call("no_such_tool")).isError).toBe(true);
    expect(engine.seen).toEqual([]);
  });

  test("env values are masked, and an env_set is applied without echoing the value", async () => {
    const engine = fakeEngine();
    const c = await client({ engine });
    const get = await c.call("env_get", { name: "ACME_API_KEY" });
    expect(JSON.parse(get.text)).toMatchObject({ value: "••••", revealed: false });
    expect(get.text).not.toContain(ENV_SECRET);
    const set = await c.call("env_set", { name: "FRESH", value: "fresh-secret-value-1" });
    expect(set.text).toBe('{"name":"FRESH","set":true}');
    expect(engine.env.get("FRESH")?.value).toBe("fresh-secret-value-1");
    const list = await c.call("env_list");
    expect(list.text).toContain("FRESH");
    expect(list.text).not.toContain("fresh-secret-value-1");
  });

  test("--reveal-env-values shows the value on a local engine", async () => {
    const c = await client({ policy: { revealEnvValues: true } });
    expect(JSON.parse((await c.call("env_get", { name: "ACME_API_KEY" })).text)).toMatchObject({ value: ENV_SECRET, revealed: true });
  });

  test("a remote engine: every tool but status is refused, and status says why", async () => {
    const engine = fakeEngine();
    const c = await client({ url: REMOTE, engine });
    const status = JSON.parse((await c.call("status")).text);
    expect(status.engine).toMatchObject({ local: false, access: "blocked" });
    for (const tool of TOOLS.filter((t) => t.name !== "status")) {
      const r = await c.call(tool.name, tool.name === "data" || tool.name === "query" ? { table: "notes" } : tool.name === "run" ? { function: "listNotes" } : tool.name === "keys_create" ? { name: "a" } : tool.name === "keys_revoke" ? { nameOrId: "ci" } : tool.name.startsWith("env_") && tool.name !== "env_list" ? { name: "A", value: "x" } : {});
      expect(r.isError).toBe(true);
      expect(r.text).toContain("--dangerously-allow-remote-engine");
    }
    expect(engine.seen).toEqual([]);
    expect(c.stderr.join("")).toContain("every tool is blocked");
  });

  test("a remote engine with the dangerous flag only: data stays blocked", async () => {
    const c = await client({ url: REMOTE, policy: { dangerouslyAllowRemoteEngine: true } });
    expect((await c.call("tables")).isError).toBe(false);
    const rows = await c.call("data", { table: "notes" });
    expect(rows.isError).toBe(true);
    expect(rows.text).toContain("--allow-remote-data");
  });

  test("--disable-tools: the tools are not listed and cannot be called", async () => {
    const engine = fakeEngine();
    const c = await client({ policy: { disabledTools: ["run", "env"], allowKeyManagement: false }, engine });
    const names = (await c.tools()).map((t) => t.name);
    expect(names).not.toContain("run");
    expect(names.filter((n) => n.startsWith("env_"))).toEqual([]);
    expect(names).toContain("tables");
    const r = await c.call("env_set", { name: "A", value: "b" });
    expect(r.isError).toBe(true);
    expect(engine.seen).toEqual([]);
    expect(c.stderr.join("")).toContain("serving 8 tools");
  });

  test("a large result is cut with a note instead of filling the context", async () => {
    const engine = fakeEngine();
    engine.override.set("GET /admin/logs", {
      status: 200,
      body: { logs: [{ id: 1, ts: "t", execId: "e", function: "f", kind: "query", tenant: null, level: "info", message: "x".repeat(MAX_OUTPUT_CHARS + 10), ok: true }] },
    });
    const c = await client({ engine });
    const r = await c.call("logs");
    expect(r.text.length).toBeLessThan(MAX_OUTPUT_CHARS + 200);
    expect(r.text).toContain("more characters; ask for fewer rows");
  });

  test("stdout carries protocol messages only; diagnostics are on stderr", async () => {
    const c = await client({ policy: { allowKeyManagement: false } });
    await c.tools();
    await c.call("status");
    await c.call("tables");
    await c.call("data", { table: "nope" });
    expect(c.raw.length).toBeGreaterThanOrEqual(5);
    for (const line of c.raw) expect((JSON.parse(line) as Message).jsonrpc).toBe("2.0");
    expect(c.stderr.join("")).toContain("vitral mcp: serving 13 tools");
    expect(c.stderr.join("")).toContain("data: ToolError: HTTP 404 unknown_table");
  });

  test("nothing the server sends or logs contains a credential", async () => {
    const c = await client();
    for (const tool of TOOLS) {
      const input = tool.name === "data" || tool.name === "query" ? { table: "notes" } : tool.name === "run" ? { function: "listNotes" } : tool.name === "env_get" || tool.name === "env_remove" ? { name: "ACME_API_KEY" } : tool.name === "env_set" ? { name: "N", value: "n-value-12345" } : tool.name === "keys_create" ? { name: "fresh-key" } : tool.name === "keys_revoke" ? { nameOrId: "ci" } : {};
      await c.call(tool.name, input);
    }
    const everything = c.raw.join("\n") + c.stderr.join("\n");
    for (const secret of [TOKEN, METRICS_TOKEN, KEY, ENV_SECRET]) expect(everything).not.toContain(secret);
  });

  test("it stops when the client closes stdin, with exit code 0", async () => {
    const c = new Client();
    await c.start();
    expect(await c.close()).toBe(0);
  });

  test("createMcpServer registers a tool per registry entry and no others (key management on)", () => {
    const server = createMcpServer({ settings: settings({ policy: { allowKeyManagement: true } }) });
    const registered = Object.keys((server as unknown as { _registeredTools: Record<string, unknown> })._registeredTools);
    expect(registered).toEqual(TOOLS.map((t) => t.name));
  });

  test("createMcpServer leaves out the key-management tools by default", () => {
    const server = createMcpServer({ settings: settings() });
    const registered = Object.keys((server as unknown as { _registeredTools: Record<string, unknown> })._registeredTools);
    expect(registered).toEqual(TOOLS.map((t) => t.name).filter((n) => n !== "keys_create" && n !== "keys_revoke"));
    expect(registered).toHaveLength(13);
  });
});

describe("key management over MCP", () => {
  const OFF = { allowKeyManagement: false };

  test("off (the default): keys_create and keys_revoke are not listed, cannot be called and never reach the engine", async () => {
    const engine = fakeEngine();
    const c = await client({ policy: OFF, engine });
    const names = (await c.tools()).map((t) => t.name);
    expect(names).toHaveLength(13);
    expect(names).toContain("keys_list");
    expect(names).not.toContain("keys_create");
    expect(names).not.toContain("keys_revoke");
    for (const [tool, args] of [["keys_create", { name: "x" }], ["keys_revoke", { nameOrId: "ci" }]] as const) {
      const r = await c.call(tool, args);
      expect(r.isError).toBe(true);
    }
    expect(engine.seen).toEqual([]);
    // keys_list stays available.
    expect((await c.call("keys_list")).isError).toBe(false);
  });

  test("on: both tools are listed with a schema and honest annotations, and they work", async () => {
    const engine = fakeEngine();
    const c = await client({ policy: { allowKeyManagement: true }, engine });
    const listed = await c.tools();
    expect(listed).toHaveLength(15);
    const create = listed.find((t) => t.name === "keys_create");
    const revoke = listed.find((t) => t.name === "keys_revoke");
    expect(Object.keys(create.inputSchema.properties).sort()).toEqual(["name", "tenant"]);
    expect(create.inputSchema.required).toEqual(["name"]);
    expect(Object.keys(revoke.inputSchema.properties)).toEqual(["nameOrId"]);
    expect(create.annotations).toMatchObject({ readOnlyHint: false, destructiveHint: true });
    expect(revoke.annotations).toMatchObject({ readOnlyHint: false, destructiveHint: true });
    expect(create.description).toContain("VITRAL_ALLOW_KEY_MANAGEMENT");
    expect(revoke.description).toContain("CANNOT BE UNDONE");

    const made = await c.call("keys_create", { name: "deploy-bot", tenant: "acme" });
    expect(made.isError).toBe(false);
    expect(JSON.parse(made.text)).toEqual({ id: "k3", name: "deploy-bot", tenant: "acme", key: NEW_KEY });
    expect(engine.seen.at(-1)).toMatchObject({ method: "POST", route: "/admin/keys", body: { name: "deploy-bot", tenant: "acme" } });
    expect(engine.seen.at(-1)!.headers.authorization).toBe(`Bearer ${TOKEN}`);

    const revoked = await c.call("keys_revoke", { nameOrId: "deploy-bot" });
    expect(JSON.parse(revoked.text)).toMatchObject({ id: "k3", name: "deploy-bot", tenant: "acme", active: false, revokedAt: "2026-12-02T01:00:00Z" });
    expect(revoked.text).not.toContain(NEW_KEY);
    expect(revoked.text).not.toContain("prefix");
  });

  test("the startup warning says once whether key management is off or on", async () => {
    const off = await client({ policy: OFF });
    const on = await client({ policy: { allowKeyManagement: true } });
    const warnings = (c: Client) => c.stderr.filter((line) => line.includes("key management"));
    expect(warnings(off)).toHaveLength(1);
    expect(warnings(off)[0]).toContain("key management is off (the default)");
    expect(warnings(off)[0]).toContain("VITRAL_ALLOW_KEY_MANAGEMENT=1");
    expect(warnings(on)).toHaveLength(1);
    expect(warnings(on)[0]).toContain("key management is ON");
  });

  test("--disable-tools keys turns off the whole group, the new tools included", async () => {
    const engine = fakeEngine();
    const c = await client({ policy: { allowKeyManagement: true, disabledTools: ["keys"] }, engine });
    expect((await c.tools()).map((t) => t.name).filter((n) => n.startsWith("keys_"))).toEqual([]);
    expect((await c.call("keys_create", { name: "x" })).isError).toBe(true);
    expect(engine.seen).toEqual([]);
    expect(c.stderr.join("")).toContain("serving 12 tools");
  });

  test("a created key reaches the caller once and is in no log line", async () => {
    const c = await client({ policy: { allowKeyManagement: true } });
    const made = await c.call("keys_create", { name: "once" });
    expect(JSON.parse(made.text).key).toBe(NEW_KEY);
    // The result is the one place the key appears: one protocol line carries it, stderr never does.
    expect(c.stderr.join("\n")).not.toContain(NEW_KEY);
    expect(c.raw.filter((line) => line.includes(NEW_KEY))).toHaveLength(1);
  });

  test("errors never carry a key: a refused name, a taken name and a missing key", async () => {
    const engine = fakeEngine();
    const c = await client({ policy: { allowKeyManagement: true }, engine });
    const bad = await c.call("keys_create", { name: "no spaces" });
    expect(bad.isError).toBe(true);
    const taken = await c.call("keys_create", { name: "ci" });
    expect(taken.isError).toBe(true);
    expect(taken.text).toContain("already active");
    const missing = await c.call("keys_revoke", { nameOrId: "nope" });
    expect(missing.isError).toBe(true);
    expect(missing.text).toContain("no key has the name or id");
    for (const text of [bad.text, taken.text, missing.text, c.stderr.join("\n")]) expect(text).not.toContain(NEW_KEY);
  });

  test("a handler that throws after it saw the key leaks it neither to the caller nor to the error log", async () => {
    const engine = fakeEngine();
    // The engine answers 201 with a name that is the key itself: the create tool rejects it after
    // reading the plaintext, and the rejection message repeats the name.
    engine.override.set("POST /admin/keys", { status: 201, body: { id: "k9", name: NEW_KEY.slice(0, 60), prefix: "vtk_fake", key: NEW_KEY.slice(0, 60) } });
    const c = await client({ policy: { allowKeyManagement: true }, engine });
    const r = await c.call("keys_create", { name: "good-name" });
    expect(r.isError).toBe(true);
    expect(r.text).toContain("the engine created a key named");
    expect(r.text).toContain("[redacted]");
    expect(r.text).not.toContain(NEW_KEY.slice(0, 60));
    expect(c.raw.join("\n")).not.toContain(NEW_KEY.slice(0, 60));
    expect(c.stderr.join("\n")).toContain("keys_create: ToolError");
    expect(c.stderr.join("\n")).not.toContain(NEW_KEY.slice(0, 60));
  });
});

describe("vitral mcp start", () => {
  test("starts through the CLI entry point with flags and environment", async () => {
    const stdin = new PassThrough();
    const stdout = new PassThrough();
    const stderr = capture();
    const lines: string[] = [];
    stdout.on("data", (chunk: Buffer) => lines.push(...chunk.toString().split("\n").filter(Boolean)));
    let stop!: () => void;
    const stopped = new Promise<void>((resolvePromise) => {
      stop = resolvePromise;
    });
    const done = main(["mcp", "start", "--disable-tools", "run,keys", "--reveal-env-values"], { stdout: stdout as never, stderr, stdin, env: { VITRAL_ADMIN_TOKEN: TOKEN }, cwd: "/tmp" }, {
      transport: fakeEngine().transport,
      mcpStop: stopped,
    });
    stdin.write(`${JSON.stringify({ jsonrpc: "2.0", id: 1, method: "initialize", params: { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "t", version: "1" } } })}\n`);
    stdin.write(`${JSON.stringify({ jsonrpc: "2.0", method: "notifications/initialized" })}\n`);
    stdin.write(`${JSON.stringify({ jsonrpc: "2.0", id: 2, method: "tools/list", params: {} })}\n`);
    for (let i = 0; i < 100 && lines.length < 2; i++) await new Promise((r) => setTimeout(r, 20));
    const names = (JSON.parse(lines[1]!) as Message).result.tools.map((t: { name: string }) => t.name);
    expect(names).toContain("status");
    expect(names).not.toContain("run");
    expect(names).not.toContain("keys_list");
    expect(stderr.text()).toContain("serving 11 tools for http://127.0.0.1:8080 on stdio");
    stop();
    expect(await done).toBe(0);
  });
});

describe("the real process", () => {
  const servers: http.Server[] = [];
  afterEach(() => {
    while (servers.length > 0) servers.pop()!.close();
  });

  /** A real HTTP server that answers with the fake engine, so the whole stack runs: process, MCP, node:http. */
  async function realEngine(): Promise<{ url: string; seen: string[]; engine: ReturnType<typeof fakeEngine> }> {
    const engine = fakeEngine();
    const seen: string[] = [];
    const server = http.createServer((req, res) => {
      const chunks: Buffer[] = [];
      req.on("data", (c: Buffer) => chunks.push(c));
      req.on("end", () => {
        seen.push(`${req.method} ${req.url}`);
        engine
          .transport({
            url: `http://127.0.0.1${req.url}`,
            method: req.method ?? "GET",
            headers: Object.fromEntries(Object.entries(req.headers).map(([k, v]) => [k, String(v)])),
            body: Buffer.concat(chunks).toString(),
          })
          .then((r) => {
            res.writeHead(r.status, { "content-type": "application/json" });
            res.end(r.text);
          });
      });
    });
    servers.push(server);
    await new Promise<void>((resolvePromise) => server.listen(0, "127.0.0.1", resolvePromise));
    return { url: `http://127.0.0.1:${(server.address() as AddressInfo).port}`, seen, engine };
  }

  /** Runs `bun src/main.ts <args>` with `input` piped on stdin (stdin is closed at once when it is empty). */
  async function runMain(args: string[], env: Record<string, string>, input: string) {
    const child = spawn(process.execPath, [new URL("../src/main.ts", import.meta.url).pathname, ...args], {
      env: { PATH: process.env.PATH ?? "", ...env },
      stdio: ["pipe", "pipe", "pipe"],
    });
    let out = "";
    let err = "";
    child.stdout.on("data", (c: Buffer) => (out += c.toString()));
    child.stderr.on("data", (c: Buffer) => (err += c.toString()));
    const exited = new Promise<number | null>((resolvePromise) => child.on("exit", resolvePromise));
    if (input !== "") child.stdin.write(input);
    child.stdin.end();
    return { code: await exited, out, err };
  }

  test("`printf VALUE | bun src/main.ts env set NAME -` sends the piped value and prints nothing of it", async () => {
    const { url, seen, engine } = await realEngine();
    const connection = { VITRAL_URL: url, VITRAL_ADMIN_TOKEN: TOKEN };
    const value = "piped-through-a-real-pipe-9876";
    const r = await runMain(["env", "set", "FROM_PIPE", "-"], connection, value + "\n");
    expect(r.code).toBe(0);
    expect(r.out).toBe("set FROM_PIPE\n");
    expect(engine.env.get("FROM_PIPE")).toEqual({ value, source: "table" });
    expect(seen).toContain("PUT /admin/env/FROM_PIPE");
    expect(r.out + r.err).not.toContain(value);
    // Nothing piped: a usage error, and nothing is set.
    const empty = await runMain(["env", "set", "NOTHING", "-"], connection, "");
    expect(empty.code).toBe(2);
    expect(engine.env.has("NOTHING")).toBe(false);
    // Without `-` the value is never read from stdin: a usage error, not a set.
    const noMark = await runMain(["env", "set", "NO_MARK"], connection, value + "\n");
    expect(noMark.code).toBe(2);
    expect(engine.env.has("NO_MARK")).toBe(false);
  });

  test("`bun src/main.ts mcp start` speaks MCP on stdio and writes nothing else to stdout", async () => {
    const { url, seen } = await realEngine();
    const child = spawn(process.execPath, [new URL("../src/main.ts", import.meta.url).pathname, "mcp", "start"], {
      env: { PATH: process.env.PATH ?? "", VITRAL_URL: url, VITRAL_ADMIN_TOKEN: TOKEN },
      stdio: ["pipe", "pipe", "pipe"],
    });
    let out = "";
    let err = "";
    child.stdout.on("data", (c: Buffer) => (out += c.toString()));
    child.stderr.on("data", (c: Buffer) => (err += c.toString()));
    const exited = new Promise<number | null>((resolvePromise) => child.on("exit", resolvePromise));
    const send = (m: unknown) => child.stdin.write(`${JSON.stringify(m)}\n`);
    send({ jsonrpc: "2.0", id: 1, method: "initialize", params: { protocolVersion: "2025-06-18", capabilities: {}, clientInfo: { name: "t", version: "1" } } });
    send({ jsonrpc: "2.0", method: "notifications/initialized" });
    send({ jsonrpc: "2.0", id: 2, method: "tools/call", params: { name: "status", arguments: {} } });
    send({ jsonrpc: "2.0", id: 3, method: "tools/call", params: { name: "env_get", arguments: { name: "ACME_API_KEY" } } });
    for (let i = 0; i < 250 && out.split("\n").filter(Boolean).length < 3; i++) await new Promise((r) => setTimeout(r, 20));
    child.stdin.end();
    expect(await exited).toBe(0);
    const messages = out.split("\n").filter(Boolean).map((l) => JSON.parse(l) as Message);
    // Calls run concurrently, so the answers can arrive in either order.
    expect(messages.map((m) => m.id).sort()).toEqual([1, 2, 3]);
    const byId = (id: number) => messages.find((m) => m.id === id)!;
    const status = JSON.parse(byId(2).result.content[0].text);
    expect(status.admin.tokenAccepted).toBe(true);
    expect(status.engine.url).toBe(url);
    expect(byId(3).result.content[0].text).not.toContain(ENV_SECRET);
    expect(err).toContain("vitral mcp: serving 13 tools");
    expect(out + err).not.toContain(TOKEN);
    expect(seen).toContain("GET /admin/env/ACME_API_KEY");
  });
});
