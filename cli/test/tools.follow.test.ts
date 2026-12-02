// `vitral logs --follow`: one definition in tools/logs.ts, streamed by the CLI and refused by the
// MCP server. The engine is the fake one (a scripted NDJSON stream) or a real node:http server.
import { afterEach, describe, expect, test } from "bun:test";
import http from "node:http";
import type { AddressInfo } from "node:net";

import { main } from "../src/cli.ts";
import { nodeStreamTransport } from "../src/http.ts";
import { parseToolArgs } from "../src/tools/args.ts";
import { ToolError } from "../src/tools/errors.ts";
import { runTool, TOOLS } from "../src/tools/index.ts";
import { Client } from "./mcp-client.ts";
import { ENV_SECRET, fakeEngine, KEY, logRow, METRICS_TOKEN, REMOTE, settings, TOKEN } from "./fake-engine.ts";

const ENV = { VITRAL_ADMIN_TOKEN: TOKEN, VITRAL_METRICS_TOKEN: METRICS_TOKEN, VITRAL_KEY: KEY };
const logs = TOOLS.find((t) => t.name === "logs")!;

async function waitFor(condition: () => boolean, what: string, ms = 3000): Promise<void> {
  const until = Date.now() + ms;
  while (!condition()) {
    if (Date.now() > until) throw new Error(`timed out waiting for ${what}`);
    await new Promise((r) => setTimeout(r, 5));
  }
}

/** A stdout that keeps every write as it was made, so a test can tell "held back" from "printed". */
function recorder() {
  const writes: string[] = [];
  return { writes, write: (text: string) => writes.push(text) > 0, text: () => writes.join(""), isTTY: false };
}

interface Running {
  done: Promise<number>;
  out: ReturnType<typeof recorder>;
  err: ReturnType<typeof recorder>;
  engine: ReturnType<typeof fakeEngine>;
  /** What SIGINT does: ends the command. */
  stop: () => void;
}

/** Starts `vitral <argv>` without waiting for it: a follow command runs until it is stopped. */
function start(argv: string[], options: { engine?: ReturnType<typeof fakeEngine>; env?: Record<string, string>; stdout?: ReturnType<typeof recorder> } = {}): Running {
  const engine = options.engine ?? fakeEngine();
  const out = options.stdout ?? recorder();
  const err = recorder();
  let stop!: () => void;
  const followStop = new Promise<void>((resolvePromise) => {
    stop = resolvePromise;
  });
  const done = main(argv, { stdout: out, stderr: err, env: options.env ?? ENV, cwd: "/tmp" }, { transport: engine.transport, streamTransport: engine.stream, followStop });
  return { done, out, err, engine, stop };
}

/** Runs a follow command whose stream ends by itself (`end` or `error` in the script). */
async function runToEnd(argv: string[], engine = fakeEngine(), env?: Record<string, string>) {
  const run = start(argv, { engine, ...(env === undefined ? {} : { env }) });
  const code = await run.done;
  return { code, out: run.out.text(), err: run.err.text(), engine, run };
}

