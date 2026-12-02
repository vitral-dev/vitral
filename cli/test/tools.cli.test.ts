import { describe, expect, test } from "bun:test";
import http from "node:http";
import type { AddressInfo } from "node:net";
import { PassThrough, Readable } from "node:stream";

import { fullUsage, type Io, main } from "../src/cli.ts";
import { commandSpellings, parseToolArgs } from "../src/tools/args.ts";
import { TOOLS } from "../src/tools/index.ts";
import { capture } from "./helpers.ts";
import { ENV_SECRET, fakeEngine, KEY, LOCAL, METRICS_TOKEN, REMOTE, TOKEN } from "./fake-engine.ts";

const ENV = { VITRAL_ADMIN_TOKEN: TOKEN, VITRAL_METRICS_TOKEN: METRICS_TOKEN, VITRAL_KEY: KEY };

interface Run {
  code: number;
  out: string;
  err: string;
  engine: ReturnType<typeof fakeEngine>;
}

async function vitral(argv: string[], options: { env?: Record<string, string>; stdin?: string; stdinStream?: Io["stdin"]; engine?: ReturnType<typeof fakeEngine> } = {}): Promise<Run> {
  const engine = options.engine ?? fakeEngine();
  const stdout = capture();
  const stderr = capture();
  const io: Io = { stdout, stderr, env: options.env ?? ENV, cwd: "/tmp" };
  if (options.stdin !== undefined) io.stdin = Readable.from([options.stdin]);
  if (options.stdinStream !== undefined) io.stdin = options.stdinStream;
  const code = await main(argv, io, { transport: engine.transport });
  return { code, out: stdout.text(), err: stderr.text(), engine };
}

