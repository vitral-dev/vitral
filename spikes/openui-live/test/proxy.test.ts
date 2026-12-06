import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { spawn, spawnSync, type ChildProcess } from "node:child_process";
import http from "node:http";
import type { AddressInfo } from "node:net";
import { fileURLToPath } from "node:url";
import {
  ALLOWED_ORIGINS,
  ConfigError,
  MAX_BODY_BYTES,
  MAX_LINE_BYTES,
  MAX_REQUEST_CHARS,
  MAX_RESPONSE_CHARS,
  MAX_UPSTREAM_BYTES,
  TOTAL_TIMEOUT_MS,
  createProxy,
  readConfig,
  startProxy,
} from "../server/llm-proxy.mjs";
import { buildSystemPrompt } from "../src/prompt";

// A made-up key. It is looked for in everything the proxy says, to the page and to its log.
const KEY = "test-key-7f3a9c-must-never-leave";
const ORIGIN = ALLOWED_ORIGINS[0]!;

interface Seen {
  path: string;
  headers: http.IncomingHttpHeaders;
  body: { model: string; stream: boolean; messages: { role: string; content: string }[] };
}

const script = fileURLToPath(new URL("../server/llm-proxy.mjs", import.meta.url));

let upstream: http.Server;
let proxy: Child;
let upstreamReceived: Seen[] = [];
/** What the stub answers next: set by each test. */
let answer: (res: http.ServerResponse) => void = () => {};

const listening = (server: http.Server) => new Promise<number>((resolve) => server.listen(0, "127.0.0.1", () => resolve((server.address() as AddressInfo).port)));

const chunk = (text: string) => `data: ${JSON.stringify({ choices: [{ delta: { content: text } }] })}\n\n`;

interface Child {
  port: number;
  /** Everything the process printed, to stdout and stderr. */
  output: () => string;
  stop: () => void;
}

/** Runs server/llm-proxy.mjs the way `bun run proxy` does, under Node, with only the variables given. */
async function startChild(env: Record<string, string>): Promise<Child> {
  const child: ChildProcess = spawn("node", [script], { env: { PATH: process.env.PATH ?? "", GENUI_PROXY_PORT: "0", ...env }, stdio: ["ignore", "pipe", "pipe"] });
  let output = "";
  const port = await new Promise<number>((resolve, reject) => {
    const read = (data: Buffer) => {
      output += data.toString("utf8");
      const found = /listens on http:\/\/127\.0\.0\.1:(\d+)\//.exec(output);
      if (found) resolve(Number(found[1]));
    };
    child.stdout?.on("data", read);
    child.stderr?.on("data", read);
    child.on("exit", (code) => reject(new Error(`the proxy exited with ${code}: ${output}`)));
    setTimeout(() => reject(new Error(`the proxy did not start: ${output}`)), 15_000);
  });
  return { port, output: () => output, stop: () => void child.kill() };
}

beforeAll(async () => {
  upstream = http.createServer((req, res) => {
    const parts: Buffer[] = [];
    req.on("data", (part) => parts.push(part));
    req.on("end", () => {
      upstreamReceived.push({ path: req.url ?? "", headers: req.headers, body: JSON.parse(Buffer.concat(parts).toString("utf8")) });
      answer(res);
    });
  });
  const upstreamPort = await listening(upstream);
  proxy = await startChild({ LLM_API_KEY: KEY, LLM_BASE_URL: `http://127.0.0.1:${upstreamPort}/v1/`, LLM_MODEL: "stub-model" });
});

afterAll(() => {
  proxy.stop();
  upstream.close();
});

interface Reply {
  status: number;
  headers: http.IncomingHttpHeaders;
  body: string;
}

/** One request to the proxy, with full control of the headers (a browser sets Origin and Host itself). */
function call(options: { method?: string; path?: string; headers?: Record<string, string>; body?: string | Buffer; port?: number; origin?: string | null } = {}): Promise<Reply> {
  const port = options.port ?? proxy.port;
  const body = options.body ?? JSON.stringify({ request: "deals by stage" });
  return new Promise((resolve, reject) => {
    const req = http.request(
      { host: "127.0.0.1", port, method: options.method ?? "POST", path: options.path ?? "/api/generate", headers: { ...(options.origin === null ? {} : { origin: ORIGIN }), "content-type": "application/json", ...options.headers } },
      (res) => {
        const parts: Buffer[] = [];
        res.on("data", (part) => parts.push(part));
        res.on("end", () => resolve({ status: res.statusCode ?? 0, headers: res.headers, body: Buffer.concat(parts).toString("utf8") }));
      },
    );
    req.on("error", reject);
    req.end(options.method === "GET" ? undefined : body);
  });
}

