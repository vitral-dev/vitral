/**
 * The env routes through the console proxy: the four documented calls are
 * allowed with a session and nothing else is, bodies and status codes pass
 * through as the engine sent them, and no value is logged.
 */

import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { ENV_ROUTES, matchEngineRoute } from "../src/server";
import { envEngine, SECRET_VALUE } from "./env-engine";
import { ADMIN_TOKEN, apiRequest, ENGINE_URL, signIn, testServer, type RecordedRequest } from "./helpers";

const BROWSER_HEADERS = {
  origin: "http://console.test",
  "sec-fetch-mode": "cors",
  "sec-fetch-site": "same-origin",
  "sec-fetch-dest": "empty",
  "user-agent": "Mozilla/5.0 (test browser)",
  referer: "http://console.test/env",
};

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

describe("env routes through the proxy", () => {
  test("without a session every env route is 401 and nothing reaches the engine", async () => {
    const { app, engine } = testServer(envEngine());
    for (const [method, path] of [
      ["GET", "/api/engine/admin/env"],
      ["GET", "/api/engine/admin/env/API_TOKEN"],
      ["PUT", "/api/engine/admin/env/API_TOKEN"],
      ["DELETE", "/api/engine/admin/env/API_TOKEN"],
    ] as const) {
      const body = method === "PUT" ? JSON.stringify({ value: "test-value" }) : undefined;
      const response = await app.fetch(apiRequest(path, { method, body }));
      expect(response.status).toBe(401);
    }
    expect(engine.requests).toHaveLength(0);
  });

  test("list is forwarded with the session's token, no browser headers, and no-store", async () => {
    const { app, engine } = testServer(envEngine());
    const cookie = await signIn(app);
    const response = await app.fetch(apiRequest("/api/engine/admin/env?follow=1&token=x", { cookie, headers: { ...BROWSER_HEADERS, "x-vitral-console": "1" } }));
    expect(response.status).toBe(200);
    expect(response.headers.get("cache-control")).toBe("no-store");
    expect(response.headers.get("x-accel-buffering")).toBeNull();
    const forwarded = engine.requests.at(-1);
    // Not a stream, and no query string reaches the engine.
    expect(forwarded?.url).toBe(`${ENGINE_URL}/admin/env`);
    expect(forwarded?.method).toBe("GET");
    expectServerToEngine(forwarded);
    const body = await response.json();
    expect(body).toEqual({
      vars: [
        { name: "API_TOKEN", source: "table", updatedAt: "2026-12-01T10:00:00.123456+00:00" },
        { name: "REGION", source: "container", updatedAt: null },
      ],
    });
  });

  test("get forwards the encoded name and relays the value with no-store", async () => {
    const { app, engine } = testServer(envEngine());
    const cookie = await signIn(app);
    const response = await app.fetch(apiRequest("/api/engine/admin/env/API_TOKEN", { cookie, headers: BROWSER_HEADERS }));
    expect(response.status).toBe(200);
    expect(response.headers.get("cache-control")).toBe("no-store");
    expect(await response.json()).toEqual({ name: "API_TOKEN", value: SECRET_VALUE, source: "table" });
    expect(engine.requests.at(-1)?.url).toBe(`${ENGINE_URL}/admin/env/API_TOKEN`);
    expectServerToEngine(engine.requests.at(-1));

    // A name the engine refuses is forwarded as sent (still encoded) and its 400 comes back as is.
    const bad = await app.fetch(apiRequest("/api/engine/admin/env/bad%20name", { cookie }));
    expect(engine.requests.at(-1)?.url).toBe(`${ENGINE_URL}/admin/env/bad%20name`);
    expect(bad.status).toBe(400);
    expect((await bad.json()).error).toContain("invalid variable name");

    const missing = await app.fetch(apiRequest("/api/engine/admin/env/NOPE", { cookie }));
    expect(missing.status).toBe(404);
    expect(await missing.json()).toEqual({ error: "does not exist" });
  });

  test("put forwards the JSON body unchanged and a 204 passes through", async () => {
    const fake = envEngine();
    const { app, engine } = testServer(fake);
    const cookie = await signIn(app);
    const body = JSON.stringify({ value: "  test-value \n" });
    const response = await app.fetch(apiRequest("/api/engine/admin/env/NEW_VAR", { method: "PUT", body, cookie, headers: BROWSER_HEADERS }));
    expect(response.status).toBe(204);
    expect(await response.text()).toBe("");
    expect(response.headers.get("cache-control")).toBe("no-store");
    const forwarded = engine.requests.at(-1);
    expect(forwarded?.method).toBe("PUT");
    expect(forwarded?.url).toBe(`${ENGINE_URL}/admin/env/NEW_VAR`);
    expect(forwarded?.body).toBe(body);
    expect(forwarded?.headers["content-type"]).toBe("application/json");
    expectServerToEngine(forwarded);
    expect(fake.table.get("NEW_VAR")?.value).toBe("  test-value \n");

    const partly = await app.fetch(apiRequest("/api/engine/admin/env/BROKEN_REPLICA", { method: "PUT", body, cookie }));
    expect(partly.status).toBe(500);
    expect(await partly.json()).toEqual({ error: "saved; could not be applied on this replica" });
  });

  test("delete passes a 204 and the engine's 404 `it is not in the table` through", async () => {
    const { app, engine } = testServer(envEngine());
    const cookie = await signIn(app);
    const removed = await app.fetch(apiRequest("/api/engine/admin/env/API_TOKEN", { method: "DELETE", cookie, headers: BROWSER_HEADERS }));
    expect(removed.status).toBe(204);
    expect(engine.requests.at(-1)?.method).toBe("DELETE");
    expect(engine.requests.at(-1)?.body).toBe("");
    expectServerToEngine(engine.requests.at(-1));

    const containerOnly = await app.fetch(apiRequest("/api/engine/admin/env/REGION", { method: "DELETE", cookie }));
    expect(containerOnly.status).toBe(404);
    expect(containerOnly.headers.get("cache-control")).toBe("no-store");
    expect(await containerOnly.json()).toEqual({ error: "it is not in the table" });
  });

  test("only the documented methods are allowed", async () => {
    const { app, engine } = testServer(envEngine());
    const cookie = await signIn(app);
    const before = engine.requests.length;
    const cases: [string, string, string][] = [
      ["POST", "/api/engine/admin/env", "GET"],
      ["PUT", "/api/engine/admin/env", "GET"],
      ["DELETE", "/api/engine/admin/env", "GET"],
      ["POST", "/api/engine/admin/env/API_TOKEN", "GET, PUT, DELETE"],
      ["PATCH", "/api/engine/admin/env/API_TOKEN", "GET, PUT, DELETE"],
    ];
    for (const [method, path, allow] of cases) {
      const response = await app.fetch(apiRequest(path, { method, cookie, body: method === "GET" ? undefined : "{}" }));
      expect(response.status).toBe(405);
      expect(response.headers.get("allow")).toBe(allow);
    }
    expect(engine.requests.length).toBe(before);
  });

  test("a PUT body over 1 MiB is refused locally; a larger-than-default one is forwarded and the engine decides", async () => {
    const { app, engine } = testServer(envEngine());
    const cookie = await signIn(app);
    const before = engine.requests.length;
    const huge = JSON.stringify({ value: "x".repeat(1024 * 1024) });
    const refused = await app.fetch(apiRequest("/api/engine/admin/env/BIG", { method: "PUT", body: huge, cookie }));
    expect(refused.status).toBe(400);
    expect((await refused.json()).error.code).toBe("invalid_request");
    expect(engine.requests.length).toBe(before);

    // 100 KiB is above the proxy's 64 KiB default but within the route's 1 MiB: the engine decides
    // (here it refuses, since a value is capped at 8 KiB, and its 400 comes back as is).
    const large = JSON.stringify({ value: "x".repeat(100 * 1024) });
    const forwarded = await app.fetch(apiRequest("/api/engine/admin/env/BIG", { method: "PUT", body: large, cookie }));
    expect(engine.requests.length).toBe(before + 1);
    expect(engine.requests.at(-1)?.body).toBe(large);
    expect(forwarded.status).toBe(400);
    expect(await forwarded.json()).toEqual({ error: "BIG: the value exceeds 8192 bytes" });
  });

  test("other admin routes and unsafe names stay 404 and never reach the engine", async () => {
    const { app, engine } = testServer(envEngine());
    const cookie = await signIn(app);
    const before = engine.requests.length;
    const paths = [
      "/api/engine/admin/keys",
      "/api/engine/admin/keys/k1",
      "/api/engine/admin/admin-keys",
      "/api/engine/admin/sql-readers",
      "/api/engine/admin/export",
      "/api/engine/metrics",
      "/api/engine/admin/env/",
      "/api/engine/admin/env/%2e%2e",
      "/api/engine/admin/env/.",
      "/api/engine/admin/env/A%00B",
      "/api/engine/admin/env/A/B",
      "/api/engine/admin/envs",
    ];
    for (const path of paths) {
      for (const method of ["GET", "PUT", "DELETE", "POST"]) {
        const response = await app.fetch(apiRequest(path, { method, cookie, body: method === "PUT" || method === "POST" ? "{}" : undefined }));
        expect(response.status).toBe(404);
      }
    }
    expect(engine.requests.length).toBe(before);
  });

  test("env calls are ordinary calls: the whole call is timed", async () => {
    const { app } = testServer(envEngine({ hang: true }), { engineTimeoutMs: 50 });
    const cookie = await signIn(app);
    const response = await app.fetch(apiRequest("/api/engine/admin/env/API_TOKEN", { cookie }));
    expect(response.status).toBe(502);
    expect((await response.json()).error.code).toBe("internal");
  });

  test("no value or request body is logged", async () => {
    const { app } = testServer(envEngine());
    const cookie = await signIn(app);
    await app.fetch(apiRequest("/api/engine/admin/env/API_TOKEN", { cookie }));
    await app.fetch(apiRequest("/api/engine/admin/env/OTHER", { method: "PUT", body: JSON.stringify({ value: "test-value-put" }), cookie }));
    await app.fetch(apiRequest("/api/engine/admin/env/BROKEN_REPLICA", { method: "PUT", body: JSON.stringify({ value: "test-value-put" }), cookie }));
    const text = logged.join("\n");
    expect(text).not.toContain("test-value");
    expect(text).not.toContain(ADMIN_TOKEN);
  });
});

describe("env route matching", () => {
  test("the four documented routes match, with `:name` taken from the path", () => {
    const cases: [string, string][] = [
      ["GET", "/admin/env"],
      ["GET", "/admin/env/API_URL"],
      ["PUT", "/admin/env/API_URL"],
      ["DELETE", "/admin/env/API_URL"],
    ];
    for (const [method, path] of cases) {
      const match = matchEngineRoute(ENV_ROUTES, method, path);
      expect(match.kind).toBe("match");
      if (match.kind === "match") expect(match.enginePath).toBe(path);
    }
    expect(ENV_ROUTES.find((route) => route.method === "PUT")?.maxBodyBytes).toBe(1024 * 1024);
    for (const route of ENV_ROUTES) {
      expect(route.stream).toBeUndefined();
      expect(route.query).toBeUndefined();
    }
  });
});
