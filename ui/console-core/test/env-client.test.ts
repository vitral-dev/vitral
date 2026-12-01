import { describe, expect, test } from "bun:test";
import {
  createEnvClient,
  ENV_SOURCES,
  envVarPath,
  EnvRequestError,
  isTableSource,
  isValidEnvName,
  parseEnvList,
  parseEnvValue,
  type FetchLike,
} from "../src/client";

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

const LIST = {
  vars: [
    { name: "API_TOKEN", source: "table", updatedAt: "2026-12-01T10:00:00.123456+00:00" },
    { name: "REGION", source: "container", updatedAt: null },
    { name: "LOG_LEVEL", source: "table (overrides container)", updatedAt: "2026-12-01T11:00:00+00:00" },
    { name: "NO_DATE", source: "container" },
  ],
};

async function rejection(promise: Promise<unknown>): Promise<EnvRequestError> {
  try {
    await promise;
  } catch (error) {
    if (error instanceof EnvRequestError) return error;
    throw error;
  }
  throw new Error("expected a rejection");
}

describe("env client", () => {
  test("list calls the same-origin proxy and returns names, sources, and times only", async () => {
    // An engine that (wrongly) sent a value: the client drops it.
    const { calls, fetch } = recorder(() => json(200, { vars: [...LIST.vars, { name: "LEAKY", source: "table", updatedAt: null, value: "test-value" }] }));
    const rows = await createEnvClient({ fetch }).list();
    expect(calls).toHaveLength(1);
    expect(calls[0]?.input).toBe("/api/engine/admin/env");
    expect(calls[0]?.init.method).toBe("GET");
    expect(calls[0]?.init.body).toBeUndefined();
    const headers = new Headers(calls[0]?.init.headers);
    expect(headers.get("x-vitral-console")).toBe("1");
    expect(headers.get("accept")).toBe("application/json");
    expect(headers.get("authorization")).toBeNull();
    expect(calls[0]?.init.credentials).toBe("same-origin");
    expect(rows).toEqual([
      { name: "API_TOKEN", source: "table", updatedAt: "2026-12-01T10:00:00.123456+00:00" },
      { name: "REGION", source: "container", updatedAt: null },
      { name: "LOG_LEVEL", source: "table (overrides container)", updatedAt: "2026-12-01T11:00:00+00:00" },
      { name: "NO_DATE", source: "container", updatedAt: null },
      { name: "LEAKY", source: "table", updatedAt: null },
    ]);
    for (const row of rows) expect(Object.keys(row).sort()).toEqual(["name", "source", "updatedAt"]);
    expect(JSON.stringify(rows)).not.toContain("test-value");
  });

  test("get reads one value by encoded name, with no-store", async () => {
    const { calls, fetch } = recorder(() => json(200, { name: "API_TOKEN", value: "  test-value\n", source: "table" }));
    const value = await createEnvClient({ fetch, base: "/api/custom/engine/" }).get("API_TOKEN");
    expect(value).toEqual({ name: "API_TOKEN", value: "  test-value\n", source: "table" });
    expect(calls[0]?.input).toBe("/api/custom/engine/admin/env/API_TOKEN");
    expect(calls[0]?.init.method).toBe("GET");
    expect(calls[0]?.init.cache).toBe("no-store");
  });

  test("set sends PUT with the value in the JSON body and never in the URL", async () => {
    const { calls, fetch } = recorder(() => new Response(null, { status: 204 }));
    await createEnvClient({ fetch }).set("API_TOKEN", "test-value?x=1&y=2 /#");
    expect(calls).toHaveLength(1);
    expect(calls[0]?.input).toBe("/api/engine/admin/env/API_TOKEN");
    expect(calls[0]?.init.method).toBe("PUT");
    expect(calls[0]?.init.body).toBe(JSON.stringify({ value: "test-value?x=1&y=2 /#" }));
    expect(new Headers(calls[0]?.init.headers).get("content-type")).toBe("application/json");
    expect(calls[0]?.input).not.toContain("test-value");
  });

  test("an empty value is a value", async () => {
    const { calls, fetch } = recorder(() => new Response(null, { status: 204 }));
    await createEnvClient({ fetch }).set("EMPTY", "");
    expect(calls[0]?.init.body).toBe('{"value":""}');
  });

  test("remove sends DELETE without a body", async () => {
    const { calls, fetch } = recorder(() => new Response(null, { status: 204 }));
    await createEnvClient({ fetch }).remove("API_TOKEN");
    expect(calls[0]?.input).toBe("/api/engine/admin/env/API_TOKEN");
    expect(calls[0]?.init.method).toBe("DELETE");
    expect(calls[0]?.init.body).toBeUndefined();
  });

  test("a name is percent-encoded into one path segment", () => {
    expect(envVarPath("/api/engine", "API_TOKEN")).toBe("/api/engine/admin/env/API_TOKEN");
    expect(envVarPath("/api/engine", "a/b?c#d")).toBe("/api/engine/admin/env/a%2Fb%3Fc%23d");
    // The helper takes a name only: there is no parameter a value could go into.
    expect(envVarPath.length).toBe(2);
  });

  test("errors keep the engine's text as returned", async () => {
    const cases: [Response, string, string | null][] = [
      [json(404, { error: "does not exist" }), "not_found", "does not exist"],
      [json(404, { error: "it is not in the table" }), "not_found", "it is not in the table"],
      [json(400, { error: "API: the value exceeds 8192 bytes" }), "bad_request", "API: the value exceeds 8192 bytes"],
      [json(500, { error: "saved; could not be applied on this replica" }), "engine", "saved; could not be applied on this replica"],
      [json(502, { error: { code: "internal", message: "The console cannot reach the engine." } }), "unreachable", "The console cannot reach the engine."],
      [json(401, { error: { code: "unauthorized", message: "The session ended. Sign in again." } }), "unauthorized", "The session ended. Sign in again."],
      [new Response("plain text", { status: 503 }), "engine", "plain text"],
    ];
    for (const [response, kind, detail] of cases) {
      const { fetch } = recorder(() => response.clone());
      const error = await rejection(createEnvClient({ fetch }).remove("X"));
      expect(error.kind).toBe(kind as EnvRequestError["kind"]);
      expect(error.detail).toBe(detail);
      expect(error.status).toBe(response.status);
    }
  });

  test("a 401 tells the host the session ended", async () => {
    let ended = 0;
    const { fetch } = recorder(() => json(401, { error: { code: "unauthorized", message: "Not signed in." } }));
    const error = await rejection(createEnvClient({ fetch, onUnauthorized: () => (ended += 1) }).list());
    expect(error.kind).toBe("unauthorized");
    expect(ended).toBe(1);
  });

  test("a network failure is `network`; an abort is passed on as is", async () => {
    const failing: FetchLike = async () => {
      throw new TypeError("connection refused");
    };
    expect((await rejection(createEnvClient({ fetch: failing }).list())).kind).toBe("network");

    const controller = new AbortController();
    const aborting: FetchLike = async () => {
      controller.abort();
      throw new DOMException("aborted", "AbortError");
    };
    await expect(createEnvClient({ fetch: aborting }).get("A", controller.signal)).rejects.toBeInstanceOf(DOMException);
  });

  test("malformed bodies are `malformed`", async () => {
    for (const body of [{}, { vars: "x" }, { vars: [{ name: 1, source: "table" }] }, { vars: [{ name: "A", source: "table", updatedAt: 5 }] }]) {
      expect(() => parseEnvList(body)).toThrow(EnvRequestError);
    }
    for (const body of [null, { name: "A", source: "table" }, { name: "A", value: 1, source: "table" }]) {
      expect(() => parseEnvValue(body)).toThrow(EnvRequestError);
    }
    const { fetch } = recorder(() => new Response("not json", { status: 200 }));
    expect((await rejection(createEnvClient({ fetch }).list())).kind).toBe("malformed");
  });

  test("names follow the engine's rule; sources are the engine's three", () => {
    for (const name of ["A", "API_URL", "a1_b2", "x".repeat(256)]) expect(isValidEnvName(name)).toBe(true);
    for (const name of ["", "1A", "_A", "A-B", "A B", "Á", "x".repeat(257), "..", "A\u0000"]) expect(isValidEnvName(name)).toBe(false);
    expect([...ENV_SOURCES]).toEqual(["container", "table", "table (overrides container)"]);
    expect(isTableSource("table")).toBe(true);
    expect(isTableSource("table (overrides container)")).toBe(true);
    expect(isTableSource("container")).toBe(false);
  });

  test("a non-console path is refused before any request", async () => {
    const { calls, fetch } = recorder(() => json(200, LIST));
    const error = await rejection(createEnvClient({ fetch, base: "http://127.0.0.1:8787" }).list()).catch((caught: unknown) => caught);
    expect(error).toBeInstanceOf(EnvRequestError);
    expect(calls).toHaveLength(0);
  });
});
