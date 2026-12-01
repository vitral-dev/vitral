/**
 * The logs route through the console proxy: allowlist, query names, the
 * NDJSON follow relayed as a stream, and the engine request ending with the
 * browser's.
 */

import { describe, expect, test } from "bun:test";
import { createConsoleServer, createEngineClient, DEFAULT_ENGINE_TIMEOUT_MS } from "../src/server";
import { ADMIN_TOKEN, apiRequest, ENGINE_URL, engineJson, mockEngine, SESSION_SECRET, signIn, testServer } from "./helpers";

const ROW = {
  id: 41,
  ts: "2026-12-01T10:00:00.123Z",
  execId: "exec-1",
  function: "charge",
  kind: "mutation",
  tenant: "acme",
  level: "info",
  message: "charging [redacted]",
  ok: true,
};

const encoder = new TextEncoder();
const line = (value: unknown) => encoder.encode(`${JSON.stringify(value)}\n`);

/** Engine double: `/admin/data/tables` for sign-in, and `logs` for `/admin/logs`. */
function logsEngine(logs: (request: Request) => Response | Promise<Response>) {
  return mockEngine((request) => {
    if (request.headers.get("authorization") !== `Bearer ${ADMIN_TOKEN}`) return engineJson(401, { error: "no autorizado" });
    const path = new URL(request.url).pathname;
    if (path === "/admin/data/tables") return engineJson(200, { tables: [] });
    if (path === "/admin/logs") return logs(request);
    return engineJson(404, { error: "no encontrado" });
  });
}

/** A stream the test feeds by hand, and whether the reader cancelled it. */
function controlledStream() {
  let controller!: ReadableStreamDefaultController<Uint8Array>;
  const state = { cancelled: false };
  const stream = new ReadableStream<Uint8Array>({
    start(c) {
      controller = c;
    },
    cancel() {
      state.cancelled = true;
    },
  });
  return { stream, push: (chunk: Uint8Array) => controller.enqueue(chunk), close: () => controller.close(), state };
}

function ndjson(stream: ReadableStream<Uint8Array>, status = 200): Response {
  return new Response(stream, { status, headers: { "content-type": "application/x-ndjson", "cache-control": "no-store" } });
}

async function waitUntil(check: () => boolean, ms = 2000): Promise<void> {
  const deadline = Date.now() + ms;
  while (!check()) {
    if (Date.now() > deadline) throw new Error("condition not met in time");
    await Bun.sleep(5);
  }
}

