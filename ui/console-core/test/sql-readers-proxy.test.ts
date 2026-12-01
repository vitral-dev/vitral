/**
 * The SQL reader routes through the console proxy: the four documented calls
 * are allowed with a session and nothing else is, bodies and status codes
 * pass through as the engine sent them, and no password is logged.
 */

import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { matchEngineRoute, OSS_ENGINE_ROUTES, SQL_READER_ROUTES } from "../src/server";
import { DATABASE, existsError, missingError, NAME_ERROR, RESERVED_ERROR, sqlReadersEngine, UNHARDENED_ERROR } from "./sql-readers-engine";
import { ADMIN_TOKEN, apiRequest, ENGINE_URL, signIn, testServer, type RecordedRequest } from "./helpers";

const BROWSER_HEADERS = {
  origin: "http://console.test",
  "sec-fetch-mode": "cors",
  "sec-fetch-site": "same-origin",
  "sec-fetch-dest": "empty",
  "user-agent": "Mozilla/5.0 (test browser)",
  referer: "http://console.test/sql-readers",
};

const ALL_ROUTES = [
  ["GET", "/api/engine/admin/sql-readers"],
  ["POST", "/api/engine/admin/sql-readers"],
  ["PUT", "/api/engine/admin/sql-readers/metabase/allowed-ips"],
  ["DELETE", "/api/engine/admin/sql-readers/metabase"],
] as const;

function expectServerToEngine(request: RecordedRequest | undefined) {
  expect(request).toBeDefined();
  const headers = request?.headers ?? {};
  expect(headers.authorization).toBe(`Bearer ${ADMIN_TOKEN}`);
  expect(headers.accept).toBe("application/json");
  expect(headers["x-vitral-actor"]).toBe("console");
  expect(headers.origin).toBeUndefined();
  expect(headers.cookie).toBeUndefined();
  expect(headers.referer).toBeUndefined();
  expect(headers["user-agent"]).not.toBe(BROWSER_HEADERS["user-agent"]);
  expect(headers["x-vitral-console"]).toBeUndefined();
  for (const name of Object.keys(headers)) expect(name.startsWith("sec-fetch-")).toBe(false);
}

/** Every `console.*` call made while a test runs. */
const logged: string[] = [];
const originals = { log: console.log, info: console.info, warn: console.warn, error: console.error, debug: console.debug };

beforeEach(() => {
  logged.length = 0;
  for (const name of Object.keys(originals) as (keyof typeof originals)[]) {
    console[name] = (...args: unknown[]) => void logged.push(args.map(String).join(" "));
  }
});

afterEach(() => {
  Object.assign(console, originals);
});