/** The text pieces of a server-sent-events body. */
const pieces = (body: string) => [...body.matchAll(/^data: (.*)$/gm)].map((match) => JSON.parse(match[1]!) as string).join("");

function expectNoKey(reply: Reply) {
  expect(reply.body).not.toContain(KEY);
  expect(JSON.stringify(reply.headers)).not.toContain(KEY);
}

describe("the proxy relays a request to the model", () => {
  test("streams the model's text back as server-sent events, with the system prompt added", async () => {
    upstreamReceived = [];
    answer = (res) => {
      res.writeHead(200, { "content-type": "text/event-stream" });
      res.write(chunk('root = Screen("A", '));
      res.write(chunk("[])\n"));
      res.write("data: [DONE]\n\n");
      res.end();
    };
    const reply = await call();
    expect(reply.status).toBe(200);
    expect(reply.headers["content-type"]).toBe("text/event-stream");
    expect(pieces(reply.body)).toBe('root = Screen("A", [])\n');
    expect(reply.body).toContain("event: done");
    expectNoKey(reply);

    expect(upstreamReceived).toHaveLength(1);
    const seen = upstreamReceived[0]!;
    expect(seen.path).toBe("/v1/chat/completions");
    expect(seen.headers.authorization).toBe(`Bearer ${KEY}`); // the key goes to the model service, and only there
    expect(seen.body.model).toBe("stub-model");
    expect(seen.body.stream).toBe(true);
    expect(seen.body.messages).toEqual([
      { role: "system", content: buildSystemPrompt() },
      { role: "user", content: "deals by stage" },
    ]);
  });

  test("never logs the key, the request or a header", async () => {
    answer = (res) => res.end();
    await call({ body: JSON.stringify({ request: "a request nobody should find in a log" }) });
    const logged = proxy.output();
    expect(logged).not.toContain(KEY);
    expect(logged).not.toContain("a request nobody should find");
    expect(logged.toLowerCase()).not.toContain("authorization");
    expect(logged).toContain("127.0.0.1");
  });

  test("listens on 127.0.0.1 only", async () => {
    expect(proxy.output()).toContain("http://127.0.0.1:");
    const server = await startProxy({ env: { LLM_API_KEY: KEY, LLM_BASE_URL: "https://api.example/v1", LLM_MODEL: "m", GENUI_PROXY_PORT: "0" }, log: () => {} });
    expect((server.address() as AddressInfo).address).toBe("127.0.0.1");
    server.close();
  });
});

describe("what the model service does wrong", () => {
  test("an error status becomes a short message with nothing of the upstream answer, headers or key", async () => {
    answer = (res) => {
      res.writeHead(401, { "content-type": "application/json", "x-echo": `Bearer ${KEY}` });
      res.end(JSON.stringify({ error: { message: `Incorrect API key provided: ${KEY}` } }));
    };
    const reply = await call();
    expect(reply.status).toBe(502);
    expect(JSON.parse(reply.body)).toEqual({ error: "The model service answered with status 401." });
    expectNoKey(reply);
    expect(reply.headers["x-echo"]).toBeUndefined();
    expect(proxy.output()).not.toContain(KEY);
  });

  test("an answer longer than the cap is cut, with an error event", async () => {
    answer = (res) => {
      res.writeHead(200, { "content-type": "text/event-stream" });
      let open = true;
      res.on("close", () => void (open = false));
      res.on("error", () => void (open = false));
      const write = () => {
        if (!open) return;
        res.write(chunk("x".repeat(1000)));
        setTimeout(write, 1);
      };
      write();
    };
    const reply = await call();
    expect(reply.status).toBe(200);
    expect(reply.body).toContain("event: error");
    expect(reply.body).toContain("was cut");
    expect(pieces(reply.body).replace(/^x+/, "").startsWith("The answer was longer")).toBe(true);
    const relayed = [...reply.body.matchAll(/^data: ("x+")$/gm)].reduce((total, match) => total + JSON.parse(match[1]!).length, 0);
    expect(relayed).toBeLessThanOrEqual(MAX_RESPONSE_CHARS);
  });

  test("a model service that is not there is a 502 with a plain message", async () => {
    const lonely = await startChild({ LLM_API_KEY: KEY, LLM_BASE_URL: "http://127.0.0.1:1/v1", LLM_MODEL: "m" });
    try {
      const reply = await call({ port: lonely.port });
      expect(reply.status).toBe(502);
      expect(JSON.parse(reply.body)).toEqual({ error: "Could not reach the model service." });
      expectNoKey(reply);
      expect(lonely.output()).not.toContain(KEY);
    } finally {
      lonely.stop();
    }
  });
});

