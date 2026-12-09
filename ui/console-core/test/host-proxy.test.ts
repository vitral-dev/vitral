/**
 * A host that proxies engine calls itself (its own session, its own
 * credential) builds the same protections from the public `./server` entry:
 * the same-origin check, the bounded body reader, the route allowlist and
 * query filter, and the relay that keeps NDJSON streaming.
 */

import { describe, expect, test } from "bun:test";
import {
  CONSOLE_REQUEST_HEADER,
  createEngineClient,
  DEFAULT_MAX_BODY_BYTES,
  ENGINE_PROXY_PREFIX,
  errorJson,
  isSameOriginApiRequest,
  isStreamCall,
  matchEngineRoute,
  OSS_ENGINE_ROUTES,
  readBody,
  relayEngineResponse,
  routeQuery,
  withSecurityHeaders,
} from "../src/server";
import { ADMIN_TOKEN, engineJson, ENGINE_URL, mockEngine, ORIGIN, UI_HEADERS } from "./helpers";

/** The proxy a host could write around its own session. */
function hostProxy(engineFetch: (request: Request) => Promise<Response>) {
  const engine = createEngineClient({ baseUrl: ENGINE_URL, fetch: engineFetch });
  return async (request: Request): Promise<Response> => {
    if (!isSameOriginApiRequest(request)) return errorJson(403, "forbidden", "Cross-site request refused.");
    const url = new URL(request.url);
    const match = matchEngineRoute(OSS_ENGINE_ROUTES, request.method, url.pathname.slice(ENGINE_PROXY_PREFIX.length));
    if (match.kind !== "match") return errorJson(404, "not_found", "Not found.");
    let body: ArrayBuffer | undefined;
    if (match.route.method === "POST" || match.route.method === "PUT") {
      const read = await readBody(request, match.route.maxBodyBytes ?? DEFAULT_MAX_BODY_BYTES);
      if (read === null) return errorJson(400, "invalid_request", "Request body is too large.");
      body = read;
    }
    const query = routeQuery(match.route, url.searchParams);
    const stream = isStreamCall(match.route, query);
    const upstream = await engine.call({
      method: match.route.method,
      path: match.enginePath,
      token: ADMIN_TOKEN,
      query,
      body,
      stream,
      signal: stream ? request.signal : undefined,
    });
    return withSecurityHeaders(relayEngineResponse(upstream, stream));
  };
}

function api(path: string, init: RequestInit & { headers?: Record<string, string> } = {}): Request {
  return new Request(`${ORIGIN}${path}`, { ...init, headers: { ...UI_HEADERS, "sec-fetch-site": "same-origin", ...init.headers } });
}

describe("host proxy from the public server entry", () => {
  test("the same-origin check refuses a request without the console header or from another site", () => {
    expect(CONSOLE_REQUEST_HEADER).toBe("x-vitral-console");
    expect(isSameOriginApiRequest(api("/api/engine/admin/logs"))).toBe(true);
    expect(isSameOriginApiRequest(new Request(`${ORIGIN}/api/engine/admin/logs`))).toBe(false);
    expect(isSameOriginApiRequest(api("/api/engine/admin/logs", { headers: { "sec-fetch-site": "cross-site" } }))).toBe(false);
  });

  test("readBody stops at the limit, declared or streamed", async () => {
    expect(await readBody(new Request(ORIGIN, { method: "POST", body: "abc" }), 3)).not.toBeNull();
    expect(await readBody(new Request(ORIGIN, { method: "POST", body: "abcd" }), 3)).toBeNull();
    const chunks = new ReadableStream<Uint8Array>({
      start(controller) {
        controller.enqueue(new Uint8Array(2));
        controller.enqueue(new Uint8Array(2));
        controller.close();
      },
    });
    expect(await readBody(new Request(ORIGIN, { method: "POST", body: chunks }), 3)).toBeNull();
  });

  test("routeQuery forwards only the route's parameters", () => {
    const match = matchEngineRoute(OSS_ENGINE_ROUTES, "GET", "/admin/logs");
    if (match.kind !== "match") throw new Error("no logs route");
    const query = routeQuery(match.route, new URLSearchParams("level=error&token=x&follow=1"));
    expect(query.toString()).toBe("level=error&follow=1");
    expect(isStreamCall(match.route, query)).toBe(true);
  });

  test("relayEngineResponse keeps only the safe headers", async () => {
    const upstream = engineJson(429, { error: { code: "rate_limited", message: "slow down" } }, { "retry-after": "3", "set-cookie": "x=1", server: "engine" });
    const response = relayEngineResponse(upstream);
    expect(response.status).toBe(429);
    expect(response.headers.get("retry-after")).toBe("3");
    expect(response.headers.get("cache-control")).toBe("no-store");
    expect(response.headers.get("set-cookie")).toBeNull();
    expect(response.headers.get("server")).toBeNull();
    expect(response.headers.get("x-accel-buffering")).toBeNull();
    expect(await response.json()).toEqual({ error: { code: "rate_limited", message: "slow down" } });
  });

  test("an NDJSON follow is relayed line by line, unbuffered", async () => {
    let push: (line: string) => void = () => undefined;
    let close: () => void = () => undefined;
    const feed = new ReadableStream<Uint8Array>({
      start(controller) {
        const encoder = new TextEncoder();
        push = (line) => controller.enqueue(encoder.encode(line));
        close = () => controller.close();
      },
    });
    const engine = mockEngine(() => new Response(feed, { headers: { "content-type": "application/x-ndjson" } }));
    const proxy = hostProxy(engine.fetch);

    const response = await proxy(api("/api/engine/admin/logs?follow=1&level=info&other=x"));
    expect(response.status).toBe(200);
    expect(response.headers.get("content-type")).toBe("application/x-ndjson");
    expect(response.headers.get("x-accel-buffering")).toBe("no");
    expect(response.headers.get("x-content-type-options")).toBe("nosniff");
    const sent = new URL(engine.requests[0]?.url ?? "");
    expect(sent.pathname).toBe("/admin/logs");
    expect(sent.searchParams.toString()).toBe("level=info&follow=1");
    expect(engine.requests[0]?.headers.authorization).toBe(`Bearer ${ADMIN_TOKEN}`);

    const reader = response.body!.getReader();
    const decoder = new TextDecoder();
    push('{"id":1}\n');
    expect(decoder.decode((await reader.read()).value)).toBe('{"id":1}\n');
    push('{"id":2}\n');
    expect(decoder.decode((await reader.read()).value)).toBe('{"id":2}\n');
    close();
    expect((await reader.read()).done).toBe(true);
  });

  test("the host proxy refuses cross-site calls, unknown routes, and oversized bodies before the engine", async () => {
    const engine = mockEngine();
    const proxy = hostProxy(engine.fetch);
    expect((await proxy(new Request(`${ORIGIN}/api/engine/admin/logs`))).status).toBe(403);
    expect((await proxy(api("/api/engine/admin/secrets"))).status).toBe(404);
    const big = "x".repeat(DEFAULT_MAX_BODY_BYTES + 1);
    const tooLarge = await proxy(api("/api/engine/admin/data/tables/deals/count", { method: "POST", body: big }));
    expect(tooLarge.status).toBe(400);
    expect(engine.requests).toHaveLength(0);
  });
});