describe("SQL reader routes through the proxy", () => {
  test("without a session every reader route is 401 and nothing reaches the engine", async () => {
    const { app, engine } = testServer(sqlReadersEngine());
    for (const [method, path] of ALL_ROUTES) {
      const body = method === "POST" || method === "PUT" ? JSON.stringify({ name: "x", allowedIps: [] }) : undefined;
      const response = await app.fetch(apiRequest(path, { method, body }));
      expect(response.status).toBe(401);
    }
    expect(engine.requests).toHaveLength(0);
  });

  test("the list is forwarded with the session's token, no browser headers, no query, and no-store", async () => {
    const { app, engine } = testServer(sqlReadersEngine({ unhardened: true }));
    const cookie = await signIn(app);
    const response = await app.fetch(
      apiRequest("/api/engine/admin/sql-readers?token=x&role=y", { cookie, headers: { ...BROWSER_HEADERS, "x-vitral-console": "1" } }),
    );
    expect(response.status).toBe(200);
    expect(response.headers.get("cache-control")).toBe("no-store");
    expect(response.headers.get("x-accel-buffering")).toBeNull();
    expect(engine.requests.at(-1)?.url).toBe(`${ENGINE_URL}/admin/sql-readers`);
    expect(engine.requests.at(-1)?.method).toBe("GET");
    expectServerToEngine(engine.requests.at(-1));
    const body = (await response.json()) as { readers: { role: string }[]; hardening: { status: string; missing: string[] } };
    expect(body.readers.map((row) => row.role)).toEqual([`${DATABASE}_metabase`, `${DATABASE}_agency`, `${DATABASE}_restored`]);
    expect(body.hardening).toEqual({ status: "pending", missing: ["lo_import", "pg_advisory_lock"] });
  });

  test("create forwards the JSON body unchanged and relays the 201 with the one-time password, no-store, and nothing logged", async () => {
    const fake = sqlReadersEngine();
    const { app, engine } = testServer(fake);
    const cookie = await signIn(app);

    const sent = JSON.stringify({ name: "looker", tenants: ["acme"], allowedIps: ["203.0.113.9"], connections: 2 });
    const response = await app.fetch(apiRequest("/api/engine/admin/sql-readers", { method: "POST", body: sent, cookie, headers: BROWSER_HEADERS }));
    expect(response.status).toBe(201);
    expect(response.headers.get("cache-control")).toBe("no-store");
    const forwarded = engine.requests.at(-1);
    expect(forwarded?.method).toBe("POST");
    expect(forwarded?.url).toBe(`${ENGINE_URL}/admin/sql-readers`);
    expect(forwarded?.body).toBe(sent);
    expect(forwarded?.headers["content-type"]).toBe("application/json");
    expectServerToEngine(forwarded);
    const created = (await response.json()) as Record<string, unknown>;
    expect(created).toEqual({
      role: `${DATABASE}_looker`,
      password: fake.issued[0] ?? "-",
      database: DATABASE,
      schema: "vitral_read",
      tenants: ["acme"],
      allowedIps: ["203.0.113.9/32"],
      connections: 2,
      skipped: ["_auth_x: reserved name of the _auth area"],
    });

    // Neither the password, nor the admin token, nor any part of a body is logged.
    const text = logged.join("\n");
    for (const password of fake.issued) expect(text).not.toContain(password);
    expect(text).not.toContain("test-password-not-real");
    expect(text).not.toContain(ADMIN_TOKEN);
    expect(text).not.toContain("looker");
    // The password never travels in a URL.
    for (const request of engine.requests) for (const password of fake.issued) expect(request.url).not.toContain(password);
  });

  test("create errors (400, 409 exists, 409 unhardened) pass through with the engine's own text", async () => {
    const { app } = testServer(sqlReadersEngine());
    const cookie = await signIn(app);
    const cases: [unknown, number, string][] = [
      [{ name: "metabase" }, 409, existsError(`${DATABASE}_metabase`)],
      [{ name: "Bad-Name" }, 400, NAME_ERROR],
      [{ name: "vitral_browser" }, 400, RESERVED_ERROR],
      [{ name: "x", connections: 101 }, 400, "connections: 1 to 100"],
      [{ name: "x", allowedIps: ["nope"] }, 400, "invalid network: nope"],
    ];
    for (const [body, status, error] of cases) {
      const response = await app.fetch(apiRequest("/api/engine/admin/sql-readers", { method: "POST", body: JSON.stringify(body), cookie }));
      expect(response.status).toBe(status);
      expect(response.headers.get("cache-control")).toBe("no-store");
      expect(await response.json()).toEqual({ error });
    }

    const unhardened = testServer(sqlReadersEngine({ unhardened: true }));
    const unhardenedCookie = await signIn(unhardened.app);
    const refused = await unhardened.app.fetch(
      apiRequest("/api/engine/admin/sql-readers", { method: "POST", body: JSON.stringify({ name: "fresh" }), cookie: unhardenedCookie }),
    );
    expect(refused.status).toBe(409);
    expect(await refused.json()).toEqual({ error: UNHARDENED_ERROR });
  });

  test("allowed IPs forwards `:name` and the body, and passes 200 and 404 through", async () => {
    const fake = sqlReadersEngine();
    const { app, engine } = testServer(fake);
    const cookie = await signIn(app);

    const sent = JSON.stringify({ allowedIps: ["192.0.2.1", "198.51.100.0/24"] });
    const response = await app.fetch(
      apiRequest("/api/engine/admin/sql-readers/metabase/allowed-ips", { method: "PUT", body: sent, cookie, headers: BROWSER_HEADERS }),
    );
    expect(response.status).toBe(200);
    expect(response.headers.get("cache-control")).toBe("no-store");
    expect(engine.requests.at(-1)?.method).toBe("PUT");
    expect(engine.requests.at(-1)?.url).toBe(`${ENGINE_URL}/admin/sql-readers/metabase/allowed-ips`);
    expect(engine.requests.at(-1)?.body).toBe(sent);
    expectServerToEngine(engine.requests.at(-1));
    expect(((await response.json()) as { allowedIps: string[] }).allowedIps).toEqual(["192.0.2.1/32", "198.51.100.0/24"]);

    // By role name, emptying the list.
    const cleared = await app.fetch(
      apiRequest(`/api/engine/admin/sql-readers/${DATABASE}_agency/allowed-ips`, { method: "PUT", body: JSON.stringify({ allowedIps: [] }), cookie }),
    );
    expect(cleared.status).toBe(200);
    expect(engine.requests.at(-1)?.url).toBe(`${ENGINE_URL}/admin/sql-readers/${DATABASE}_agency/allowed-ips`);
    expect(fake.readers.find((row) => row.role === `${DATABASE}_agency`)?.allowedIps).toEqual([]);

    const missing = await app.fetch(
      apiRequest("/api/engine/admin/sql-readers/ghost/allowed-ips", { method: "PUT", body: JSON.stringify({ allowedIps: [] }), cookie }),
    );
    expect(missing.status).toBe(404);
    expect(missing.headers.get("cache-control")).toBe("no-store");
    expect(await missing.json()).toEqual({ error: missingError("ghost") });

    const reserved = await app.fetch(
      apiRequest("/api/engine/admin/sql-readers/vitral_browser/allowed-ips", { method: "PUT", body: JSON.stringify({ allowedIps: [] }), cookie }),
    );
    expect(reserved.status).toBe(400);
    expect(await reserved.json()).toEqual({ error: "the browser reader cannot be modified" });
  });

  test("revoke forwards the encoded name and passes 200 and 404 through with no-store", async () => {
    const fake = sqlReadersEngine();
    const { app, engine } = testServer(fake);
    const cookie = await signIn(app);

    const revoked = await app.fetch(apiRequest(`/api/engine/admin/sql-readers/${DATABASE}_metabase`, { method: "DELETE", cookie, headers: BROWSER_HEADERS }));
    expect(revoked.status).toBe(200);
    // The engine sends no Cache-Control here; the relay adds it.
    expect(revoked.headers.get("cache-control")).toBe("no-store");
    expect(engine.requests.at(-1)?.method).toBe("DELETE");
    expect(engine.requests.at(-1)?.url).toBe(`${ENGINE_URL}/admin/sql-readers/${DATABASE}_metabase`);
    expect(engine.requests.at(-1)?.body).toBe("");
    expectServerToEngine(engine.requests.at(-1));
    expect(await revoked.json()).toEqual({ role: `${DATABASE}_metabase`, revoked: true });

    const again = await app.fetch(apiRequest("/api/engine/admin/sql-readers/metabase", { method: "DELETE", cookie }));
    expect(again.status).toBe(404);
    expect(again.headers.get("cache-control")).toBe("no-store");
    expect(await again.json()).toEqual({ error: missingError("metabase") });

    // An encoded name is forwarded as sent.
    await app.fetch(apiRequest("/api/engine/admin/sql-readers/a%20b", { method: "DELETE", cookie }));
    expect(engine.requests.at(-1)?.url).toBe(`${ENGINE_URL}/admin/sql-readers/a%20b`);
  });

  test("only the documented methods are allowed", async () => {
    const { app, engine } = testServer(sqlReadersEngine());
    const cookie = await signIn(app);
    const before = engine.requests.length;
    const cases: [string, string, string][] = [
      ["PUT", "/api/engine/admin/sql-readers", "GET, POST"],
      ["DELETE", "/api/engine/admin/sql-readers", "GET, POST"],
      ["PATCH", "/api/engine/admin/sql-readers", "GET, POST"],
      ["GET", "/api/engine/admin/sql-readers/metabase", "DELETE"],
      ["POST", "/api/engine/admin/sql-readers/metabase", "DELETE"],
      ["PUT", "/api/engine/admin/sql-readers/metabase", "DELETE"],
      ["GET", "/api/engine/admin/sql-readers/metabase/allowed-ips", "PUT"],
      ["POST", "/api/engine/admin/sql-readers/metabase/allowed-ips", "PUT"],
      ["DELETE", "/api/engine/admin/sql-readers/metabase/allowed-ips", "PUT"],
    ];
    for (const [method, path, allow] of cases) {
      const response = await app.fetch(apiRequest(path, { method, cookie, body: method === "GET" ? undefined : "{}" }));
      expect(response.status).toBe(405);
      expect(response.headers.get("allow")).toBe(allow);
    }
    expect(engine.requests.length).toBe(before);
  });

  test("a body over 1 MiB is refused locally; a larger-than-default one is forwarded", async () => {
    const { app, engine } = testServer(sqlReadersEngine());
    const cookie = await signIn(app);
    const cases: [string, string, Record<string, unknown>, Record<string, unknown>, string][] = [
      ["POST", "/api/engine/admin/sql-readers", { name: "x".repeat(1024 * 1024) }, { name: "x".repeat(100 * 1024) }, NAME_ERROR],
      ["PUT", "/api/engine/admin/sql-readers/metabase/allowed-ips", { allowedIps: ["1".repeat(1024 * 1024)] }, { allowedIps: ["1".repeat(100 * 1024)] }, `invalid network: ${"1".repeat(100 * 1024)}`],
    ];
    for (const [method, path, huge, large, error] of cases) {
      const before = engine.requests.length;
      const refused = await app.fetch(apiRequest(path, { method, body: JSON.stringify(huge), cookie }));
      expect(refused.status).toBe(400);
      expect(((await refused.json()) as { error: { code: string } }).error.code).toBe("invalid_request");
      expect(engine.requests.length).toBe(before);

      // 100 KiB is above the proxy's 64 KiB default but within the route's 1 MiB: the engine decides.
      const forwarded = await app.fetch(apiRequest(path, { method, body: JSON.stringify(large), cookie }));
      expect(forwarded.status).toBe(400);
      expect(await forwarded.json()).toEqual({ error });
      expect(engine.requests.length).toBe(before + 1);
    }
  });

  test("other admin routes and unsafe names stay 404 and never reach the engine", async () => {
    const { app, engine } = testServer(sqlReadersEngine());
    const cookie = await signIn(app);
    const before = engine.requests.length;
    const paths = [
      "/api/engine/admin/export",
      "/api/engine/metrics/reset",
      "/api/engine/admin/sql-readers/",
      "/api/engine/admin/sql-readers/%2e%2e",
      "/api/engine/admin/sql-readers/.",
      "/api/engine/admin/sql-readers/A%00B",
      "/api/engine/admin/sql-readers/a/b",
      "/api/engine/admin/sql-readers/a/allowed-ips/x",
      "/api/engine/admin/sql-readers/%2e%2e/allowed-ips",
      "/api/engine/admin/sql-readers//allowed-ips",
      "/api/engine/admin/sql-reader",
      "/api/engine/admin/sql-readersx",
    ];
    for (const path of paths) {
      for (const method of ["GET", "POST", "PUT", "DELETE"]) {
        const response = await app.fetch(apiRequest(path, { method, cookie, body: method === "POST" || method === "PUT" ? "{}" : undefined }));
        expect(response.status).toBe(404);
      }
    }
    expect(engine.requests.length).toBe(before);
  });

  test("reader calls are ordinary calls: the whole call is timed", async () => {
    const { app } = testServer(sqlReadersEngine({ hang: true }), { engineTimeoutMs: 50 });
    const cookie = await signIn(app);
    const response = await app.fetch(apiRequest("/api/engine/admin/sql-readers", { method: "POST", body: JSON.stringify({ name: "x" }), cookie }));
    expect(response.status).toBe(502);
    expect(((await response.json()) as { error: { code: string } }).error.code).toBe("internal");
  });
});

