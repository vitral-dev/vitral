import { describe, expect, test } from "bun:test";
import {
  createConsoleServer,
  DATA_BROWSER_ROUTES,
  ENV_ROUTES,
  KEYS_ROUTES,
  LOGS_ROUTES,
  matchEngineRoute,
  METRICS_ROUTES,
  OSS_ENGINE_ROUTES,
  SQL_READER_ROUTES,
} from "../src/server";
import {
  ADMIN_TOKEN,
  apiRequest,
  ENGINE_URL,
  engineJson,
  mockEngine,
  SESSION_SECRET,
  signIn,
  testServer,
  type RecordedRequest,
} from "./helpers";

const BROWSER_HEADERS = {
  origin: "http://console.test",
  "sec-fetch-mode": "cors",
  "sec-fetch-site": "same-origin",
  "sec-fetch-dest": "empty",
  "user-agent": "Mozilla/5.0 (test browser)",
  referer: "http://console.test/data",
};

function expectServerToEngine(request: RecordedRequest | undefined) {
  expect(request).toBeDefined();
  const headers = request?.headers ?? {};
  expect(headers.authorization).toBe(`Bearer ${ADMIN_TOKEN}`);
  expect(headers.origin).toBeUndefined();
  expect(headers.cookie).toBeUndefined();
  expect(headers.referer).toBeUndefined();
  expect(headers["x-vitral-console"]).toBeUndefined();
  for (const name of Object.keys(headers)) expect(name.startsWith("sec-fetch-")).toBe(false);
}

