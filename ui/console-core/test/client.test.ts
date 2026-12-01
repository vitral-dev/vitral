import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { DataBrowserRequestError, DataBrowserWriteError } from "@vitral-dev/data-browser/react";
import { consoleFetch, createConsoleDataAdapters, createSessionClient, isConsoleApiPath } from "../src/client";

interface Call {
  input: string;
  init: RequestInit;
}

function recorder(respond: (call: Call) => Response = () => json(200, {})) {
  const calls: Call[] = [];
  const fetch = async (input: string, init: RequestInit = {}) => {
    const call = { input, init };
    calls.push(call);
    return respond(call);
  };
  return { calls, fetch };
}

function json(status: number, body: unknown, headers: Record<string, string> = {}): Response {
  return new Response(JSON.stringify(body), { status, headers: { "content-type": "application/json", ...headers } });
}

// The shared contract fixtures from @vitral-dev/data-browser.
const fixtures = join(import.meta.dir, "../node_modules/@vitral-dev/data-browser/contract/fixtures");
const load = (name: string): unknown => JSON.parse(readFileSync(join(fixtures, name), "utf8"));
const TABLES = load("tables-response.json");
const ROWS = load("rows-response.json");
const ROW = load("row-response.json");
const COUNT = load("count-response.json");
const WRITE = load("writes-response.json");
const AUDIT = { rows: [], nextCursor: null };

function engineLike(call: Call): Response {
  const path = call.input.split("?")[0] ?? "";
  if (path.endsWith("/admin/data/tables")) return json(200, TABLES);
  if (path.endsWith("/rows")) return json(200, ROWS);
  if (path.includes("/rows/")) return json(200, ROW);
  if (path.endsWith("/count")) return json(200, COUNT);
  if (path.endsWith("/writes")) return json(200, WRITE);
  if (path.endsWith("/reveal")) return json(200, { cell: null });
  if (path.endsWith("/audit")) return json(200, AUDIT);
  return json(404, {});
}