describe("SQL reader route matching", () => {
  test("the four documented routes match, with `:name` taken from the path", () => {
    const cases: [string, string][] = [
      ["GET", "/admin/sql-readers"],
      ["POST", "/admin/sql-readers"],
      ["PUT", "/admin/sql-readers/metabase/allowed-ips"],
      ["PUT", `/admin/sql-readers/${DATABASE}_metabase/allowed-ips`],
      ["DELETE", "/admin/sql-readers/metabase"],
      ["DELETE", `/admin/sql-readers/${DATABASE}_metabase`],
    ];
    for (const [method, path] of cases) {
      const match = matchEngineRoute(SQL_READER_ROUTES, method, path);
      expect(match.kind).toBe("match");
      if (match.kind === "match") expect(match.enginePath).toBe(path);
    }
    expect(SQL_READER_ROUTES).toHaveLength(4);
    for (const route of SQL_READER_ROUTES) {
      expect(route.stream).toBeUndefined();
      expect(route.query).toBeUndefined();
      expect(route.maxBodyBytes).toBe(route.method === "POST" || route.method === "PUT" ? 1024 * 1024 : undefined);
    }
    for (const route of SQL_READER_ROUTES) expect(OSS_ENGINE_ROUTES).toContain(route);
    expect(matchEngineRoute(SQL_READER_ROUTES, "GET", "/admin/keys").kind).toBe("not_found");
    expect(matchEngineRoute(OSS_ENGINE_ROUTES, "GET", "/admin/export").kind).toBe("not_found");
    expect(matchEngineRoute(OSS_ENGINE_ROUTES, "GET", "/metrics/reset").kind).toBe("not_found");
  });
});