describe("logs --follow on the command line", () => {
  test("prints the first page at once, then a later line, and stops on the stop signal", async () => {
    const engine = fakeEngine();
    engine.follow.script = [{ line: logRow(1) }, { line: logRow(2) }, { delayMs: 200 }, { line: logRow(3, { message: "later" }) }];
    const run = start(["logs", "--follow"], { engine });
    await waitFor(() => run.out.text().includes("line 2"), "the first page");
    // The first page is out while the later line has not been sent yet: nothing is held back.
    expect(run.out.text()).not.toContain("later");
    expect(run.out.writes).toHaveLength(2);
    await waitFor(() => run.out.text().includes("later"), "the later line");
    expect(run.engine.follow.aborted).toBe(0);
    run.stop();
    expect(await run.done).toBe(0);
    expect(run.engine.follow.aborted).toBe(1);
    expect(run.out.writes).toEqual([
      "2026-12-01T10:00:01Z INFO  addNote mutation [t1] line 1\n",
      "2026-12-01T10:00:02Z INFO  addNote mutation [t1] line 2\n",
      "2026-12-01T10:00:03Z INFO  addNote mutation [t1] later\n",
    ]);
    // `last id:` belongs to the one-shot output: in a stream it would look like a log line.
    expect(run.out.text()).not.toContain("last id");
    expect(run.err.text()).toBe("");
  });

  test("sends follow=1 with the filters, to the logs route only, with the bearer and no browser headers", async () => {
    const engine = fakeEngine();
    engine.follow.script = [{ end: true }];
    const r = await runToEnd(["logs", "--follow", "--function", "addNote", "-l", "warn", "--since", "2h", "-n", "5", "-t", "t1", "--after", "9"], engine);
    expect(r.code).toBe(0);
    expect(engine.seen).toHaveLength(1);
    const sent = engine.seen[0]!;
    expect(sent).toMatchObject({ method: "GET", route: "/admin/logs" });
    expect(Object.fromEntries(sent.query)).toEqual({ function: "addNote", tenant: "t1", level: "warn", since: "2h", limit: "5", after: "9", follow: "1" });
    expect(sent.headers.authorization).toBe(`Bearer ${TOKEN}`);
    expect(sent.headers.accept).toBe("application/x-ndjson");
    for (const header of ["origin", "cookie", "referer", "sec-fetch-mode", "sec-fetch-site"]) expect(sent.headers[header]).toBeUndefined();
    // The buffered transport is not used for a stream.
    expect(engine.follow.opened).toBe(1);
  });

  test("the stream ending by itself ends the command with 0", async () => {
    const engine = fakeEngine();
    engine.follow.script = [{ line: logRow(1) }, { end: true }];
    const r = await runToEnd(["logs", "--follow"], engine);
    expect(r.code).toBe(0);
    expect(r.out).toBe("2026-12-01T10:00:01Z INFO  addNote mutation [t1] line 1\n");
    expect(engine.follow.aborted).toBe(0);
  });

  test("a blank line is skipped", async () => {
    const engine = fakeEngine();
    engine.follow.script = [{ text: "" }, { line: logRow(1) }, { text: "   " }, { end: true }];
    const r = await runToEnd(["logs", "--follow"], engine);
    expect(r.code).toBe(0);
    expect(r.out.split("\n").filter(Boolean)).toHaveLength(1);
  });

  test("--json is one JSON object per line, flushed, and nothing else", async () => {
    const engine = fakeEngine();
    engine.follow.script = [{ line: logRow(1) }, { line: logRow(2, { tenant: null, message: "a\nb" }) }, { delayMs: 150 }, { line: logRow(3) }];
    const run = start(["logs", "--follow", "--json"], { engine });
    await waitFor(() => run.out.text().includes('"id":2'), "the first page");
    expect(run.out.text()).not.toContain('"id":3');
    await waitFor(() => run.out.writes.length === 3, "the later line");
    run.stop();
    expect(await run.done).toBe(0);
    const lines = run.out.text().split("\n");
    expect(lines.pop()).toBe("");
    expect(lines).toHaveLength(3);
    const parsed = lines.map((l) => JSON.parse(l) as Record<string, unknown>);
    expect(parsed.map((p) => p.id)).toEqual([1, 2, 3]);
    expect(parsed[1]).toEqual({ id: 2, ts: "2026-12-01T10:00:02Z", execId: "e2", function: "addNote", kind: "mutation", tenant: null, level: "info", message: "a\nb", ok: true });
    expect(run.out.text()).not.toContain("last id");
  });

  test("without --follow nothing changes: one request, `last id:`, no stream", async () => {
    const engine = fakeEngine();
    const r = await runToEnd(["logs"], engine);
    expect(r.code).toBe(0);
    expect(r.out).toContain("--after 12 for newer lines");
    expect(engine.seen).toHaveLength(1);
    expect(Object.fromEntries(engine.seen[0]!.query)).toEqual({ limit: "100" });
    expect(engine.follow.opened).toBe(0);
    const asJson = await runToEnd(["logs", "--json"], fakeEngine());
    expect(JSON.parse(asJson.out)).toMatchObject({ lastId: 12 });
  });

  test("the default stop is SIGINT/SIGTERM: listeners are added for the run and removed after it", async () => {
    const engine = fakeEngine();
    const before = process.listeners("SIGINT");
    const out = recorder();
    const done = main(["logs", "--follow"], { stdout: out, stderr: recorder(), env: ENV, cwd: "/tmp" }, { transport: engine.transport, streamTransport: engine.stream });
    await waitFor(() => out.text().includes("line 11") || out.text().includes("addNote"), "the first page");
    const added = process.listeners("SIGINT").filter((l) => !before.includes(l));
    expect(added).toHaveLength(1);
    expect(process.listeners("SIGTERM").length).toBeGreaterThan(0);
    // What the signal would do: call the listener (no signal is really sent to the test process).
    (added[0] as (signal: string) => void)("SIGINT");
    expect(await done).toBe(0);
    expect(process.listeners("SIGINT")).toEqual(before);
    expect(engine.follow.aborted).toBe(1);
  });

  test("a closed stdout (EPIPE on write) ends the command with 0 and closes the stream", async () => {
    const engine = fakeEngine();
    engine.follow.script = [{ line: logRow(1) }, { delayMs: 50 }, { line: logRow(2) }, { delayMs: 50 }, { line: logRow(3) }];
    let writes = 0;
    const stdout = {
      isTTY: false,
      write: () => {
        if (++writes === 2) throw Object.assign(new Error("write EPIPE"), { code: "EPIPE" });
        return true;
      },
      text: () => "",
      writes: [] as string[],
    };
    const run = start(["logs", "--follow"], { engine, stdout });
    expect(await run.done).toBe(0);
    expect(run.err.text()).toBe("");
    expect(writes).toBe(2);
    expect(engine.follow.aborted).toBe(1);
  });

  test("EPIPE reported as an event on stdout also ends it with 0", async () => {
    const engine = fakeEngine();
    const listeners: ((err: Error) => void)[] = [];
    const stdout = Object.assign(recorder(), {
      on: (event: string, listener: (err: Error) => void) => {
        if (event === "error") listeners.push(listener);
      },
      off: () => {},
    });
    const run = start(["logs", "--follow"], { engine, stdout });
    await waitFor(() => stdout.writes.length === 2, "the first page");
    expect(listeners).toHaveLength(1);
    listeners[0]!(Object.assign(new Error("write EPIPE"), { code: "EPIPE" }));
    expect(await run.done).toBe(0);
    expect(run.err.text()).toBe("");
  });

  test("another write error is a failure, not a quiet exit", async () => {
    const engine = fakeEngine();
    const stdout = {
      isTTY: false,
      write: () => {
        throw Object.assign(new Error("disk full"), { code: "ENOSPC" });
      },
      text: () => "",
      writes: [] as string[],
    };
    const run = start(["logs", "--follow"], { engine, stdout });
    expect(await run.done).toBe(1);
    expect(run.err.text()).toContain("cannot write to stdout: disk full");
  });
});