describe("data browser adapters", () => {
  test("every call is a relative same-origin /api/ path with the console header and no credentials of its own", async () => {
    const { calls, fetch } = recorder(engineLike);
    const { adapter, writeAdapter } = createConsoleDataAdapters({ fetch });
    await adapter.tables();
    await adapter.rows("deals/2024", { filters: [], limit: 100 });
    await adapter.row("deals", "id with space");
    await adapter.count("deals", { filters: [], mode: "exact" });
    expect(await adapter.reveal?.({ table: "_auth.users", id: "u1", column: "email" })).toBeNull();
    await writeAdapter.writes("deals", { ops: [{ op: "delete", id: "d1" }] }, { undoOf: "a0" });
    await writeAdapter.audit?.({ table: "deals", limit: 50 });

    expect(calls.map((call) => `${call.init.method} ${call.input}`)).toEqual([
      "GET /api/engine/admin/data/tables",
      "POST /api/engine/admin/data/tables/deals%2F2024/rows",
      "GET /api/engine/admin/data/tables/deals/rows/id%20with%20space",
      "POST /api/engine/admin/data/tables/deals/count",
      "POST /api/engine/admin/data/tables/_auth.users/reveal",
      "POST /api/engine/admin/data/tables/deals/writes",
      "GET /api/engine/admin/data/audit?table=deals&limit=50",
    ]);
    for (const call of calls) {
      expect(call.input.startsWith("/api/")).toBe(true);
      expect(call.input).not.toMatch(/^[a-z]+:|^\/\//i);
      const headers = new Headers(call.init.headers);
      expect(headers.get("x-vitral-console")).toBe("1");
      expect(headers.get("authorization")).toBeNull();
      expect(call.init.credentials).toBe("same-origin");
    }
    // `undoOf` is not part of the engine body.
    expect(JSON.parse(String(calls[5]?.init.body))).toEqual({ ops: [{ op: "delete", id: "d1" }] });
  });

  test("engine error codes become DataBrowserRequestError; Spanish messages are dropped", async () => {
    const { fetch } = recorder(() => json(429, { error: { code: "busy", message: "ocupado", retryAfter: 2 } }));
    const { adapter } = createConsoleDataAdapters({ fetch });
    const error = await adapter.tables().catch((caught: unknown) => caught);
    expect(error).toBeInstanceOf(DataBrowserRequestError);
    expect((error as DataBrowserRequestError).code).toBe("busy");
    expect((error as DataBrowserRequestError).retryAfter).toBe(2);
    expect((error as Error).message).not.toContain("ocupado");
  });

  test("a malformed success body is an internal error, not data", async () => {
    const { fetch } = recorder(() => json(200, { nope: true }));
    const { adapter } = createConsoleDataAdapters({ fetch });
    const error = await adapter.tables().catch((caught: unknown) => caught);
    expect((error as DataBrowserRequestError).code).toBe("internal");
  });

  test("a failed write carries status and body for the conflict UI", async () => {
    const body = { error: { code: "version_conflict", message: "conflicto", opIndex: 0, currentVersion: 4 } };
    const { fetch } = recorder(() => json(409, body));
    const { writeAdapter } = createConsoleDataAdapters({ fetch });
    const error = await writeAdapter
      .writes("deals", { ops: [{ op: "patch", id: "d1", expectedVersion: 3, set: { a: 1 } }] })
      .catch((caught: unknown) => caught);
    expect(error).toBeInstanceOf(DataBrowserWriteError);
    expect((error as DataBrowserWriteError).status).toBe(409);
    expect((error as DataBrowserWriteError).body).toEqual(body);
    expect((error as DataBrowserWriteError).code).toBe("version_conflict");
  });

  test("a 401 reports the ended session", async () => {
    let ended = 0;
    const { fetch } = recorder(() => json(401, { error: { code: "unauthorized", message: "x" } }));
    const { adapter } = createConsoleDataAdapters({ fetch, onUnauthorized: () => (ended += 1) });
    const error = await adapter.tables().catch((caught: unknown) => caught);
    expect((error as DataBrowserRequestError).code).toBe("unauthorized");
    expect(ended).toBe(1);
  });

  test("a base that is not a console /api/ path is refused before any request", async () => {
    for (const base of ["http://127.0.0.1:8787", "//engine.example", "/admin", "https://engine.example/api"]) {
      const { calls, fetch } = recorder(engineLike);
      const { adapter } = createConsoleDataAdapters({ base, fetch });
      const error = await adapter.tables().catch((caught: unknown) => caught);
      expect((error as DataBrowserRequestError).code).toBe("internal");
      expect(calls).toHaveLength(0);
    }
  });
});

describe("consoleFetch", () => {
  test("accepts only relative /api/ paths", async () => {
    expect(isConsoleApiPath("/api/session")).toBe(true);
    for (const path of ["/admin/data/tables", "//evil.example/api/x", "http://x/api/y", "/api\\x", "api/session"]) {
      expect(isConsoleApiPath(path)).toBe(false);
    }
    const { calls, fetch } = recorder();
    await expect(consoleFetch(fetch, "http://127.0.0.1:8787/admin/env")).rejects.toThrow();
    expect(calls).toHaveLength(0);
  });
});

describe("session client", () => {
  test("sign-in posts the token once to the console, never to the engine", async () => {
    const { calls, fetch } = recorder(() => json(200, { authenticated: true, expiresAt: "2026-12-01T08:00:00.000Z" }));
    const session = createSessionClient({ fetch });
    expect(await session.signIn("adm-0123456789abcdef")).toEqual({ ok: true, expiresAt: "2026-12-01T08:00:00.000Z" });
    expect(calls).toHaveLength(1);
    expect(calls[0]?.input).toBe("/api/session");
    expect(calls[0]?.init.method).toBe("POST");
    expect(JSON.parse(String(calls[0]?.init.body))).toEqual({ token: "adm-0123456789abcdef" });
  });

  test("sign-in errors map to stable codes", async () => {
    const cases: [Response, string][] = [
      [json(401, { error: { code: "invalid_token", message: "" } }), "invalid_token"],
      [json(400, { error: { code: "wrong_credential", message: "" } }), "wrong_credential"],
      [json(502, { error: { code: "admin_disabled", message: "" } }), "admin_disabled"],
      [json(429, { error: { code: "rate_limited", message: "" } }), "rate_limited"],
      [new Response("oops", { status: 500 }), "unknown"],
    ];
    for (const [response, code] of cases) {
      const session = createSessionClient({ fetch: async () => response });
      expect(await session.signIn("adm-0123456789abcdef")).toEqual({ ok: false, error: code as never });
    }
    const offline = createSessionClient({
      fetch: async () => {
        throw new TypeError("offline");
      },
    });
    expect(await offline.signIn("adm-0123456789abcdef")).toEqual({ ok: false, error: "network" });
  });
});