describe("timeouts: the first byte, then the silence between chunks", () => {
  // A proxy in this process with short timeouts, in front of its own stub model service.
  const FIRST_BYTE_MS = 300;
  const IDLE_MS = 300;
  let stub: http.Server;
  let timed: http.Server;
  let timedPort = 0;
  let behave: (res: http.ServerResponse) => void = () => {};

  beforeAll(async () => {
    stub = http.createServer((req, res) => {
      req.resume();
      req.on("end", () => behave(res));
    });
    const stubPort = await listening(stub);
    const config = readConfig({ LLM_API_KEY: KEY, LLM_BASE_URL: `http://127.0.0.1:${stubPort}/v1`, LLM_MODEL: "stub-model" });
    timed = createProxy({ config, systemPrompt: "prompt", log: () => {}, timeouts: { firstByteMs: FIRST_BYTE_MS, idleMs: IDLE_MS } });
    timedPort = await listening(timed);
  });

  afterAll(() => {
    timed.closeAllConnections();
    timed.close();
    stub.closeAllConnections();
    stub.close();
  });

  /** Writes `count` chunks, one every `everyMs`, then `[DONE]`. Stops if the proxy hangs up. */
  const steady = (count: number, everyMs: number) => (res: http.ServerResponse) => {
    res.writeHead(200, { "content-type": "text/event-stream" });
    let sent = 0;
    const next = () => {
      if (res.destroyed) return;
      if (sent === count) {
        res.write("data: [DONE]\n\n");
        return void res.end();
      }
      res.write(chunk(`piece${sent++} `));
      setTimeout(next, everyMs);
    };
    next();
  };

  test("a slow but steady answer, longer in all than either timeout, arrives whole", async () => {
    // 10 chunks, 100 ms apart: about a second in all, with a gap well under the 300 ms idle timeout.
    behave = steady(10, 100);
    const started = Date.now();
    const reply = await call({ port: timedPort });
    expect(Date.now() - started).toBeGreaterThan(FIRST_BYTE_MS + IDLE_MS);
    expect(reply.status).toBe(200);
    expect(reply.body).toContain("event: done");
    expect(reply.body).not.toContain("event: error");
    expect(pieces(reply.body)).toBe(Array.from({ length: 10 }, (_, i) => `piece${i} `).join(""));
  });

  test("a model service that sends nothing at all is a 504 that says it timed out", async () => {
    behave = () => {}; // never answers
    const reply = await call({ port: timedPort });
    expect(reply.status).toBe(504);
    expect(JSON.parse(reply.body)).toEqual({ error: "The model service timed out." });
    expectNoKey(reply);
  });

  test("a model service that sends headers but never a chunk also times out on the first byte", async () => {
    behave = (res) => {
      res.writeHead(200, { "content-type": "text/event-stream" });
      res.flushHeaders();
    };
    const reply = await call({ port: timedPort });
    expect(reply.status).toBe(200);
    expect(reply.body).toContain("event: error");
    expect(reply.body).toContain("The model service timed out.");
  });

  test("a model service that starts and then goes quiet is reported as timed out, after what it sent", async () => {
    behave = (res) => {
      res.writeHead(200, { "content-type": "text/event-stream" });
      res.write(chunk("root = Screen("));
    };
    const reply = await call({ port: timedPort });
    expect(reply.status).toBe(200);
    expect(reply.body).toContain('data: "root = Screen("');
    expect(reply.body).toContain("event: error");
    expect(reply.body).toContain("The model service timed out.");
    expect(reply.body).not.toContain("event: done");
    expect(reply.body).not.toContain("stopped answering");
  });

  test("the cap on the size of an answer still applies to a steady one", async () => {
    behave = (res) => {
      res.writeHead(200, { "content-type": "text/event-stream" });
      const write = () => {
        if (res.destroyed) return;
        res.write(chunk("y".repeat(2000)));
        setTimeout(write, 5);
      };
      write();
    };
    const reply = await call({ port: timedPort });
    expect(reply.body).toContain("was cut");
    expect(reply.body).not.toContain("timed out");
  });
});