describe("flags", () => {
  test("-f is --function, --follow has no short spelling", () => {
    const flags = logs.cli.flags!;
    expect(flags.function!.short).toBe("f");
    expect(flags.follow).toMatchObject({ field: "follow", type: "boolean" });
    expect(flags.follow!.short).toBeUndefined();
    expect(Object.values(flags).filter((f) => f.short === "f")).toHaveLength(1);
    expect(parseToolArgs(["logs", "-f", "addNote"], ENV)).toMatchObject({ kind: "tool", input: { function: "addNote" } });
    expect(parseToolArgs(["logs", "-f", "addNote", "--follow"], ENV)).toMatchObject({ input: { function: "addNote", follow: true } });
    expect(parseToolArgs(["logs", "--follow", "--json"], ENV)).toMatchObject({ input: { follow: true }, json: true });
    expect(parseToolArgs(["logs"], ENV)).toMatchObject({ input: {} });
  });

  test("`vitral logs -f` without a value is still an error, and --follow is not taken for one by accident", async () => {
    const r = await runToEnd(["logs", "-f"]);
    expect(r.code).toBe(2);
    expect(r.err).toContain("--function needs a value");
    expect(r.engine.seen).toEqual([]);
    // `--follow` takes no value: the word after it is not its value, and a value is refused.
    expect(() => parseToolArgs(["logs", "--follow=1"], ENV)).toThrow(/--follow takes no value/);
    expect(() => parseToolArgs(["logs", "--follow", "--follow"], ENV)).toThrow(/--follow was given twice/);
    expect(() => parseToolArgs(["logs", "--follow", "x"], ENV)).toThrow(/unexpected argument: x/);
    expect(() => parseToolArgs(["--follow", "logs"], ENV)).toThrow(/--follow goes after the command/);
    expect(() => parseToolArgs(["tables", "--follow"], ENV)).toThrow(/unknown option: --follow/);
  });

  test("--help lists --follow without a short flag", async () => {
    const r = await runToEnd(["logs", "--help"]);
    expect(r.out).toMatch(/^ {2}--follow\s+Keep printing new lines/m);
    expect(r.out).toMatch(/^ {2}-f, --function <text>/m);
    expect(r.out).not.toMatch(/-f, --follow/);
  });
});