describe("engine tools on the command line", () => {
  test("status prints a readable summary and never the token", async () => {
    const r = await vitral(["status"]);
    expect(r.code).toBe(0);
    expect(r.out).toContain("engine:");
    expect(r.out).toContain("http://127.0.0.1:8080 (on this machine)");
    expect(r.out).toMatch(/admin token: +accepted/);
    expect(r.out).toContain("scenes source: push");
    expect(r.out).toContain("members@1.0.0 (library)");
    expect(r.out).toContain("env values masked");
    expect(r.out).not.toContain(TOKEN);
  });

  test("--json prints the tool's result and nothing else", async () => {
    const r = await vitral(["status", "--json"]);
    expect(r.code).toBe(0);
    const parsed = JSON.parse(r.out);
    expect(parsed.engine.local).toBe(true);
    expect(r.err).toBe("");
  });

  test("tables, with and without a table", async () => {
    const all = await vitral(["tables"]);
    expect(all.out).toContain("notes");
    expect(all.out).toContain("orders");
    const one = await vitral(["tables", "notes"]);
    expect(one.out).toContain("text");
    expect(one.out).toContain("by_tenant(tenantId)");
    expect((await vitral(["tables", "nope"])).code).toBe(1);
  });

  test("data: flags and a cursor line", async () => {
    const r = await vitral(["data", "notes", "--limit", "100", "--tenant=t1", "--columns", "text,n"]);
    expect(r.code).toBe(0);
    expect(r.engine.seen[0]!.body).toEqual({ filters: [], limit: 100, tenantId: "t1", columns: ["text", "n"] });
    expect(r.out).toContain("hello");
    expect(r.out).toContain("more rows: --cursor c2");
    // A cell with a newline and a tab stays on one line.
    expect(r.out).toContain("x y z");
  });

  test("data --json keeps the structure", async () => {
    const r = await vitral(["data", "notes", "--json"]);
    const parsed = JSON.parse(r.out);
    expect(parsed.rows).toHaveLength(3);
    expect(parsed.nextCursor).toBe("c2");
  });

  test("query: repeated --filter, --sort and --count", async () => {
    const r = await vitral(["query", "notes", "--filter", "text:contains:hel", "--filter", "n:is_null", "--sort", "n:desc", "--count", "exact"]);
    expect(r.code).toBe(0);
    expect(r.engine.seen[0]!.body).toEqual({
      filters: [
        { column: "text", op: "contains", value: "hel" },
        { column: "n", op: "is_null" },
      ],
      limit: 50,
      sort: { column: "n", dir: "desc" },
    });
    expect(r.out).toContain("count: 4");
  });

  test("functions and run", async () => {
    const fns = await vitral(["functions", "--kind", "query"]);
    expect(fns.out).toContain("listNotes");
    expect(fns.out).not.toContain("addNote");
    expect(fns.out).toContain("args { tenantId: string; limit?: number | null; }");
    const run = await vitral(["run", "listNotes", "--args", '{"tenantId":"t1"}', "--json"]);
    expect(run.code).toBe(0);
    expect(JSON.parse(run.out).value).toEqual([{ id: "n1", text: "hello" }]);
    const bad = await vitral(["run", "listNotes", "--args", "{nope"]);
    expect(bad.code).toBe(2);
    expect(bad.err).toContain("--args needs JSON");
  });

  test("run without VITRAL_KEY exits 2 and says how to get one", async () => {
    const r = await vitral(["run", "listNotes"], { env: { VITRAL_ADMIN_TOKEN: TOKEN } });
    expect(r.code).toBe(2);
    expect(r.err).toContain("missing server key");
    expect(r.engine.seen).toEqual([]);
  });

  test("logs with the ops CLI's flags (long and short) and line format", async () => {
    const long = await vitral(["logs", "--function", "addNote", "--level", "error", "--since", "2h", "--limit", "5", "--tenant", "t1"]);
    expect(long.code).toBe(0);
    expect(Object.fromEntries(long.engine.seen[0]!.query)).toEqual({ function: "addNote", tenant: "t1", level: "error", since: "2h", limit: "5" });
    expect(long.out).toContain("2026-12-01T10:00:00Z INFO  addNote mutation [t1] added a note");
    expect(long.out).toContain("2026-12-01T10:00:01Z ERROR listNotes query Uncaught Error: boom");
    expect(long.out).toContain("--after 12");
    const short = await vitral(["logs", "-f", "addNote", "-l", "error", "-s", "2h", "-n", "5", "-t", "t1"]);
    expect(short.code).toBe(0);
    expect(Object.fromEntries(short.engine.seen[0]!.query)).toEqual({ function: "addNote", tenant: "t1", level: "error", since: "2h", limit: "5" });
    expect((await vitral(["logs", "-x"])).err).toContain("unknown option: -x");
    // `-f` is a logs flag only: other commands do not have it.
    expect((await vitral(["tables", "-f", "x"])).err).toContain("unknown option: -f");
  });

  test("a log message with a line break stays on one line", async () => {
    const engine = fakeEngine();
    engine.override.set("GET /admin/logs", {
      status: 200,
      body: { logs: [{ id: 1, ts: "t", execId: "e", function: "f", kind: "query", tenant: null, level: "warn", message: "a\nb\\c", ok: true }] },
    });
    const r = await vitral(["logs"], { engine });
    expect(r.out.split("\n")[0]).toBe("t WARN  f query a\\nb\\\\c");
  });

  test("metrics, and without the token", async () => {
    const r = await vitral(["metrics"]);
    expect(r.out).toContain("client.db_acquire: count 3");
    const none = await vitral(["metrics"], { env: { VITRAL_ADMIN_TOKEN: TOKEN } });
    expect(none.code).toBe(2);
    expect(none.err).toContain("VITRAL_METRICS_TOKEN");
    expect(none.err).not.toContain("at ");
  });

  test("env list, get (masked), set from an argument, remove and the unset alias", async () => {
    expect((await vitral(["env", "list"])).out).toContain("ACME_API_KEY");
    const get = await vitral(["env", "get", "ACME_API_KEY"]);
    expect(get.code).toBe(0);
    expect(get.out).toContain("••••");
    expect(get.out).toContain(`${ENV_SECRET.length} characters`);
    expect(get.out).not.toContain(ENV_SECRET);
    const engine = fakeEngine();
    expect((await vitral(["env", "set", "NEW_ONE", "a-new-value-1234"], { engine })).out).toBe("set NEW_ONE\n");
    expect(engine.env.get("NEW_ONE")?.value).toBe("a-new-value-1234");
    expect((await vitral(["env", "remove", "NEW_ONE"], { engine })).out).toBe("removed NEW_ONE\n");
    expect(engine.env.has("NEW_ONE")).toBe(false);
    engine.env.set("OTHER", { value: "other-value-1234", source: "table" });
    expect((await vitral(["env", "unset", "OTHER"], { engine })).out).toBe("removed OTHER\n");
    expect(engine.env.has("OTHER")).toBe(false);
  });

  test("env set NAME - reads the value from stdin (so it stays out of the process list)", async () => {
    const engine = fakeEngine();
    const r = await vitral(["env", "set", "FROM_STDIN", "-"], { stdin: "piped-secret-value\n", engine });
    expect(r.code).toBe(0);
    expect(engine.env.get("FROM_STDIN")?.value).toBe("piped-secret-value");
    expect(r.out + r.err).not.toContain("piped-secret-value");
    // One trailing CRLF goes; the rest of the value stays as it is.
    expect((await vitral(["env", "set", "CRLF", "-"], { stdin: " a b \r\n", engine })).code).toBe(0);
    expect(engine.env.get("CRLF")?.value).toBe(" a b ");
  });

  test("env set without - never touches stdin, so an open pipe cannot hang it", async () => {
    const engine = fakeEngine();
    const stdin = new PassThrough(); // never written to, never ended
    const none = await vitral(["env", "set", "NOPE"], { engine, stdinStream: stdin });
    expect(none.code).toBe(2);
    expect(none.err).toContain("missing <value>");
    expect(engine.env.has("NOPE")).toBe(false);
    expect(stdin.listenerCount("data") + stdin.listenerCount("readable")).toBe(0);
    // A value argument is used as given, whatever stdin holds.
    const given = await vitral(["env", "set", "GIVEN", "from-argument"], { engine, stdin: "from-stdin\n" });
    expect(given.code).toBe(0);
    expect(engine.env.get("GIVEN")?.value).toBe("from-argument");
  });

  test("env set NAME - with an empty stdin or a terminal fails with a usage error and sets nothing", async () => {
    const engine = fakeEngine();
    const empty = await vitral(["env", "set", "EMPTY", "-"], { engine, stdin: "\n" });
    expect(empty.code).toBe(2);
    expect(empty.err).toContain("no value given");
    const tty = Object.assign(new PassThrough(), { isTTY: true });
    const terminal = await vitral(["env", "set", "EMPTY", "-"], { engine, stdinStream: tty });
    expect(terminal.code).toBe(2);
    expect(terminal.err).toContain("no value given");
    expect(engine.env.has("EMPTY")).toBe(false);
  });

  test("a tool flag before the command is rejected with a clear message", () => {
    expect(() => parseToolArgs(["--limit", "5", "data", "notes"], ENV)).toThrow(/--limit goes after the command/);
    expect(() => parseToolArgs(["--limit=5", "data", "notes"], ENV)).toThrow(/--limit goes after the command/);
    expect(() => parseToolArgs(["-n", "5", "logs"], ENV)).toThrow(/-n goes after the command/);
    // Shared flags may still come first, and tool flags after the command are fine.
    expect(parseToolArgs(["--url", REMOTE, "data", "notes", "--limit", "5"], ENV)).toMatchObject({ kind: "tool", input: { table: "notes", limit: 5 } });
  });

  test("env get with --reveal-env-values shows the value on a local engine only", async () => {
    const local = await vitral(["env", "get", "ACME_API_KEY", "--reveal-env-values"]);
    expect(local.out).toContain(ENV_SECRET);
    const remote = await vitral(["env", "get", "ACME_API_KEY", "--url", REMOTE, "--dangerously-allow-remote-engine", "--reveal-env-values"]);
    expect(remote.code).toBe(0);
    expect(remote.out).not.toContain(ENV_SECRET);
    expect(remote.err).toContain("--reveal-env-values is ignored");
  });

  test("keys list", async () => {
    const r = await vitral(["keys", "list"]);
    expect(r.out).toContain("ci");
    expect(r.out).toContain("revoked 2026-11-02");
    expect(r.out).not.toContain("deadbeef");
  });
});