describe("an answer must end properly to be called done", () => {
  const finish = (reason: string | null) => `data: ${JSON.stringify({ choices: [{ delta: {}, finish_reason: reason }] })}\n\n`;

  test("a stream that closes without [DONE] ends with an error event, after what it sent, never `done`", async () => {
    answer = (res) => {
      res.writeHead(200, { "content-type": "text/event-stream" });
      res.write(chunk("root = Screen("));
      res.end(); // the model service hangs up
    };
    const reply = await call();
    expect(reply.status).toBe(200);
    expect(pieces(reply.body)).toContain("root = Screen(");
    expect(reply.body).toContain("event: error");
    expect(reply.body).toContain("The answer ended early.");
    expect(reply.body).not.toContain("event: done");
  });

  test("an empty stream is also an early end", async () => {
    answer = (res) => {
      res.writeHead(200, { "content-type": "text/event-stream" });
      res.end();
    };
    const reply = await call();
    expect(reply.body).toContain("The answer ended early.");
    expect(reply.body).not.toContain("event: done");
  });

  test('finish_reason "length" is an error that says so, even when [DONE] follows', async () => {
    answer = (res) => {
      res.writeHead(200, { "content-type": "text/event-stream" });
      res.write(chunk("root = Screen("));
      res.write(finish("length"));
      res.end("data: [DONE]\n\n");
    };
    const reply = await call();
    expect(reply.body).toContain("event: error");
    expect(reply.body).toContain("The model stopped at its length limit.");
    expect(reply.body).not.toContain("event: done");
    expect(reply.body).not.toContain("ended early");
  });

  test('any other finish_reason, such as "content_filter", is an error that names it, even when [DONE] follows', async () => {
    answer = (res) => {
      res.writeHead(200, { "content-type": "text/event-stream" });
      res.write(chunk("root = Screen("));
      res.write(finish("content_filter"));
      res.end("data: [DONE]\n\n");
    };
    const reply = await call();
    expect(reply.body).toContain("event: error");
    expect(reply.body).toContain("The model stopped early (content_filter).");
    expect(reply.body).not.toContain("event: done");
  });

  test('finish_reason "tool_calls" and a null one are not errors', async () => {
    for (const reason of ["tool_calls", null]) {
      answer = (res) => {
        res.writeHead(200, { "content-type": "text/event-stream" });
        res.write(chunk("ok"));
        res.write(finish(reason));
        res.end("data: [DONE]\n\n");
      };
      const reply = await call();
      expect(reply.body).toContain("event: done");
      expect(reply.body).not.toContain("event: error");
    }
  });

  test('finish_reason "stop" then [DONE] is done, and so is a final [DONE] line with no newline after it', async () => {
    answer = (res) => {
      res.writeHead(200, { "content-type": "text/event-stream" });
      res.write(chunk("ok"));
      res.write(finish("stop"));
      res.end("data: [DONE]\n\n");
    };
    const stopped = await call();
    expect(pieces(stopped.body)).toBe("ok");
    expect(stopped.body).toContain("event: done");
    expect(stopped.body).not.toContain("event: error");

    answer = (res) => {
      res.writeHead(200, { "content-type": "text/event-stream" });
      res.write(chunk("ok"));
      res.end("data: [DONE]");
    };
    const bare = await call();
    expect(bare.body).toContain("event: done");
    expect(bare.body).not.toContain("event: error");
  });
});