describe("safety", () => {
  test("a remote engine is refused before the stream is opened, and needs both flags", async () => {
    const none = await runToEnd(["logs", "--follow", "--url", REMOTE]);
    expect(none.code).toBe(1);
    expect(none.err).toContain("--dangerously-allow-remote-engine");
    expect(none.engine.seen).toEqual([]);
    expect(none.engine.follow.opened).toBe(0);

    const one = await runToEnd(["logs", "--follow", "--url", REMOTE, "--dangerously-allow-remote-engine"]);
    expect(one.code).toBe(1);
    expect(one.err).toContain("--allow-remote-data");
    expect(one.engine.seen).toEqual([]);
    expect(one.engine.follow.opened).toBe(0);

    const dataOnly = await runToEnd(["logs", "--follow", "--url", REMOTE, "--allow-remote-data"]);
    expect(dataOnly.code).toBe(1);
    expect(dataOnly.engine.seen).toEqual([]);

    const engine = fakeEngine();
    engine.follow.script = [{ line: logRow(1) }, { end: true }];
    const both = await runToEnd(["logs", "--follow", "--url", REMOTE, "--dangerously-allow-remote-engine", "--allow-remote-data"], engine);
    expect(both.code).toBe(0);
    expect(both.out).toContain("line 1");
    expect(engine.seen.map((s) => `${s.method} ${s.route}`)).toEqual(["GET /admin/logs"]);
    expect(engine.follow.opened).toBe(1);
  });

  test("a refused follow with --json is a JSON error on one line", async () => {
    const r = await runToEnd(["logs", "--follow", "--json", "--url", REMOTE]);
    expect(r.code).toBe(1);
    expect(r.out.trimEnd().split("\n")).toHaveLength(1);
    expect(JSON.parse(r.out).error.message).toContain("--dangerously-allow-remote-engine");
  });

  test("--disable-tools logs also stops the stream", async () => {
    const r = await runToEnd(["logs", "--follow", "--disable-tools", "logs"]);
    expect(r.code).toBe(1);
    expect(r.err).toContain("disabled");
    expect(r.engine.follow.opened).toBe(0);
  });

  test("no admin token: exit 2 before any request", async () => {
    const r = await runToEnd(["logs", "--follow"], fakeEngine(), {});
    expect(r.code).toBe(2);
    expect(r.err).toContain("missing admin token");
    expect(r.engine.seen).toEqual([]);
  });

  test("the engine rejecting the token or the request is a clear failure", async () => {
    const wrong = await runToEnd(["logs", "--follow", "--token", "another-admin-token-0123456789"]);
    expect(wrong.code).toBe(1);
    expect(wrong.err).toContain("rejected the admin token");
    expect(wrong.err).not.toContain("another-admin-token-0123456789");
    const engine = fakeEngine();
    engine.follow.status = { code: 400, body: { error: 'level: "loud" (debug, log, info, warn, error)' } };
    const bad = await runToEnd(["logs", "--follow"], engine);
    expect(bad.code).toBe(1);
    expect(bad.err).toContain("HTTP 400");
    expect(bad.err).toContain("level:");
  });

  test("an unreachable engine fails with the usual message", async () => {
    const engine = fakeEngine();
    engine.down.value = true;
    const r = await runToEnd(["logs", "--follow"], engine);
    expect(r.code).toBe(1);
    expect(r.err).toContain("cannot reach the engine at http://127.0.0.1:8080");
  });

  test("secrets are not echoed: not in a line, an error line, or the output of --json", async () => {
    for (const extra of [[], ["--json"]]) {
      const engine = fakeEngine();
      engine.follow.script = [
        { line: logRow(1, { message: `token ${TOKEN} key ${KEY} metrics ${METRICS_TOKEN}` }) },
        { error: `failed with ${TOKEN}` },
      ];
      const r = await runToEnd(["logs", "--follow", ...extra], engine);
      expect(r.code).toBe(1);
      expect(r.out).toContain("[redacted]");
      for (const secret of [TOKEN, KEY, METRICS_TOKEN, ENV_SECRET]) expect(r.out + r.err).not.toContain(secret);
    }
  });
});