describe("safety on the command line", () => {
  test("a remote engine is blocked, with exit 1 and the flag to use", async () => {
    const r = await vitral(["tables", "--url", REMOTE]);
    expect(r.code).toBe(1);
    expect(r.err).toContain("--dangerously-allow-remote-engine");
    expect(r.engine.seen).toEqual([]);
  });

  test("reading data from a remote engine needs both flags", async () => {
    const one = await vitral(["data", "notes", "--url", REMOTE, "--dangerously-allow-remote-engine"]);
    expect(one.code).toBe(1);
    expect(one.err).toContain("--allow-remote-data");
    const both = await vitral(["data", "notes", "--url", REMOTE, "--dangerously-allow-remote-engine", "--allow-remote-data"]);
    expect(both.code).toBe(0);
    expect(both.engine.seen.map((s) => s.route)).toEqual(["/admin/data/tables/notes/rows"]);
  });

  test("--disable-tools", async () => {
    const off = await vitral(["env", "list", "--disable-tools", "env"]);
    expect(off.code).toBe(1);
    expect(off.err).toContain("disabled");
    expect(off.engine.seen).toEqual([]);
    const typo = await vitral(["tables", "--disable-tools", "tabless"]);
    expect(typo.code).toBe(2);
    expect(typo.err).toContain('unknown tool "tabless"');
  });

  test("--json errors are JSON on stdout, with the same exit code", async () => {
    const r = await vitral(["tables", "nope", "--json"]);
    expect(r.code).toBe(1);
    expect(JSON.parse(r.out).error).toMatchObject({ code: "unknown_table", status: 404 });
    expect(r.err).toBe("");
    const blocked = await vitral(["tables", "--json", "--url", REMOTE]);
    expect(blocked.code).toBe(1);
    expect(JSON.parse(blocked.out).error.message).toContain("--dangerously-allow-remote-engine");
  });

  test("no command prints a token, a key or an environment value, with every flag", async () => {
    const all: string[][] = [
      ["status"],
      ["tables"],
      ["data", "notes"],
      ["query", "notes", "--filter", "n:is_null"],
      ["functions"],
      ["run", "listNotes"],
      ["logs"],
      ["metrics"],
      ["env", "list"],
      ["env", "get", "ACME_API_KEY"],
      ["keys", "list"],
    ];
    for (const argv of all) {
      for (const extra of [[], ["--json"], ["--token", TOKEN, "--key", KEY, "--metrics-token", METRICS_TOKEN]]) {
        const r = await vitral([...argv, ...extra]);
        for (const secret of [TOKEN, KEY, METRICS_TOKEN, ENV_SECRET]) {
          expect(r.out + r.err).not.toContain(secret);
        }
      }
    }
  });
});