describe("authenticated proxy", () => {
  test("forwards an allowlisted route with the session's admin token and no browser headers", async () => {
    const { app, engine } = testServer();
    const cookie = await signIn(app);
    const response = await app.fetch(
      apiRequest("/api/engine/admin/data/tables", { cookie, headers: { ...BROWSER_HEADERS, "x-vitral-console": "1" } }),
    );
    expect(response.status).toBe(200);
    expect(response.headers.get("cache-control")).toBe("no-store");
    const forwarded = engine.requests.at(-1);
    expect(forwarded?.url).toBe(`${ENGINE_URL}/admin/data/tables`);
    expect(forwarded?.headers["x-vitral-actor"]).toBe("console");
    expectServerToEngine(forwarded);
  });

  test("a real socket: the engine sees Bearer and none of the browser's Origin, Sec-Fetch-*, or Cookie", async () => {
    const seen: Record<string, string>[] = [];
    const engine = Bun.serve({
      hostname: "127.0.0.1",
      port: 0,
      fetch(request) {
        seen.push(Object.fromEntries(request.headers.entries()));
        return engineJson(200, { tables: [], skipped: [], serverTime: "2026-12-01T00:00:00Z" });
      },
    });
    try {
      const app = createConsoleServer({
        engineUrl: `http://127.0.0.1:${engine.port}`,
        sessionSecret: SESSION_SECRET,
        secureCookies: true,
      });
      const cookie = await signIn(app);
      const response = await app.fetch(
        apiRequest("/api/engine/admin/data/tables", { cookie, headers: { ...BROWSER_HEADERS, "x-vitral-console": "1" } }),
      );
      expect(response.status).toBe(200);
      expect(seen).toHaveLength(2); // sign-in check + proxied call
      for (const headers of seen) {
        expect(headers.authorization).toBe(`Bearer ${ADMIN_TOKEN}`);
        expect(headers.origin).toBeUndefined();
        expect(headers.cookie).toBeUndefined();
        for (const name of Object.keys(headers)) expect(name.startsWith("sec-fetch-")).toBe(false);
      }
    } finally {
      engine.stop(true);
    }
  });

  test("without a session the proxy answers 401 and calls nothing", async () => {
    const { app, engine } = testServer();
    const response = await app.fetch(apiRequest("/api/engine/admin/data/tables"));
    expect(response.status).toBe(401);
    expect((await response.json()).error.code).toBe("unauthorized");
    expect(engine.requests).toHaveLength(0);
  });

  test("POST bodies, encoded table names, and ids are forwarded as is", async () => {
    const { app, engine } = testServer();
    const cookie = await signIn(app);
    const body = JSON.stringify({ limit: 100, sort: [{ column: "id", dir: "asc" }] });
    await app.fetch(apiRequest("/api/engine/admin/data/tables/a%2Fb%20c/rows", { method: "POST", body, cookie }));
    const rows = engine.requests.at(-1);
    expect(rows?.url).toBe(`${ENGINE_URL}/admin/data/tables/a%2Fb%20c/rows`);
    expect(rows?.method).toBe("POST");
    expect(rows?.body).toBe(body);
    expect(rows?.headers["content-type"]).toBe("application/json");
    expectServerToEngine(rows);

    await app.fetch(apiRequest("/api/engine/admin/data/tables/deals/rows/doc%201", { cookie }));
    expect(engine.requests.at(-1)?.url).toBe(`${ENGINE_URL}/admin/data/tables/deals/rows/doc%201`);
  });

  test("audit forwards only its documented query parameters", async () => {
    const { app, engine } = testServer();
    const cookie = await signIn(app);
    await app.fetch(apiRequest("/api/engine/admin/data/audit?table=deals&limit=50&cursor=abc&evil=1&token=x", { cookie }));
    const url = new URL(engine.requests.at(-1)?.url ?? "");
    expect(url.pathname).toBe("/admin/data/audit");
    expect([...url.searchParams.keys()].sort()).toEqual(["cursor", "limit", "table"]);
  });

  test("routes outside the allowlist never reach the engine", async () => {
    const { app, engine } = testServer();
    const cookie = await signIn(app);
    const before = engine.requests.length;
    for (const path of [
      "/api/engine/admin/env/A/B",
      "/api/engine/admin/logs/1",
      "/api/engine/admin/keys/k1/extra",
      "/api/engine/admin/sql-readers/r1/extra",
      "/api/engine/admin/export",
      "/api/engine/admin/functions",
      "/api/engine/admin/admin-keys/k1/extra",
      "/api/engine/admin/auth/users",
      "/api/engine/metrics/reset",
      "/api/engine/metrics/x",
      "/api/engine/admin/data/tables/%2e%2e/rows",
      "/api/engine/admin/data/tables/x/rows/%2E",
      "/api/engine/admin/data/tables//rows",
      "/api/engine/admin/data/tables/x/rows/a%00b",
      "/api/engine/api/mutation",
    ]) {
      const response = await app.fetch(apiRequest(path, { cookie }));
      expect([404, 405]).toContain(response.status);
    }
    const wrongMethod = await app.fetch(apiRequest("/api/engine/admin/data/tables", { method: "DELETE", cookie }));
    expect(wrongMethod.status).toBe(405);
    expect(wrongMethod.headers.get("allow")).toBe("GET");
    expect(engine.requests.length).toBe(before);
  });

  test("bodies over the route limit are refused locally", async () => {
    const { app, engine } = testServer();
    const cookie = await signIn(app);
    const before = engine.requests.length;
    const big = JSON.stringify({ pad: "x".repeat(70 * 1024) });
    const rows = await app.fetch(apiRequest("/api/engine/admin/data/tables/t/rows", { method: "POST", body: big, cookie }));
    expect(rows.status).toBe(400);
    expect((await rows.json()).error.code).toBe("invalid_request");
    expect(engine.requests.length).toBe(before);

    // Writes allow up to 1 MiB.
    const write = await app.fetch(apiRequest("/api/engine/admin/data/tables/t/writes", { method: "POST", body: big, cookie }));
    expect(write.status).toBe(200);
    const huge = JSON.stringify({ pad: "x".repeat(1024 * 1024) });
    const tooBig = await app.fetch(apiRequest("/api/engine/admin/data/tables/t/writes", { method: "POST", body: huge, cookie }));
    expect(tooBig.status).toBe(400);
  });

  test("engine errors pass through with only safe headers", async () => {
    const engine = mockEngine((request) => {
      if (request.url.endsWith("/admin/data/tables")) return engineJson(200, { tables: [] });
      return engineJson(429, { error: { code: "busy", message: "ocupado", retryAfter: 1 } }, {
        "retry-after": "1",
        "set-cookie": "engine=1",
        "x-internal": "secret",
      });
    });
    const { app } = testServer(engine);
    const cookie = await signIn(app);
    const response = await app.fetch(apiRequest("/api/engine/admin/data/tables/t/count", { method: "POST", body: "{}", cookie }));
    expect(response.status).toBe(429);
    expect(response.headers.get("retry-after")).toBe("1");
    expect(response.headers.get("set-cookie")).toBeNull();
    expect(response.headers.get("x-internal")).toBeNull();
    expect((await response.json()).error.code).toBe("busy");
  });

  test("an engine 401 (token rotated) ends the session", async () => {
    let accept = true;
    const engine = mockEngine(() => (accept ? engineJson(200, { tables: [] }) : engineJson(401, { error: { code: "unauthorized" } })));
    const { app } = testServer(engine);
    const cookie = await signIn(app);
    accept = false;
    const response = await app.fetch(apiRequest("/api/engine/admin/data/tables", { cookie }));
    expect(response.status).toBe(401);
    expect(response.headers.get("set-cookie")).toContain("Max-Age=0");
    accept = true;
    const before = engine.requests.length;
    expect((await app.fetch(apiRequest("/api/engine/admin/data/tables", { cookie }))).status).toBe(401);
    expect(engine.requests.length).toBe(before);
  });

  test("an unreachable engine is a 502 with the engine error shape", async () => {
    let up = true;
    const engine = mockEngine(() => {
      if (!up) throw new TypeError("connection refused");
      return engineJson(200, { tables: [] });
    });
    const { app } = testServer(engine);
    const cookie = await signIn(app);
    up = false;
    const response = await app.fetch(apiRequest("/api/engine/admin/data/tables", { cookie }));
    expect(response.status).toBe(502);
    expect((await response.json()).error.code).toBe("internal");
  });
});