describe("a failing stream", () => {
  test("the engine's error line is a failed command: exit 1, not printed as a log line", async () => {
    const engine = fakeEngine();
    engine.follow.script = [{ line: logRow(1) }, { error: true }];
    const r = await runToEnd(["logs", "--follow"], engine);
    expect(r.code).toBe(1);
    expect(r.out).toBe("2026-12-01T10:00:01Z INFO  addNote mutation [t1] line 1\n");
    expect(r.err).toBe("vitral logs: the engine ended the log stream: internal error\n");
  });

  test("with --json the lines stay objects and the error is one line after them", async () => {
    const engine = fakeEngine();
    engine.follow.script = [{ line: logRow(1) }, { error: true }];
    const r = await runToEnd(["logs", "--follow", "--json"], engine);
    expect(r.code).toBe(1);
    const lines = r.out.trimEnd().split("\n");
    expect(lines).toHaveLength(2);
    expect(JSON.parse(lines[0]!).id).toBe(1);
    expect(JSON.parse(lines[1]!)).toEqual({ error: { message: "the engine ended the log stream: internal error", code: "stream_error", status: 0 } });
    expect(r.err).toBe("");
  });

  test("a line that is not JSON, or not an object, fails and is not echoed", async () => {
    for (const text of ["not json at all secretish", "[1,2]", "42"]) {
      const engine = fakeEngine();
      engine.follow.script = [{ text }, { line: logRow(1) }];
      const r = await runToEnd(["logs", "--follow"], engine);
      expect(r.code).toBe(1);
      expect(r.err).toMatch(/the engine sent a log line that is not (JSON|a JSON object)/);
      expect(r.out).toBe("");
      expect(r.err).not.toContain("secretish");
    }
  });

  test("a line with an id and an `error` field is a log line, not the engine's error", async () => {
    const engine = fakeEngine();
    engine.follow.script = [{ line: { ...logRow(1), error: "x" } }, { end: true }];
    const r = await runToEnd(["logs", "--follow"], engine);
    expect(r.code).toBe(0);
    expect(r.out).toContain("line 1");
  });
});

