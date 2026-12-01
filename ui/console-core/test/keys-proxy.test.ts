/**
 * The key routes through the console proxy: the six documented calls are
 * allowed with a session and nothing else is, bodies and status codes pass
 * through as the engine sent them, and no key text is logged.
 */

import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { KEYS_ROUTES, matchEngineRoute } from "../src/server";
import { fakeId, keysEngine } from "./keys-engine";
import { ADMIN_TOKEN, apiRequest, ENGINE_URL, signIn, testServer, type RecordedRequest } from "./helpers";

const BROWSER_HEADERS = {
  origin: "http://console.test",
  "sec-fetch-mode": "cors",
  "sec-fetch-site": "same-origin",
  "sec-fetch-dest": "empty",
  "user-agent": "Mozilla/5.0 (test browser)",
  referer: "http://console.test/keys",
};

const ALL_ROUTES = [
  ["GET", "/api/engine/admin/keys"],
  ["POST", "/api/engine/admin/keys"],
  ["DELETE", `/api/engine/admin/keys/${fakeId("A", 1)}`],
  ["GET", "/api/engine/admin/admin-keys"],
  ["POST", "/api/engine/admin/admin-keys"],
  ["DELETE", `/api/engine/admin/admin-keys/${fakeId("B", 1)}`],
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

describe("key routes through the proxy", () => {
  test("without a session every key route is 401 and nothing reaches the engine", async () => {
    const { app, engine } = testServer(keysEngine());
    for (const [method, path] of ALL_ROUTES) {
      const body = method === "POST" ? JSON.stringify({ name: "x", scope: "data:read" }) : undefined;
      const response = await app.fetch(apiRequest(path, { method, body }));
      expect(response.status).toBe(401);
    }
    expect(engine.requests).toHaveLength(0);
  });

  test("both lists are forwarded with the session's token, no browser headers, no query, and no-store", async () => {
    const { app, engine } = testServer(keysEngine());
    const cookie = await signIn(app);

    const api = await app.fetch(apiRequest("/api/engine/admin/keys?token=x&follow=1", { cookie, headers: { ...BROWSER_HEADERS, "x-vitral-console": "1" } }));
    expect(api.status).toBe(200);
    expect(api.headers.get("cache-control")).toBe("no-store");
    expect(api.headers.get("x-accel-buffering")).toBeNull();
    expect(engine.requests.at(-1)?.url).toBe(`${ENGINE_URL}/admin/keys`);
    expect(engine.requests.at(-1)?.method).toBe("GET");
    expectServerToEngine(engine.requests.at(-1));
    const apiBody = (await api.json()) as { keys: { name: string }[] };
    expect(apiBody.keys.map((row) => row.name)).toEqual(["backend", "old-worker", "tenant-sync"]);

    const dataBrowser = await app.fetch(apiRequest("/api/engine/admin/admin-keys?scope=x", { cookie, headers: BROWSER_HEADERS }));
    expect(dataBrowser.status).toBe(200);
    expect(dataBrowser.headers.get("cache-control")).toBe("no-store");
    expect(engine.requests.at(-1)?.url).toBe(`${ENGINE_URL}/admin/admin-keys`);
    expectServerToEngine(engine.requests.at(-1));
    const dataBrowserBody = (await dataBrowser.json()) as { adminKeys: { name: string; scopes: string[] }[] };
    expect(dataBrowserBody.adminKeys.map((row) => [row.name, row.scopes])).toEqual([
      ["browser-read", ["data:read"]],
      ["auth-desk", ["auth:admin"]],
    ]);
  });

  test("create forwards the JSON body unchanged and relays the 201 with the one-time key, no-store, and nothing logged", async () => {
    const fake = keysEngine();
    const { app, engine } = testServer(fake);
    const cookie = await signIn(app);

    const apiBody = JSON.stringify({ name: "ci-runner", tenant: "acme" });
    const api = await app.fetch(apiRequest("/api/engine/admin/keys", { method: "POST", body: apiBody, cookie, headers: BROWSER_HEADERS }));
    expect(api.status).toBe(201);
    expect(api.headers.get("cache-control")).toBe("no-store");
    const forwarded = engine.requests.at(-1);
    expect(forwarded?.method).toBe("POST");
    expect(forwarded?.url).toBe(`${ENGINE_URL}/admin/keys`);
    expect(forwarded?.body).toBe(apiBody);
    expect(forwarded?.headers["content-type"]).toBe("application/json");
    expectServerToEngine(forwarded);
    const created = (await api.json()) as { id: string; name: string; prefix: string; key: string };
    expect(created.key).toBe(fake.issued[0] ?? "-");
    expect(created.key.startsWith("vtk_")).toBe(true);
    expect(created.prefix).toBe(created.key.slice(0, 12));
    expect(fake.apiKeys.at(-1)?.tenant).toBe("acme");

    const dataBrowserBody = JSON.stringify({ name: "browser-write", scope: "data:write" });
    const dataBrowser = await app.fetch(apiRequest("/api/engine/admin/admin-keys", { method: "POST", body: dataBrowserBody, cookie, headers: BROWSER_HEADERS }));
    expect(dataBrowser.status).toBe(201);
    expect(dataBrowser.headers.get("cache-control")).toBe("no-store");
    expect(engine.requests.at(-1)?.url).toBe(`${ENGINE_URL}/admin/admin-keys`);
    expect(engine.requests.at(-1)?.body).toBe(dataBrowserBody);
    expectServerToEngine(engine.requests.at(-1));
    const createdDataBrowser = (await dataBrowser.json()) as { scopes: string[]; key: string };
    expect(createdDataBrowser.scopes).toEqual(["data:write"]);
    expect(createdDataBrowser.key).toBe(fake.issued[1] ?? "-");

    // Neither key text, nor the admin token, nor any part of a body is logged.
    const text = logged.join("\n");
    for (const key of fake.issued) {
      expect(text).not.toContain(key);
      expect(text).not.toContain(key.slice(4));
    }
    expect(text).not.toContain(ADMIN_TOKEN);
    expect(text).not.toContain("ci-runner");
    // The key never travels in a URL.
    for (const request of engine.requests) for (const key of fake.issued) expect(request.url).not.toContain(key);
  });

  test("create errors pass through with the engine's own text", async () => {
    const { app } = testServer(keysEngine());
    const cookie = await signIn(app);
    const cases: [string, unknown, number, string][] = [
      ["/api/engine/admin/keys", { name: "backend" }, 409, "an active key with that name already exists"],
      ["/api/engine/admin/keys", { name: "bad name" }, 400, "invalid name"],
      ["/api/engine/admin/keys", { name: "ok", tenant: "a/b" }, 400, "invalid tenant"],
      ["/api/engine/admin/admin-keys", { name: "x", scope: "data:all" }, 400, "invalid scope"],
      ["/api/engine/admin/admin-keys", { name: "browser-read", scope: "data:read" }, 409, "an active key with that name already exists"],
    ];
    for (const [path, body, status, error] of cases) {
      const response = await app.fetch(apiRequest(path, { method: "POST", body: JSON.stringify(body), cookie }));
      expect(response.status).toBe(status);
      expect(response.headers.get("cache-control")).toBe("no-store");
      expect(await response.json()).toEqual({ error });
    }
    const broken = await app.fetch(apiRequest("/api/engine/admin/keys", { method: "POST", body: "{not json", cookie }));
    expect(broken.status).toBe(400);
    expect(await broken.json()).toEqual({ error: "invalid JSON" });
  });

  test("revoke forwards the encoded id and passes 200, 404 `does not exist`, and 409 through", async () => {
    const fake = keysEngine();
    const { app, engine } = testServer(fake);
    const cookie = await signIn(app);

    const id = fakeId("A", 1);
    const revoked = await app.fetch(apiRequest(`/api/engine/admin/keys/${id}`, { method: "DELETE", cookie, headers: BROWSER_HEADERS }));
    expect(revoked.status).toBe(200);
    expect(revoked.headers.get("cache-control")).toBe("no-store");
    expect(engine.requests.at(-1)?.method).toBe("DELETE");
    expect(engine.requests.at(-1)?.url).toBe(`${ENGINE_URL}/admin/keys/${id}`);
    expect(engine.requests.at(-1)?.body).toBe("");
    expectServerToEngine(engine.requests.at(-1));
    const row = (await revoked.json()) as { id: string; revokedAt: string | null };
    expect(row.id).toBe(id);
    expect(row.revokedAt).not.toBeNull();

    // Again by id: the same date.
    const again = await app.fetch(apiRequest(`/api/engine/admin/keys/${id}`, { method: "DELETE", cookie }));
    expect(((await again.json()) as { revokedAt: string }).revokedAt).toBe(row.revokedAt ?? "-");

    // By name, when only a revoked key has it: 404.
    const missing = await app.fetch(apiRequest("/api/engine/admin/keys/backend", { method: "DELETE", cookie }));
    expect(missing.status).toBe(404);
    expect(await missing.json()).toEqual({ error: "does not exist" });

    // An encoded reference is forwarded as sent.
    await app.fetch(apiRequest("/api/engine/admin/admin-keys/a%20b", { method: "DELETE", cookie }));
    expect(engine.requests.at(-1)?.url).toBe(`${ENGINE_URL}/admin/admin-keys/a%20b`);

    // The id of one key that is also the active name of another: 409.
    fake.dataBrowserKeys.push({ id: "01JTESTB000000000000000099", name: fakeId("B", 1), prefix: "vak_00000099", scopes: ["data:read"], createdAt: "2026-12-01T00:00:00+00:00", revokedAt: null });
    const ambiguous = await app.fetch(apiRequest(`/api/engine/admin/admin-keys/${fakeId("B", 1)}`, { method: "DELETE", cookie }));
    expect(ambiguous.status).toBe(409);
    expect(ambiguous.headers.get("cache-control")).toBe("no-store");
    expect(await ambiguous.json()).toEqual({ error: "matches one key's id and another key's name" });
  });

  test("only the documented methods are allowed", async () => {
    const { app, engine } = testServer(keysEngine());
    const cookie = await signIn(app);
    const before = engine.requests.length;
    const cases: [string, string, string][] = [
      ["PUT", "/api/engine/admin/keys", "GET, POST"],
      ["DELETE", "/api/engine/admin/keys", "GET, POST"],
      ["PATCH", "/api/engine/admin/keys", "GET, POST"],
      ["GET", "/api/engine/admin/keys/k1", "DELETE"],
      ["POST", "/api/engine/admin/keys/k1", "DELETE"],
      ["PUT", "/api/engine/admin/keys/k1", "DELETE"],
      ["PUT", "/api/engine/admin/admin-keys", "GET, POST"],
      ["DELETE", "/api/engine/admin/admin-keys", "GET, POST"],
      ["GET", "/api/engine/admin/admin-keys/k1", "DELETE"],
      ["POST", "/api/engine/admin/admin-keys/k1", "DELETE"],
    ];
    for (const [method, path, allow] of cases) {
      const response = await app.fetch(apiRequest(path, { method, cookie, body: method === "GET" ? undefined : "{}" }));
      expect(response.status).toBe(405);
      expect(response.headers.get("allow")).toBe(allow);
    }
    expect(engine.requests.length).toBe(before);
  });

  test("a POST body over 1 MiB is refused locally; a larger-than-default one is forwarded", async () => {
    const { app, engine } = testServer(keysEngine());
    const cookie = await signIn(app);
    for (const path of ["/api/engine/admin/keys", "/api/engine/admin/admin-keys"]) {
      const before = engine.requests.length;
      const huge = JSON.stringify({ name: "x".repeat(1024 * 1024) });
      const refused = await app.fetch(apiRequest(path, { method: "POST", body: huge, cookie }));
      expect(refused.status).toBe(400);
      expect(((await refused.json()) as { error: { code: string } }).error.code).toBe("invalid_request");
      expect(engine.requests.length).toBe(before);

      // 100 KiB is above the proxy's 64 KiB default but within the route's 1 MiB: the engine decides.
      const large = JSON.stringify({ name: "x".repeat(100 * 1024), scope: "data:read" });
      const forwarded = await app.fetch(apiRequest(path, { method: "POST", body: large, cookie }));
      expect(forwarded.status).toBe(400);
      expect(await forwarded.json()).toEqual({ error: "invalid name" });
      expect(engine.requests.length).toBe(before + 1);
    }
  });

  test("other admin routes and unsafe references stay 404 and never reach the engine", async () => {
    const { app, engine } = testServer(keysEngine());
    const cookie = await signIn(app);
    const before = engine.requests.length;
    const paths = [
      "/api/engine/admin/sql-readers",
      "/api/engine/admin/sql-readers/reader",
      "/api/engine/admin/export",
      "/api/engine/metrics",
      "/api/engine/admin/keys/",
      "/api/engine/admin/keys/%2e%2e",
      "/api/engine/admin/keys/.",
      "/api/engine/admin/keys/A%00B",
      "/api/engine/admin/keys/A/B",
      "/api/engine/admin/admin-keys/",
      "/api/engine/admin/admin-keys/%2E%2E",
      "/api/engine/admin/admin-keys/A/B",
      "/api/engine/admin/keysx",
      "/api/engine/admin/admin-key",
      "/api/engine/api/mutation",
    ];
    for (const path of paths) {
      for (const method of ["GET", "POST", "DELETE"]) {
        const response = await app.fetch(apiRequest(path, { method, cookie, body: method === "POST" ? "{}" : undefined }));
        expect(response.status).toBe(404);
      }
    }
    expect(engine.requests.length).toBe(before);
  });

  test("key calls are ordinary calls: the whole call is timed", async () => {
    const { app } = testServer(keysEngine({ hang: true }), { engineTimeoutMs: 50 });
    const cookie = await signIn(app);
    const response = await app.fetch(apiRequest("/api/engine/admin/keys", { method: "POST", body: JSON.stringify({ name: "x" }), cookie }));
    expect(response.status).toBe(502);
    expect(((await response.json()) as { error: { code: string } }).error.code).toBe("internal");
  });
});

describe("key route matching", () => {
  test("the six documented routes match, with `:nameOrId` taken from the path", () => {
    const cases: [string, string][] = [
      ["GET", "/admin/keys"],
      ["POST", "/admin/keys"],
      ["DELETE", "/admin/keys/backend"],
      ["DELETE", `/admin/keys/${fakeId("A", 1)}`],
      ["GET", "/admin/admin-keys"],
      ["POST", "/admin/admin-keys"],
      ["DELETE", "/admin/admin-keys/browser-read"],
    ];
    for (const [method, path] of cases) {
      const match = matchEngineRoute(KEYS_ROUTES, method, path);
      expect(match.kind).toBe("match");
      if (match.kind === "match") expect(match.enginePath).toBe(path);
    }
    expect(KEYS_ROUTES).toHaveLength(6);
    for (const route of KEYS_ROUTES) {
      expect(route.stream).toBeUndefined();
      expect(route.query).toBeUndefined();
      expect(route.maxBodyBytes).toBe(route.method === "POST" ? 1024 * 1024 : undefined);
    }
    expect(matchEngineRoute(KEYS_ROUTES, "GET", "/admin/env").kind).toBe("not_found");
    expect(matchEngineRoute(KEYS_ROUTES, "GET", "/admin/sql-readers").kind).toBe("not_found");
  });
});
