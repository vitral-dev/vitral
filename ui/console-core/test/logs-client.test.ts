import { describe, expect, test } from "bun:test";
import { createLogsClient, logsParams, logsQueryFromSearch, LogsRequestError, type FetchLike, type LogEntry } from "../src/client";

const ROW: LogEntry = {
  id: 7,
  ts: "2026-12-01T10:00:00.123Z",
  execId: "exec-7",
  function: "charge",
  kind: "mutation",
  tenant: null,
  level: "warn",
  message: "token [redacted] rejected",
  ok: false,
};

interface Call {
  input: string;
  init: RequestInit;
}

function recorder(respond: (call: Call) => Response | Promise<Response>) {
  const calls: Call[] = [];
  const fetch: FetchLike = async (input, init = {}) => {
    const call = { input, init };
    calls.push(call);
    return respond(call);
  };
  return { calls, fetch };
}

function json(status: number, body: unknown): Response {
  return new Response(JSON.stringify(body), { status, headers: { "content-type": "application/json" } });
}

function chunks(parts: string[], onCancel?: () => void): Response {
  const encoder = new TextEncoder();
  const stream = new ReadableStream<Uint8Array>({
    start(controller) {
      for (const part of parts) controller.enqueue(encoder.encode(part));
      controller.close();
    },
    cancel: onCancel,
  });
  return new Response(stream, { headers: { "content-type": "application/x-ndjson" } });
}

describe("logs client", () => {
  test("list calls the same-origin proxy with the filters and no credentials of its own", async () => {
    const { calls, fetch } = recorder(() => json(200, { logs: [ROW] }));
    const client = createLogsClient({ fetch });
    const rows = await client.list({ function: "charge", level: "warn", tenant: " ", since: "2h", limit: "50", after: "6" });
    expect(rows).toEqual([ROW]);
    expect(calls).toHaveLength(1);
    expect(calls[0]?.input).toBe("/api/engine/admin/logs?function=charge&level=warn&since=2h&limit=50&after=6");
    const headers = new Headers(calls[0]?.init.headers);
    expect(headers.get("x-vitral-console")).toBe("1");
    expect(headers.get("accept")).toBe("application/json");
    expect(headers.get("authorization")).toBeNull();
    expect(calls[0]?.init.credentials).toBe("same-origin");
  });

  test("errors keep the engine's text as returned and map to a kind", async () => {
    let ended = 0;
    const cases: [Response, string, string | null][] = [
      [json(400, { error: 'level: "loud" (debug, log, info, warn, error)' }), "bad_request", 'level: "loud" (debug, log, info, warn, error)'],
      [new Response("Failed to deserialize query string: after: invalid digit found in string", { status: 400 }), "bad_request", "Failed to deserialize query string: after: invalid digit found in string"],
      [json(502, { error: { code: "internal", message: "The console cannot reach the engine." } }), "unreachable", "The console cannot reach the engine."],
      [json(500, { error: "error interno" }), "engine", "error interno"],
      [json(401, { error: { code: "unauthorized", message: "The session ended. Sign in again." } }), "unauthorized", "The session ended. Sign in again."],
      [json(200, { nope: [] }), "malformed", null],
      [json(200, { logs: [{ id: "x" }] }), "malformed", null],
    ];
    for (const [response, kind, detail] of cases) {
      const client = createLogsClient({ fetch: async () => response, onUnauthorized: () => (ended += 1) });
      const error = await client.list({}).catch((caught: unknown) => caught);
      expect(error).toBeInstanceOf(LogsRequestError);
      expect((error as LogsRequestError).kind).toBe(kind as never);
      expect((error as LogsRequestError).detail).toBe(detail);
    }
    expect(ended).toBe(1);
    const offline = createLogsClient({
      fetch: async () => {
        throw new TypeError("offline");
      },
    });
    expect(((await offline.list({}).catch((caught: unknown) => caught)) as LogsRequestError).kind).toBe("network");
  });

  test("follow asks for follow=1 without `after` and parses lines split across chunks", async () => {
    const second = { ...ROW, id: 8, level: "error", message: "multi\nline" };
    const text = `${JSON.stringify(ROW)}\n${JSON.stringify(second)}\n`;
    const cut = text.indexOf("\n") + 10;
    const { calls, fetch } = recorder(() => chunks(["", text.slice(0, cut), text.slice(cut), "\n"]));
    const client = createLogsClient({ fetch });
    const batches: LogEntry[][] = [];
    let opened = 0;
    await client.follow({ level: "warn", after: "3" }, { signal: new AbortController().signal, onOpen: () => (opened += 1), onRows: (rows) => batches.push(rows) });
    expect(calls[0]?.input).toBe("/api/engine/admin/logs?level=warn&follow=1");
    expect(new Headers(calls[0]?.init.headers).get("accept")).toContain("application/x-ndjson");
    expect(opened).toBe(1);
    expect(batches).toEqual([[ROW], [second]]);
  });

  test("an engine error line ends the follow with a stream error", async () => {
    const { fetch } = recorder(() => chunks([`${JSON.stringify(ROW)}\n{"error":"error interno"}\n`]));
    const rows: LogEntry[] = [];
    const error = await createLogsClient({ fetch })
      .follow({}, { signal: new AbortController().signal, onRows: (batch) => rows.push(...batch) })
      .catch((caught: unknown) => caught);
    expect(rows).toEqual([ROW]);
    expect(error).toBeInstanceOf(LogsRequestError);
    expect((error as LogsRequestError).kind).toBe("stream");
    expect((error as LogsRequestError).detail).toBe("error interno");
  });

  test("aborting a follow cancels the body and resolves quietly", async () => {
    let cancelled = false;
    const encoder = new TextEncoder();
    const stream = new ReadableStream<Uint8Array>({
      start(controller) {
        controller.enqueue(encoder.encode(`${JSON.stringify(ROW)}\n`));
      },
      cancel() {
        cancelled = true;
      },
    });
    const client = createLogsClient({ fetch: async () => new Response(stream, { headers: { "content-type": "application/x-ndjson" } }) });
    const controller = new AbortController();
    const rows: LogEntry[] = [];
    const done = client.follow({}, { signal: controller.signal, onRows: (batch) => rows.push(...batch) });
    while (rows.length === 0) await Bun.sleep(1);
    controller.abort();
    await done;
    expect(cancelled).toBe(true);
    expect(rows).toEqual([ROW]);
  });

  test("a JSON answer to a follow (an engine that does not stream) is shown once", async () => {
    const client = createLogsClient({ fetch: async () => json(200, { logs: [ROW] }) });
    const rows: LogEntry[] = [];
    await client.follow({}, { signal: new AbortController().signal, onRows: (batch) => rows.push(...batch) });
    expect(rows).toEqual([ROW]);
  });

  test("the URL query round-trips; unknown names and empty values are dropped", () => {
    const query = logsQueryFromSearch("?function=charge&level=&tenant=acme&evil=1&after=9&limit=20&since=2h&follow=1");
    expect(query).toEqual({ function: "charge", tenant: "acme", after: "9", limit: "20", since: "2h" });
    expect(logsParams(query).toString()).toBe("function=charge&tenant=acme&since=2h&limit=20&after=9");
  });
});