describe("the tool without a terminal (MCP)", () => {
  test("runTool without a sink refuses follow before any request", async () => {
    const engine = fakeEngine();
    const err = await runTool(logs, { follow: true }, { settings: settings(), transport: engine.transport, streamTransport: engine.stream }).catch((e: unknown) => e);
    expect(err).toBeInstanceOf(ToolError);
    expect((err as ToolError).code).toBe("follow_unavailable");
    expect((err as ToolError).message).toContain("vitral logs --follow");
    expect((err as ToolError).message).toContain("`after`");
    expect(engine.seen).toEqual([]);
    expect(engine.follow.opened).toBe(0);
  });

  test("the MCP server: logs works, follow is refused with no request, stdout stays protocol", async () => {
    const engine = fakeEngine();
    const c = new Client({ engine });
    await c.start();
    try {
      const ok = await c.call("logs", { function: "addNote" });
      expect(ok.isError).toBe(false);
      expect(JSON.parse(ok.text).logs).toHaveLength(2);
      expect(engine.seen).toHaveLength(1);
      expect(Object.fromEntries(engine.seen[0]!.query)).toEqual({ function: "addNote", limit: "100" });

      const refused = await c.call("logs", { follow: true });
      expect(refused.isError).toBe(true);
      expect(refused.text).toContain("not available here");
      expect(refused.text).toContain("`after`");
      expect(refused.text).toContain("vitral logs --follow");
      // Still one request in total, and no stream.
      expect(engine.seen).toHaveLength(1);
      expect(engine.follow.opened).toBe(0);
      expect(c.stderr.join("")).toContain("logs: ToolError");

      // `follow: false` is the normal call.
      const off = await c.call("logs", { follow: false });
      expect(off.isError).toBe(false);
      expect(engine.seen).toHaveLength(2);

      // The schema lists `follow` (default false), and says it is refused here.
      const listed = (await c.tools()).find((t) => t.name === "logs");
      expect(listed.inputSchema.properties.follow).toMatchObject({ type: "boolean", default: false });
      expect(listed.inputSchema.properties.follow.description).toContain("refused over MCP");
      expect(listed.description).toContain("refused here");

      // Everything on stdout is a protocol message; no log line is on it.
      for (const line of c.raw) expect(JSON.parse(line).jsonrpc).toBe("2.0");
      expect(c.raw.join("\n")).not.toContain("2026-12-01T10:00:01Z ERROR");
    } finally {
      c.stop();
      await c.done;
    }
  });

  test("a refused follow on a blocked engine says the engine is blocked, and sends nothing", async () => {
    const engine = fakeEngine();
    const err = await runTool(logs, { follow: true }, { settings: settings({ url: REMOTE }), transport: engine.transport, streamTransport: engine.stream }).catch((e: unknown) => e);
    expect((err as Error).message).toContain("--dangerously-allow-remote-engine");
    expect(engine.seen).toEqual([]);
  });
});