describe("logs proxy", () => {
  test("GET /api/engine/admin/logs is allowed and forwards only the documented query names", async () => {
    const engine = logsEngine(() => engineJson(200, { logs: [ROW] }, { "cache-control": "no-store" }));
    const { app } = testServer(engine);
    const cookie = await signIn(app);
    const response = await app.fetch(
      apiRequest(
        "/api/engine/admin/logs?function=charge&tenant=acme&level=warn&since=2h&after=40&limit=50&token=x&evil=1&cursor=c&LEVEL=x",
        { cookie, headers: { origin: "http://console.test", "sec-fetch-site": "same-origin" } },
      ),
    );
    expect(response.status).toBe(200);
    expect(response.headers.get("cache-control")).toBe("no-store");
    expect(await response.json()).toEqual({ logs: [ROW] });

    const forwarded = engine.requests.at(-1);
    const url = new URL(forwarded?.url ?? "");
    expect(`${url.origin}${url.pathname}`).toBe(`${ENGINE_URL}/admin/logs`);
    expect([...url.searchParams.keys()].sort()).toEqual(["after", "function", "level", "limit", "since", "tenant"]);
    expect(url.searchParams.get("level")).toBe("warn");
    expect(forwarded?.method).toBe("GET");
    expect(forwarded?.headers.authorization).toBe(`Bearer ${ADMIN_TOKEN}`);
    expect(forwarded?.headers.accept).toBe("application/json");
    expect(forwarded?.headers["x-vitral-actor"]).toBe("console");
    expect(forwarded?.headers.origin).toBeUndefined();
    expect(forwarded?.headers.cookie).toBeUndefined();
    expect(forwarded?.headers["x-vitral-console"]).toBeUndefined();
    for (const name of Object.keys(forwarded?.headers ?? {})) expect(name.startsWith("sec-fetch-")).toBe(false);
  });

  test("without a session it is 401 and the engine is not called", async () => {
    const engine = logsEngine(() => engineJson(200, { logs: [] }));
    const { app } = testServer(engine);
    const response = await app.fetch(apiRequest("/api/engine/admin/logs?follow=1"));
    expect(response.status).toBe(401);
    expect(engine.requests).toHaveLength(0);
  });

  test("other methods are 405 and never reach the engine", async () => {
    const engine = logsEngine(() => engineJson(200, { logs: [] }));
    const { app } = testServer(engine);
    const cookie = await signIn(app);
    const before = engine.requests.length;
    for (const method of ["POST", "PUT", "DELETE", "PATCH"]) {
      const response = await app.fetch(apiRequest("/api/engine/admin/logs", { method, cookie, body: method === "DELETE" ? undefined : "{}" }));
      expect(response.status).toBe(405);
      expect(response.headers.get("allow")).toBe("GET");
    }
    expect(engine.requests.length).toBe(before);
  });

  test("a 400 from the engine (bad level) passes through as returned", async () => {
    const engine = logsEngine(() => engineJson(400, { error: 'level: "loud" (debug, log, info, warn, error)' }));
    const { app } = testServer(engine);
    const cookie = await signIn(app);
    const response = await app.fetch(apiRequest("/api/engine/admin/logs?level=loud", { cookie }));
    expect(response.status).toBe(400);
    expect((await response.json()).error).toContain("level");
  });

  test("an explicit route list still replaces the default", async () => {
    const engine = logsEngine(() => engineJson(200, { logs: [] }));
    const { app } = testServer(engine, { engineRoutes: [] });
    const cookie = await signIn(app);
    expect((await app.fetch(apiRequest("/api/engine/admin/logs", { cookie }))).status).toBe(404);
  });
});

describe("engine timeouts", () => {
  test("the default timeout is 30 s", () => {
    expect(DEFAULT_ENGINE_TIMEOUT_MS).toBe(30_000);
  });

  test("a non-follow logs call is bounded by the whole-call timeout and asks for JSON", async () => {
    const engine = logsEngine(
      (request) =>
        new Promise<Response>((_resolve, reject) => {
          request.signal.addEventListener("abort", () => reject(request.signal.reason));
        }),
    );
    const { app } = testServer(engine, { engineTimeoutMs: 40 });
    const cookie = await signIn(app);
    const started = Date.now();
    const response = await app.fetch(apiRequest("/api/engine/admin/logs?limit=10", { cookie }));
    expect(response.status).toBe(502);
    expect(Date.now() - started).toBeLessThan(2000);
    expect(engine.requests.at(-1)?.headers.accept).toBe("application/json");
  });

  test("a follow is only timed until the engine answers; the stream then outlives the timeout", async () => {
    const feed = controlledStream();
    const engine = logsEngine(() => ndjson(feed.stream));
    const { app } = testServer(engine, { engineTimeoutMs: 40 });
    const cookie = await signIn(app);
    const response = await app.fetch(apiRequest("/api/engine/admin/logs?follow=1", { cookie }));
    expect(response.status).toBe(200);
    const reader = (response.body as ReadableStream<Uint8Array>).getReader();
    await Bun.sleep(120); // three timeouts later
    feed.push(line(ROW));
    const { value } = await reader.read();
    expect(new TextDecoder().decode(value)).toBe(`${JSON.stringify(ROW)}\n`);
    feed.close();
    await reader.cancel();
  });

  test("a follow whose engine never answers ends as 502 after the timeout", async () => {
    const engine = logsEngine(
      (request) =>
        new Promise<Response>((_resolve, reject) => {
          request.signal.addEventListener("abort", () => reject(request.signal.reason));
        }),
    );
    const { app } = testServer(engine, { engineTimeoutMs: 40 });
    const cookie = await signIn(app);
    const response = await app.fetch(apiRequest("/api/engine/admin/logs?follow=1", { cookie }));
    expect(response.status).toBe(502);
  });

  test("createEngineClient: an ordinary call ignores a caller signal; a stream follows it", async () => {
    const seen: Request[] = [];
    const client = createEngineClient({
      baseUrl: ENGINE_URL,
      fetch: async (request) => {
        seen.push(request);
        return new Response("{}");
      },
    });
    const outer = new AbortController();
    await client.call({ method: "GET", path: "/admin/logs", token: ADMIN_TOKEN, signal: outer.signal });
    await client.call({ method: "GET", path: "/admin/logs", token: ADMIN_TOKEN, stream: true, signal: outer.signal });
    outer.abort();
    expect(seen[0]?.signal.aborted).toBe(false);
    expect(seen[0]?.headers.get("accept")).toBe("application/json");
    expect(seen[1]?.signal.aborted).toBe(true);
    expect(seen[1]?.headers.get("accept")).toContain("application/x-ndjson");
  });
});