describe("route matching", () => {
  test("every data browser route matches its documented path", () => {
    const cases: [string, string][] = [
      ["GET", "/admin/data/tables"],
      ["POST", "/admin/data/tables/deals/rows"],
      ["GET", "/admin/data/tables/deals/rows/01J"],
      ["POST", "/admin/data/tables/deals/count"],
      ["POST", "/admin/data/tables/deals/writes"],
      ["POST", "/admin/data/tables/_auth.users/reveal"],
      ["GET", "/admin/data/audit"],
    ];
    for (const [method, path] of cases) expect(matchEngineRoute(DATA_BROWSER_ROUTES, method, path).kind).toBe("match");
    expect(matchEngineRoute(DATA_BROWSER_ROUTES, "GET", "/admin/env").kind).toBe("not_found");
    expect(matchEngineRoute(DATA_BROWSER_ROUTES, "GET", "/admin/logs").kind).toBe("not_found");
  });

  test("the default allowlist is the data browser, logs, env vars, keys, SQL readers, and metrics, and nothing else", () => {
    expect(OSS_ENGINE_ROUTES).toEqual([
      ...DATA_BROWSER_ROUTES,
      ...LOGS_ROUTES,
      ...ENV_ROUTES,
      ...KEYS_ROUTES,
      ...SQL_READER_ROUTES,
      ...METRICS_ROUTES,
    ]);
    expect(matchEngineRoute(OSS_ENGINE_ROUTES, "GET", "/metrics").kind).toBe("match");
    expect(matchEngineRoute(OSS_ENGINE_ROUTES, "POST", "/metrics").kind).toBe("method_not_allowed");
    expect(matchEngineRoute(OSS_ENGINE_ROUTES, "GET", "/admin/logs").kind).toBe("match");
    expect(matchEngineRoute(OSS_ENGINE_ROUTES, "GET", "/admin/data/tables").kind).toBe("match");
    expect(matchEngineRoute(OSS_ENGINE_ROUTES, "GET", "/admin/env").kind).toBe("match");
    expect(matchEngineRoute(OSS_ENGINE_ROUTES, "GET", "/admin/keys").kind).toBe("match");
    expect(matchEngineRoute(OSS_ENGINE_ROUTES, "GET", "/admin/admin-keys").kind).toBe("match");
    expect(matchEngineRoute(OSS_ENGINE_ROUTES, "GET", "/admin/sql-readers").kind).toBe("match");
    for (const path of ["/admin/env/A/B", "/admin/keys/k1/x", "/admin/admin-keys/k1/x", "/admin/sql-readers/r1/x", "/admin/functions", "/admin/deploy", "/admin/export", "/metrics/reset", "/health"]) {
      expect(matchEngineRoute(OSS_ENGINE_ROUTES, "GET", path).kind).toBe("not_found");
    }
  });
});