// The real transport, against a real HTTP server.
describe("over real HTTP", () => {
  const servers: http.Server[] = [];
  afterEach(async () => {
    for (const s of servers.splice(0)) {
      s.closeAllConnections();
      await new Promise<void>((r) => s.close(() => r()));
    }
  });

  async function serve(handler: http.RequestListener): Promise<string> {
    const server = http.createServer(handler);
    servers.push(server);
    await new Promise<void>((r) => server.listen(0, "127.0.0.1", r));
    return `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
  }

  const row = (id: number, message: string) => `${JSON.stringify(logRow(id, { message }))}\n`;

  test("lines are read as they arrive, split across chunks and multi-byte characters, until the client stops", async () => {
    const seen: { url: string; headers: http.IncomingHttpHeaders }[] = [];
    let closed = false;
    const url = await serve((req, res) => {
      seen.push({ url: req.url ?? "", headers: req.headers });
      res.writeHead(200, { "content-type": "application/x-ndjson" });
      const first = Buffer.from(row(1, "héllo wörld ✓"));
      // Cut in the middle of a line and of a multi-byte character (the "é" is two bytes).
      const cut = first.indexOf(0xc3) + 1;
      res.write(first.subarray(0, cut));
      setTimeout(() => res.write(first.subarray(cut)), 30);
      setTimeout(() => res.write(row(2, "second") + row(3, "third").slice(0, 20)), 80);
      setTimeout(() => res.write(row(3, "third").slice(20)), 130);
      req.on("close", () => {
        closed = true;
      });
    });
    const out = recorder();
    const err = recorder();
    let stop!: () => void;
    const followStop = new Promise<void>((r) => {
      stop = r;
    });
    const done = main(["logs", "--follow", "--url", url, "--function", "addNote"], { stdout: out, stderr: err, env: ENV, cwd: "/tmp" }, { followStop });
    await waitFor(() => out.text().includes("third"), "all three lines", 5000);
    expect(out.writes).toHaveLength(3);
    expect(out.text()).toContain("héllo wörld ✓");
    expect(out.text()).not.toContain("�");
    stop();
    expect(await done).toBe(0);
    // Stopping closes the socket: the server sees the request end.
    await waitFor(() => closed, "the server to see the stream closed");
    expect(err.text()).toBe("");
    expect(seen).toHaveLength(1);
    const s = seen[0]!;
    expect(s.url).toBe("/admin/logs?function=addNote&limit=100&follow=1");
    expect(s.headers.authorization).toBe(`Bearer ${TOKEN}`);
    expect(s.headers.accept).toBe("application/x-ndjson");
    expect(s.headers["user-agent"]).toMatch(/^vitral-cli\/0\.0\.0 (node|bun)\//);
    for (const header of ["origin", "cookie", "referer", "sec-fetch-mode", "sec-fetch-site", "sec-fetch-dest"]) expect(s.headers[header]).toBeUndefined();
  });

  test("the engine's error line over the wire fails the command, and a final line without a line break is read", async () => {
    const url = await serve((_req, res) => {
      res.writeHead(200, { "content-type": "application/x-ndjson" });
      res.write(row(1, "one"));
      res.end('{"error":"internal error"}\n');
    });
    const out = recorder();
    const err = recorder();
    expect(await main(["logs", "--follow", "--url", url], { stdout: out, stderr: err, env: ENV, cwd: "/tmp" }, {})).toBe(1);
    expect(out.text()).toContain("one");
    expect(out.text()).not.toContain("internal error");
    expect(err.text()).toContain("the engine ended the log stream: internal error");

    const bare = await serve((_req, res) => {
      res.writeHead(200);
      res.end(JSON.stringify(logRow(7, { message: "no break" })));
    });
    const out2 = recorder();
    expect(await main(["logs", "--follow", "--url", bare], { stdout: out2, stderr: recorder(), env: ENV, cwd: "/tmp" }, {})).toBe(0);
    expect(out2.text()).toContain("no break");
  });

  test("a non-2xx answer is the engine's error, with no log lines", async () => {
    const url = await serve((_req, res) => {
      res.writeHead(401);
      res.end();
    });
    const err = recorder();
    const out = recorder();
    expect(await main(["logs", "--follow", "--url", url], { stdout: out, stderr: err, env: ENV, cwd: "/tmp" }, {})).toBe(1);
    expect(err.text()).toContain("HTTP 401");
    expect(err.text()).toContain("rejected the admin token");
    expect(out.text()).toBe("");
  });

  test("the connection dropping mid-stream is a failure, not a clean end", async () => {
    const url = await serve((req, res) => {
      res.writeHead(200, { "content-type": "application/x-ndjson" });
      res.write(row(1, "one"));
      setTimeout(() => req.socket.destroy(), 40);
    });
    const err = recorder();
    const out = recorder();
    expect(await main(["logs", "--follow", "--url", url], { stdout: out, stderr: err, env: ENV, cwd: "/tmp" }, {})).toBe(1);
    expect(out.text()).toContain("one");
    // The engine had answered, so it is not reported as an engine that cannot be reached.
    expect(err.text()).toContain("the log stream from");
    expect(err.text()).toContain("was cut:");
    expect(err.text()).not.toContain("cannot reach");
  });

  test("a line over the cap after the status is a cut stream too", async () => {
    const url = await serve((_req, res) => {
      res.writeHead(200);
      res.write("y".repeat(5000));
    });
    const err = nodeStreamTransport({ url, headers: {}, body: "", maxLineBytes: 1024, onLine: () => {} });
    await expect(err).rejects.toMatchObject({ name: "StreamCutError" });
  });

  test("a 200 answer that is not a log stream fails instead of printing blank lines", async () => {
    const url = await serve((_req, res) => {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ logs: [logRow(1)] }));
    });
    const err = recorder();
    const out = recorder();
    expect(await main(["logs", "--follow", "--url", url], { stdout: out, stderr: err, env: ENV, cwd: "/tmp" }, {})).toBe(1);
    expect(out.text()).toBe("");
    expect(err.text()).toContain("not a log stream");
  });

  test("a stream that stays quiet for longer than Node's 5 s default socket timeout stays open", async () => {
    const url = await serve((_req, res) => {
      res.writeHead(200, { "content-type": "application/x-ndjson" });
      res.write(row(1, "before"));
      setTimeout(() => res.end(row(2, "after the quiet")), 5600);
    });
    const out = recorder();
    expect(await main(["logs", "--follow", "--url", url], { stdout: out, stderr: recorder(), env: ENV, cwd: "/tmp" }, {})).toBe(0);
    expect(out.text()).toContain("before");
    expect(out.text()).toContain("after the quiet");
  }, 15000);

  test("an unreachable engine over the real transport fails cleanly", async () => {
    const err = recorder();
    expect(await main(["logs", "--follow", "--url", "http://127.0.0.1:9"], { stdout: recorder(), stderr: err, env: ENV, cwd: "/tmp" }, {})).toBe(1);
    expect(err.text()).toContain("cannot reach the engine at http://127.0.0.1:9");
  });

  test("the transport has no overall timeout or size cap, but a single line is capped", async () => {
    const url = await serve((_req, res) => {
      res.writeHead(200);
      // 3 KiB of short lines in total, far above the 1 KiB line cap below, and a stream that stays open.
      for (let i = 0; i < 100; i++) res.write(`${"x".repeat(30)}\n`);
    });
    const lines: string[] = [];
    const ac = new AbortController();
    const run = nodeStreamTransport({ url, headers: {}, body: "", signal: ac.signal, maxLineBytes: 1024, onLine: (l) => lines.push(l) });
    await waitFor(() => lines.length === 100, "100 lines");
    ac.abort();
    expect(await run).toMatchObject({ status: 200, aborted: true });

    const long = await serve((_req, res) => {
      res.writeHead(200);
      res.write("y".repeat(5000));
    });
    await expect(nodeStreamTransport({ url: long, headers: {}, body: "", maxLineBytes: 1024, onLine: () => {} })).rejects.toThrow(/longer than 1024 bytes/);
  });

  test("an error thrown by the line callback closes the stream and is what the transport rejects with", async () => {
    let closed = false;
    const url = await serve((req, res) => {
      res.writeHead(200);
      res.write("a\nb\n");
      req.on("close", () => {
        closed = true;
      });
    });
    await expect(
      nodeStreamTransport({
        url,
        headers: {},
        body: "",
        onLine: (l) => {
          if (l === "b") throw new Error("stop here");
        },
      }),
    ).rejects.toThrow("stop here");
    await waitFor(() => closed, "the server to see the stream closed");
  });

  test("an already aborted signal sends nothing", async () => {
    let hits = 0;
    const url = await serve((_req, res) => {
      hits++;
      res.end();
    });
    const ac = new AbortController();
    ac.abort();
    expect(await nodeStreamTransport({ url, headers: {}, body: "", signal: ac.signal, onLine: () => {} })).toEqual({ status: 0, text: "", aborted: true });
    expect(hits).toBe(0);
  });
});