describe("parsing", () => {
  const env = ENV;

  test("flags may come before the command, and --flag=value works", () => {
    const parsed = parseToolArgs(["--url", REMOTE, "--dangerously-allow-remote-engine", "env", "get", "--token=abc", "NAME"], env);
    expect(parsed).toMatchObject({ kind: "tool", input: { name: "NAME" }, json: false });
    if (parsed?.kind !== "tool") throw new Error("not a tool");
    expect(parsed.tool.name).toBe("env_get");
    expect(parsed.settings).toMatchObject({ url: REMOTE, token: "abc" });
    expect(parsed.settings.policy.dangerouslyAllowRemoteEngine).toBe(true);
  });

  test("flags win over the environment", () => {
    const parsed = parseToolArgs(["status", "--url", "http://localhost:9"], { ...env, VITRAL_URL: REMOTE });
    if (parsed?.kind !== "tool") throw new Error("not a tool");
    expect(parsed.settings.url).toBe("http://localhost:9");
    const fromEnv = parseToolArgs(["status"], { ...env, VITRAL_URL: LOCAL });
    if (fromEnv?.kind !== "tool") throw new Error("not a tool");
    expect(fromEnv.settings.url).toBe(LOCAL);
  });

  test("the project commands are not tool commands", () => {
    expect(parseToolArgs(["deploy"], env)).toBeNull();
    expect(parseToolArgs(["--scenes", "data", "deploy"], env)).toBeNull();
    expect(parseToolArgs(["--help"], env)).toBeNull();
    expect(parseToolArgs(["--version"], env)).toBeNull();
    expect(parseToolArgs([], env)).toBeNull();
  });

  test("usage errors", () => {
    const fails = (argv: string[], pattern: RegExp) => expect(() => parseToolArgs(argv, env)).toThrow(pattern);
    fails(["data"], /missing <table>/);
    fails(["data", "a", "b"], /unexpected argument: b/);
    fails(["data", "a", "--limit"], /--limit needs a value/);
    fails(["data", "a", "--limit", "many"], /--limit needs a number/);
    fails(["data", "a", "--limit", "5", "--limit", "6"], /given twice/);
    fails(["data", "a", "--nope"], /unknown option: --nope/);
    fails(["data", "a", "-x"], /unknown option: -x/);
    fails(["status", "--limit", "1"], /unknown option: --limit/);
    fails(["env"], /unknown command: vitral env/);
    fails(["env", "nope"], /unknown command: vitral env nope \(use vitral env list/);
    fails(["keys", "create", "x"], /unknown command: vitral keys create \(use vitral keys list\)/);
    fails(["mcp"], /use vitral mcp start/);
    fails(["mcp", "stop"], /use vitral mcp start/);
    fails(["mcp", "start", "extra"], /unexpected argument: extra/);
    fails(["mcp", "start", "--json"], /unknown option: --json/);
    fails(["status", "--url", "ftp://x"], /http:\/\/ or https:\/\//);
    fails(["status", "--dangerously-allow-remote-engine=yes"], /takes no value/);
  });

  test("help for a command, a group and mcp", async () => {
    const data = await vitral(["data", "--help"]);
    expect(data.code).toBe(0);
    expect(data.out).toContain("Usage: vitral data <table> [options]");
    expect(data.out).toContain("--limit <n>");
    expect(data.out).toContain("--dangerously-allow-remote-engine");
    expect((await vitral(["env", "remove", "-h"])).out).toContain("Also spelled: vitral env unset");
    expect((await vitral(["env", "--help"])).out).toContain("Subcommands: list, get, set, remove, unset");
    const mcp = await vitral(["mcp", "start", "--help"]);
    expect(mcp.out).toContain("Usage: vitral mcp start");
    expect(mcp.out).toContain("only protocol messages on stdout");
    // Help makes no request and needs no token.
    expect((await vitral(["tables", "--help"], { env: {} })).code).toBe(0);
  });

  test("every command's help lists every one of its input fields", () => {
    for (const tool of TOOLS) {
      const shape = (tool.input as unknown as { shape: Record<string, unknown> }).shape;
      const reachable = new Set([
        ...(tool.cli.positional ?? []).map((p) => p.replace("?", "")),
        ...Object.values(tool.cli.flags ?? {}).map((f) => f.field),
      ]);
      expect([...reachable].sort()).toEqual(Object.keys(shape).sort());
    }
  });

  test("every spelling of every command resolves to its tool", () => {
    for (const tool of TOOLS) {
      for (const spelling of commandSpellings(tool)) {
        const positionals = (tool.cli.positional ?? []).filter((p) => !p.endsWith("?")).map(() => "x");
        const parsed = parseToolArgs([...spelling.split(" "), ...positionals], env);
        expect(parsed?.kind).toBe("tool");
        if (parsed?.kind === "tool") expect(parsed.tool.name).toBe(tool.name);
      }
    }
  });
});

describe("what was there before still works", () => {
  test("--help lists the project commands and the engine tools", async () => {
    const r = await vitral(["--help"], { env: {} });
    expect(r.code).toBe(0);
    expect(r.out).toBe(fullUsage());
    for (const word of ["dev", "deploy", "codegen", "status", "mcp start", "env get", "Usage: vitral <command>"]) expect(r.out).toContain(word);
  });

  test("--version, a missing token and an unknown command", async () => {
    expect((await vitral(["--version"], { env: {} })).out).toBe("0.0.0\n");
    const missing = await vitral(["deploy"], { env: {} });
    expect(missing.code).toBe(2);
    expect(missing.err).toContain("missing admin token");
    const unknown = await vitral(["frobnicate"], { env: {} });
    expect(unknown.code).toBe(2);
    expect(unknown.err).toContain("unknown command: frobnicate");
  });
});

describe("over real HTTP", () => {
  test("GET, PUT and DELETE carry the bearer and nothing a browser would send", async () => {
    const seen: { method: string; url: string; headers: http.IncomingHttpHeaders; body: string }[] = [];
    const server = http.createServer((req, res) => {
      const chunks: Buffer[] = [];
      req.on("data", (c: Buffer) => chunks.push(c));
      req.on("end", () => {
        seen.push({ method: req.method ?? "", url: req.url ?? "", headers: req.headers, body: Buffer.concat(chunks).toString() });
        if (req.url === "/admin/env" || req.url?.startsWith("/admin/logs")) {
          res.writeHead(200, { "content-type": "application/json" });
          res.end(JSON.stringify(req.url === "/admin/env" ? { vars: [{ name: "A", source: "table", updatedAt: null }] } : { logs: [] }));
        } else {
          res.writeHead(204);
          res.end();
        }
      });
    });
    await new Promise<void>((resolvePromise) => server.listen(0, "127.0.0.1", resolvePromise));
    try {
      const url = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
      const io = () => ({ stdout: capture(), stderr: capture(), env: ENV, cwd: "/tmp" });
      expect(await main(["env", "list", "--url", url], io())).toBe(0);
      expect(await main(["logs", "--url", url, "--level", "warn"], io())).toBe(0);
      expect(await main(["env", "set", "A", "value-12345", "--url", url], io())).toBe(0);
      expect(await main(["env", "remove", "A", "--url", url], io())).toBe(0);
      expect(seen.map((s) => `${s.method} ${s.url}`)).toEqual([
        "GET /admin/env",
        "GET /admin/logs?level=warn&limit=100",
        "PUT /admin/env/A",
        "DELETE /admin/env/A",
      ]);
      expect(seen[2]!.body).toBe('{"value":"value-12345"}');
      for (const s of seen) {
        expect(s.headers.authorization).toBe(`Bearer ${TOKEN}`);
        expect(s.headers["user-agent"]).toMatch(/^vitral-cli\/0\.0\.0 (node|bun)\//);
        for (const header of ["origin", "cookie", "referer", "sec-fetch-mode", "sec-fetch-site", "sec-fetch-dest"]) {
          expect(s.headers[header]).toBeUndefined();
        }
      }
    } finally {
      server.close();
    }
  });

  test("an unreachable engine over the real transport is a clear failure", async () => {
    const stderr = capture();
    const code = await main(["tables", "--url", "http://127.0.0.1:9"], { stdout: capture(), stderr, env: ENV, cwd: "/tmp" });
    expect(code).toBe(1);
    expect(stderr.text()).toContain("cannot reach the engine at http://127.0.0.1:9");
    expect(stderr.text()).not.toContain(TOKEN);
  });

  test("an answer that is too slow or too large fails the request, not the process", async () => {
    const server = http.createServer((_req, res) => {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ vars: [], pad: "x".repeat(2000) }));
    });
    await new Promise<void>((resolvePromise) => server.listen(0, "127.0.0.1", resolvePromise));
    try {
      const url = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
      const { nodeTransport } = await import("../src/http.ts");
      await expect(nodeTransport({ url: `${url}/x`, method: "GET", headers: {}, body: "", maxResponseBytes: 100 })).rejects.toThrow(/larger than 100 bytes/);
      const ok = await nodeTransport({ url: `${url}/x`, method: "GET", headers: {}, body: "", maxResponseBytes: 100_000, timeoutMs: 5000 });
      expect(ok.status).toBe(200);
    } finally {
      server.close();
    }
  });
});