describe("limits on what is read and on the time of the whole answer", () => {
  const TOTAL_MS = 600;
  const UPSTREAM_BYTES = 5000;
  const LINE_BYTES = 2000;
  let stub: http.Server;
  let limited: http.Server;
  let limitedPort = 0;
  let behave: (res: http.ServerResponse) => void = () => {};

  beforeAll(async () => {
    stub = http.createServer((req, res) => {
      req.resume();
      req.on("end", () => behave(res));
    });
    const stubPort = await listening(stub);
    const config = readConfig({ LLM_API_KEY: KEY, LLM_BASE_URL: `http://127.0.0.1:${stubPort}/v1`, LLM_MODEL: "stub-model" });
    limited = createProxy({
      config,
      systemPrompt: "prompt",
      log: () => {},
      // Idle and first-byte timeouts far above the total, so only the total can stop a steady answer.
      timeouts: { firstByteMs: 5000, idleMs: 5000, totalMs: TOTAL_MS },
      limits: { upstreamBytes: UPSTREAM_BYTES, lineBytes: LINE_BYTES },
    });
    limitedPort = await listening(limited);
  });

  afterAll(() => {
    limited.closeAllConnections();
    limited.close();
    stub.closeAllConnections();
    stub.close();
  });

  /** Writes `part` every `everyMs` until the proxy hangs up. */
  const forever = (part: () => string, everyMs = 5) => (res: http.ServerResponse) => {
    res.writeHead(200, { "content-type": "text/event-stream" });
    const write = () => {
      if (res.destroyed) return;
      res.write(part());
      setTimeout(write, everyMs);
    };
    write();
  };

  test("the defaults: five minutes in all, 1 MB read, 64 KB for a line without its end", () => {
    expect(TOTAL_TIMEOUT_MS).toBe(300_000);
    expect(MAX_UPSTREAM_BYTES).toBe(1_000_000);
    expect(MAX_LINE_BYTES).toBe(65_536);
  });

  test("more raw bytes than the cap, even if none of them is text, cut the answer", async () => {
    behave = forever(() => `: ${"p".repeat(500)}\n\n`); // comment lines: they carry no text
    const reply = await call({ port: limitedPort });
    expect(reply.status).toBe(200);
    expect(reply.body).toContain("event: error");
    expect(reply.body).toContain("was cut");
    expect(reply.body).not.toContain("event: done");
    expect(reply.body).not.toContain("timed out");
  });

  test("a line that grows without an end is cut", async () => {
    behave = (res) => {
      res.writeHead(200, { "content-type": "text/event-stream" });
      res.write(chunk("first"));
      res.write(`data: ${"z".repeat(LINE_BYTES + 500)}`); // no newline, and nothing after it
    };
    const reply = await call({ port: limitedPort });
    expect(pieces(reply.body)).toContain("first");
    expect(reply.body).toContain("event: error");
    expect(reply.body).toContain("was cut");
    expect(reply.body).not.toContain("event: done");
    expect(reply.body).not.toContain("timed out");
  });

  test("a steady answer that never ends is stopped by the limit on the whole answer", async () => {
    behave = forever(() => chunk("."), 40); // about 40 bytes every 40 ms: far under the byte cap
    const started = Date.now();
    const reply = await call({ port: limitedPort });
    const took = Date.now() - started;
    expect(took).toBeGreaterThanOrEqual(TOTAL_MS - 200);
    expect(took).toBeLessThan(TOTAL_MS + 3000);
    expect(reply.body).toContain("event: error");
    expect(reply.body).toContain("The answer took too long and was cut.");
    expect(reply.body).not.toContain("event: done");
    expectNoKey(reply);
  });

  test("a model service that is silent from the start is a 504 when the whole-answer limit is the shortest", async () => {
    behave = () => {};
    const reply = await call({ port: limitedPort });
    expect(reply.status).toBe(504);
    expect(JSON.parse(reply.body)).toEqual({ error: "The model service timed out." });
  });
});