describe("logs follow through the proxy", () => {
  test("NDJSON is relayed chunk by chunk, an engine error line included", async () => {
    const feed = controlledStream();
    let streams = 0;
    const engine = logsEngine(() => ndjson(feed.stream));
    const { app } = testServer(engine);
    const cookie = await signIn(app);
    const response = await app.fetch(apiRequest("/api/engine/admin/logs?follow=1&level=info&limit=5", { cookie }), {
      onStream: () => (streams += 1),
    });
    expect(response.status).toBe(200);
    expect(response.headers.get("content-type")).toBe("application/x-ndjson");
    expect(response.headers.get("cache-control")).toBe("no-store");
    expect(response.headers.get("x-accel-buffering")).toBe("no");
    expect(streams).toBe(1);

    const forwarded = new URL(engine.requests.at(-1)?.url ?? "");
    expect(forwarded.searchParams.get("follow")).toBe("1");
    expect(forwarded.searchParams.get("level")).toBe("info");
    expect(engine.requests.at(-1)?.headers.accept).toContain("application/x-ndjson");

    const reader = (response.body as ReadableStream<Uint8Array>).getReader();
    const decoder = new TextDecoder();
    feed.push(line(ROW));
    expect(decoder.decode((await reader.read()).value)).toBe(`${JSON.stringify(ROW)}\n`);
    // The second line has not been written yet: the relay did not wait for the whole body.
    const second = { ...ROW, id: 42, level: "error", message: "Uncaught Error: boom", ok: false };
    feed.push(line(second));
    expect(decoder.decode((await reader.read()).value)).toBe(`${JSON.stringify(second)}\n`);
    feed.push(line({ error: "error interno" }));
    feed.close();
    expect(decoder.decode((await reader.read()).value)).toBe('{"error":"error interno"}\n');
    expect((await reader.read()).done).toBe(true);
  });

  test("a non-follow call and a failed follow do not report a stream", async () => {
    let fail = false;
    const engine = logsEngine(() => (fail ? engineJson(500, { error: "error interno" }) : engineJson(200, { logs: [] })));
    const { app } = testServer(engine);
    const cookie = await signIn(app);
    let streams = 0;
    const info = { onStream: () => (streams += 1) };
    expect((await app.fetch(apiRequest("/api/engine/admin/logs", { cookie }), info)).status).toBe(200);
    expect((await app.fetch(apiRequest("/api/engine/admin/logs?follow=no", { cookie }), info)).status).toBe(200);
    fail = true;
    const failed = await app.fetch(apiRequest("/api/engine/admin/logs?follow=1", { cookie }), info);
    expect(failed.status).toBe(500);
    expect(await failed.json()).toEqual({ error: "error interno" });
    expect(streams).toBe(0);
  });

  test("aborting the browser request aborts the engine request", async () => {
    const feed = controlledStream();
    let engineSignal: AbortSignal | null = null;
    const engine = logsEngine((request) => {
      engineSignal = request.signal;
      return ndjson(feed.stream);
    });
    const { app } = testServer(engine);
    const cookie = await signIn(app);
    const browser = new AbortController();
    const response = await app.fetch(apiRequest("/api/engine/admin/logs?follow=1", { cookie, signal: browser.signal }));
    expect(response.status).toBe(200);
    expect(engineSignal).not.toBeNull();
    expect((engineSignal as AbortSignal | null)?.aborted).toBe(false);
    browser.abort();
    expect((engineSignal as AbortSignal | null)?.aborted).toBe(true);
  });

  test("cancelling the relayed body cancels the engine body", async () => {
    const feed = controlledStream();
    const engine = logsEngine(() => ndjson(feed.stream));
    const { app } = testServer(engine);
    const cookie = await signIn(app);
    const response = await app.fetch(apiRequest("/api/engine/admin/logs?follow=1", { cookie }));
    await response.body?.cancel();
    await waitUntil(() => feed.state.cancelled);
    expect(feed.state.cancelled).toBe(true);
  });

  test("a real socket: lines arrive one by one and closing the browser connection ends the engine request", async () => {
    let engineAborted = false;
    let push: ((chunk: Uint8Array) => void) | null = null;
    const engine = Bun.serve({
      hostname: "127.0.0.1",
      port: 0,
      idleTimeout: 0,
      fetch(request) {
        const path = new URL(request.url).pathname;
        if (request.headers.get("authorization") !== `Bearer ${ADMIN_TOKEN}`) return engineJson(401, { error: "no autorizado" });
        if (path === "/admin/data/tables") return engineJson(200, { tables: [] });
        request.signal.addEventListener("abort", () => (engineAborted = true));
        const stream = new ReadableStream<Uint8Array>({
          start(controller) {
            push = (chunk) => controller.enqueue(chunk);
            controller.enqueue(line(ROW));
          },
          cancel() {
            engineAborted = true;
          },
        });
        return ndjson(stream);
      },
    });
    const app = createConsoleServer({ engineUrl: `http://127.0.0.1:${engine.port}`, sessionSecret: SESSION_SECRET, secureCookies: true });
    const consoleHost = Bun.serve({
      hostname: "127.0.0.1",
      port: 0,
      fetch(request, server) {
        return app.fetch(request, { onStream: () => server.timeout(request, 0) });
      },
    });
    try {
      const cookie = await signIn(app);
      const browser = new AbortController();
      const response = await fetch(`http://127.0.0.1:${consoleHost.port}/api/engine/admin/logs?follow=1`, {
        headers: { cookie, "x-vitral-console": "1" },
        signal: browser.signal,
      });
      expect(response.status).toBe(200);
      expect(response.headers.get("content-type")).toBe("application/x-ndjson");
      const reader = (response.body as ReadableStream<Uint8Array>).getReader();
      const decoder = new TextDecoder();
      expect(decoder.decode((await reader.read()).value)).toBe(`${JSON.stringify(ROW)}\n`);
      await waitUntil(() => push !== null);
      const next = { ...ROW, id: 42 };
      (push as ((chunk: Uint8Array) => void) | null)?.(line(next));
      expect(decoder.decode((await reader.read()).value)).toBe(`${JSON.stringify(next)}\n`);
      browser.abort();
      await waitUntil(() => engineAborted, 5000);
      expect(engineAborted).toBe(true);
    } finally {
      consoleHost.stop(true);
      engine.stop(true);
    }
  });
});