describe("who may call it, and how much", () => {
  test("only the Vite dev origin: another origin or none is refused, and nothing reaches the model", async () => {
    upstreamReceived = [];
    for (const origin of ["https://evil.example", "http://localhost:5174", "http://localhost:5173.evil.example", "null"]) {
      const reply = await call({ headers: { origin } });
      expect(reply.status).toBe(403);
      expectNoKey(reply);
    }
    const noOrigin = await call({ origin: null });
    expect(noOrigin.status).toBe(403);
    expect(upstreamReceived).toHaveLength(0);
    // It adds no CORS header: the page reaches it through the Vite proxy, from the same origin.
    expect((await call({ headers: { origin: "https://evil.example" } })).headers["access-control-allow-origin"]).toBeUndefined();
  });

  test("both Vite dev origins are accepted", async () => {
    answer = (res) => res.end("data: [DONE]\n\n");
    for (const origin of ALLOWED_ORIGINS) expect((await call({ headers: { origin } })).status).toBe(200);
  });

  test("only for this machine: another Host header is refused (DNS rebinding)", async () => {
    upstreamReceived = [];
    expect((await call({ headers: { host: "rebind.example:8788" } })).status).toBe(403);
    expect((await call({ headers: { host: "localhost:5173" } })).status).not.toBe(403);
    expect(upstreamReceived.every((seen) => seen.body.messages[1]!.content !== "")).toBe(true);
  });

  test("a request of more than the cap is refused, and one at the cap is not", async () => {
    upstreamReceived = [];
    answer = (res) => res.end("data: [DONE]\n\n");
    const over = await call({ body: JSON.stringify({ request: "x".repeat(MAX_REQUEST_CHARS + 1) }) });
    expect(over.status).toBe(413);
    expect(JSON.parse(over.body).error).toContain(String(MAX_REQUEST_CHARS));
    expect(upstreamReceived).toHaveLength(0);
    const exact = await call({ body: JSON.stringify({ request: "x".repeat(MAX_REQUEST_CHARS) }) });
    expect(exact.status).toBe(200);
    expect(upstreamReceived).toHaveLength(1);
  });

  test("a body larger than the byte cap is refused before it is read in full", async () => {
    upstreamReceived = [];
    const reply = await call({ body: JSON.stringify({ request: "x", padding: "y".repeat(MAX_BODY_BYTES * 4) }) });
    expect(reply.status).toBe(413);
    expect(upstreamReceived).toHaveLength(0);
  });

  test("anything else is refused plainly", async () => {
    expect((await call({ method: "GET" })).status).toBe(405);
    expect((await call({ path: "/other" })).status).toBe(404);
    expect((await call({ headers: { "content-type": "text/plain" } })).status).toBe(415);
    expect((await call({ body: "not json" })).status).toBe(400);
    expect((await call({ body: JSON.stringify({ request: 5 }) })).status).toBe(400);
    expect((await call({ body: JSON.stringify({ request: "   " }) })).status).toBe(400);
    const odd = await call({ headers: { host: "bad host" } });
    expect(odd.status).toBe(403);
  });
});

describe("starting it", () => {
  const run = (env: Record<string, string>) =>
    spawnSync("node", [script], { env: { PATH: process.env.PATH ?? "", ...env }, encoding: "utf8", timeout: 20_000 });

  test("refuses to start without a key, and says so without printing any value", () => {
    const result = run({ LLM_BASE_URL: "https://distinctive-host.example/v1", LLM_MODEL: "distinctive-model" });
    expect(result.status).toBe(1);
    expect(result.stderr).toContain("LLM_API_KEY is not set");
    expect(result.stdout + result.stderr).not.toContain("distinctive-host");
    expect(result.stdout + result.stderr).not.toContain("distinctive-model");
  });

  test("refuses a base URL that is unsafe or malformed, naming the variable and not its value", () => {
    const bad = ["http://remote.example/v1", "not a url", "https://user:pass@remote.example/v1", "ftp://remote.example"];
    for (const value of bad) {
      let message = "";
      try {
        readConfig({ LLM_API_KEY: KEY, LLM_BASE_URL: value, LLM_MODEL: "m" });
      } catch (error) {
        expect(error).toBeInstanceOf(ConfigError);
        message = (error as Error).message;
      }
      expect(message).toContain("LLM_BASE_URL");
      expect(message).not.toContain(KEY);
      expect(message).not.toContain("remote.example");
      expect(message).not.toContain("user:pass");
    }
    expect(() => readConfig({ LLM_API_KEY: KEY, LLM_BASE_URL: "http://localhost:11434/v1", LLM_MODEL: "m" })).not.toThrow();
    expect(() => readConfig({ LLM_API_KEY: KEY, LLM_BASE_URL: "https://api.example/v1" })).toThrow("LLM_MODEL");
    expect(() => readConfig({ LLM_API_KEY: KEY, LLM_BASE_URL: "https://api.example/v1", LLM_MODEL: "m", GENUI_PROXY_PORT: "99999" })).toThrow("GENUI_PROXY_PORT");
  });
});
