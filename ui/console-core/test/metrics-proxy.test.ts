/**
 * The metrics route through the console proxy. The engine's `GET /metrics`
 * takes `VITRAL_METRICS_TOKEN`, not the admin token, so the proxy sends the
 * console's own copy of it, and only there. A console session is still
 * required, the browser never sees the token, and the reset (`POST`) never
 * reaches the engine.
 */

import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import {
  matchEngineRoute,
  METRICS_ROUTES,
  MIN_METRICS_TOKEN_LENGTH,
  OSS_ENGINE_ROUTES,
  readConsoleConfig,
  usableMetricsToken,
} from "../src/server";
import { METRICS_TOKEN, metricsEngine, metricsSnapshot } from "./metrics-engine";
import { ADMIN_TOKEN, apiRequest, ENGINE_URL, SESSION_SECRET, signIn, testServer, type RecordedRequest } from "./helpers";

const BROWSER_HEADERS = {
  origin: "http://console.test",
  "sec-fetch-mode": "cors",
  "sec-fetch-site": "same-origin",
  "sec-fetch-dest": "empty",
  "user-agent": "Mozilla/5.0 (test browser)",
  referer: "http://console.test/metrics",
  "x-vitral-console": "1",
};

function metricsRequests(requests: RecordedRequest[]): RecordedRequest[] {
  return requests.filter((request) => new URL(request.url).pathname === "/metrics");
}

function expectOnlyServerHeaders(request: RecordedRequest | undefined) {
  expect(request).toBeDefined();
  const headers = request?.headers ?? {};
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

describe("metrics route through the proxy", () => {
  test("signed out: 401, the engine is not called, and the metrics token is not used", async () => {
    const { app, engine } = testServer(metricsEngine(), { metricsToken: METRICS_TOKEN });
    const response = await app.fetch(apiRequest("/api/engine/metrics"));
    expect(response.status).toBe(401);
    const text = await response.text();
    expect(text).not.toContain(METRICS_TOKEN);
    expect(engine.requests).toHaveLength(0);
    // A forged or stale cookie is the same.
    const forged = await app.fetch(apiRequest("/api/engine/metrics", { cookie: "__Host-vitral_console_session=forged" }));
    expect(forged.status).toBe(401);
    expect(engine.requests).toHaveLength(0);
  });

  test("signed in with a token: the engine gets the metrics token, never the admin token, and no browser headers", async () => {
    const { app, engine } = testServer(metricsEngine(), { metricsToken: METRICS_TOKEN });
    const cookie = await signIn(app);
    const response = await app.fetch(apiRequest("/api/engine/metrics?reset=1&token=x", { cookie, headers: BROWSER_HEADERS }));
    expect(response.status).toBe(200);
    expect(response.headers.get("cache-control")).toBe("no-store");
    expect(response.headers.get("content-type")).toContain("application/json");
    expect(response.headers.get("set-cookie")).toBeNull();
    expect(await response.json()).toEqual(metricsSnapshot());

    const [forwarded, ...others] = metricsRequests(engine.requests);
    expect(others).toHaveLength(0);
    // No query string is forwarded, and the method is GET.
    expect(forwarded?.url).toBe(`${ENGINE_URL}/metrics`);
    expect(forwarded?.method).toBe("GET");
    expect(forwarded?.body).toBe("");
    expect(forwarded?.headers.authorization).toBe(`Bearer ${METRICS_TOKEN}`);
    expect(forwarded?.headers.authorization).not.toContain(ADMIN_TOKEN);
    expect(JSON.stringify(forwarded?.headers)).not.toContain(ADMIN_TOKEN);
    expectOnlyServerHeaders(forwarded);
    // The token never comes back to the browser and is never logged.
    expect(logged.join("\n")).not.toContain(METRICS_TOKEN);
  });

  test("other allowlisted routes keep the session's admin token and never get the metrics token", async () => {
    const { app, engine } = testServer(metricsEngine(), { metricsToken: METRICS_TOKEN });
    const cookie = await signIn(app);
    for (const path of ["/api/engine/admin/data/tables", "/api/engine/admin/env", "/api/engine/admin/keys", "/api/engine/admin/sql-readers", "/api/engine/admin/logs"]) {
      const response = await app.fetch(apiRequest(path, { cookie }));
      expect(response.status).toBe(200);
    }
    await app.fetch(apiRequest("/api/engine/metrics", { cookie }));
    const admin = engine.requests.filter((request) => new URL(request.url).pathname !== "/metrics");
    // Sign-in plus five routes.
    expect(admin).toHaveLength(6);
    for (const request of admin) {
      expect(request.headers.authorization).toBe(`Bearer ${ADMIN_TOKEN}`);
      expect(JSON.stringify(request)).not.toContain(METRICS_TOKEN);
    }
    expect(metricsRequests(engine.requests).map((request) => request.headers.authorization)).toEqual([`Bearer ${METRICS_TOKEN}`]);
  });

  for (const [label, token] of [
    ["unset", undefined],
    ["null", null],
    ["empty", ""],
    ["shorter than 16 characters", "short-token-123"],
    ["with a space", "metrics token with spaces 0123"],
  ] as const) {
    test(`signed in, token ${label}: the engine is not called and the answer says how to configure it`, async () => {
      const { app, engine } = testServer(metricsEngine(), { metricsToken: token });
      const cookie = await signIn(app);
      const before = engine.requests.length;
      const response = await app.fetch(apiRequest("/api/engine/metrics", { cookie }));
      expect(response.status).toBe(503);
      expect(response.headers.get("cache-control")).toBe("no-store");
      const body = (await response.json()) as { error: { code: string; message: string } };
      expect(body.error.code).toBe("metrics_not_configured");
      expect(body.error.message).toContain("Metrics are not configured on this console");
      expect(body.error.message).toContain("VITRAL_METRICS_TOKEN (16+ characters)");
      if (token) expect(body.error.message).not.toContain(token);
      expect(engine.requests.length).toBe(before);
      // The session is still alive: the admin routes keep working.
      expect((await app.fetch(apiRequest("/api/engine/admin/data/tables", { cookie }))).status).toBe(200);
    });
  }

  test("the engine's 401 (a different token) is not a sign-out: 502 with an English reason, the session stays", async () => {
    const { app, engine } = testServer(metricsEngine({ engineToken: "engine-has-another-token-0123456789" }), { metricsToken: METRICS_TOKEN });
    const cookie = await signIn(app);
    const response = await app.fetch(apiRequest("/api/engine/metrics", { cookie }));
    expect(response.status).toBe(502);
    expect(response.headers.get("set-cookie")).toBeNull();
    const body = (await response.json()) as { error: { code: string; message: string } };
    expect(body.error.code).toBe("metrics_token_rejected");
    expect(body.error.message).toContain("rejected the console's metrics token");
    expect(JSON.stringify(body)).not.toContain(METRICS_TOKEN);
    expect(metricsRequests(engine.requests)).toHaveLength(1);
    expect((await app.fetch(apiRequest("/api/engine/admin/data/tables", { cookie }))).status).toBe(200);
  });

  test("the engine's 404 (no metrics token on the engine) is explained, and the session stays", async () => {
    const { app } = testServer(metricsEngine({ engineToken: null }), { metricsToken: METRICS_TOKEN });
    const cookie = await signIn(app);
    const response = await app.fetch(apiRequest("/api/engine/metrics", { cookie }));
    expect(response.status).toBe(404);
    expect(response.headers.get("set-cookie")).toBeNull();
    const body = (await response.json()) as { error: { code: string; message: string } };
    expect(body.error.code).toBe("metrics_disabled");
    expect(body.error.message).toContain("Set VITRAL_METRICS_TOKEN (16+ characters) on the engine");
    expect((await app.fetch(apiRequest("/api/engine/admin/data/tables", { cookie }))).status).toBe(200);
  });

  test("POST (the engine's reset) is 405 and never reaches the engine, signed in or not, with or without a token", async () => {
    const fake = metricsEngine();
    const { app, engine } = testServer(fake, { metricsToken: METRICS_TOKEN });
    const cookie = await signIn(app);
    const before = engine.requests.length;
    for (const method of ["POST", "PUT", "DELETE", "PATCH"]) {
      const response = await app.fetch(apiRequest("/api/engine/metrics", { method, cookie, body: method === "DELETE" ? undefined : "{}" }));
      expect(response.status).toBe(405);
      expect(response.headers.get("allow")).toBe("GET");
    }
    const signedOut = await app.fetch(apiRequest("/api/engine/metrics", { method: "POST", body: "{}" }));
    expect(signedOut.status).toBe(401);
    expect(engine.requests.length).toBe(before);
    expect(fake.resets).toBe(0);
  });

  test("other paths near /metrics, /admin/export, and unbuilt admin routes stay 404 and never reach the engine", async () => {
    const { app, engine } = testServer(metricsEngine(), { metricsToken: METRICS_TOKEN });
    const cookie = await signIn(app);
    const before = engine.requests.length;
    for (const path of [
      "/api/engine/admin/export",
      "/api/engine/admin/functions",
      "/api/engine/admin/deploy",
      "/api/engine/admin/auth/users",
      "/api/engine/metrics/reset",
      "/api/engine/metrics/",
      "/api/engine/metricsx",
      "/api/engine/admin/metrics",
      "/api/engine/health",
    ]) {
      for (const method of ["GET", "POST"]) {
        const response = await app.fetch(apiRequest(path, { method, cookie, body: method === "POST" ? "{}" : undefined }));
        expect(response.status).toBe(404);
      }
    }
    expect(engine.requests.length).toBe(before);
  });

  test("a cross-site request is refused before the session and the token are looked at", async () => {
    const { app, engine } = testServer(metricsEngine(), { metricsToken: METRICS_TOKEN });
    const cookie = await signIn(app);
    const before = engine.requests.length;
    const response = await app.fetch(
      new Request("http://console.test/api/engine/metrics", { headers: { cookie, "sec-fetch-site": "cross-site", "x-vitral-console": "1" } }),
    );
    expect(response.status).toBe(403);
    expect(engine.requests.length).toBe(before);
  });

  test("the metrics call is an ordinary timed call", async () => {
    const hanging = metricsEngine();
    const { app } = testServer(
      {
        requests: hanging.requests,
        fetch: async (request: Request) => {
          if (new URL(request.url).pathname !== "/metrics") return hanging.fetch(request);
          return new Promise<Response>((_, reject) => request.signal.addEventListener("abort", () => reject(request.signal.reason)));
        },
      },
      { metricsToken: METRICS_TOKEN, engineTimeoutMs: 50 },
    );
    const cookie = await signIn(app);
    const response = await app.fetch(apiRequest("/api/engine/metrics", { cookie }));
    expect(response.status).toBe(502);
    expect(((await response.json()) as { error: { code: string } }).error.code).toBe("internal");
  });
});

describe("metrics route matching and config", () => {
  test("GET /metrics is the only metrics route, marked for the metrics credential", () => {
    expect(METRICS_ROUTES).toEqual([{ method: "GET", path: ["metrics"], credential: "metrics" }]);
    for (const route of METRICS_ROUTES) expect(OSS_ENGINE_ROUTES).toContain(route);
    // No other allowlisted route uses the metrics credential.
    expect(OSS_ENGINE_ROUTES.filter((route) => route.credential === "metrics")).toEqual([...METRICS_ROUTES]);
    expect(matchEngineRoute(OSS_ENGINE_ROUTES, "GET", "/metrics").kind).toBe("match");
    const post = matchEngineRoute(OSS_ENGINE_ROUTES, "POST", "/metrics");
    expect(post).toEqual({ kind: "method_not_allowed", allow: ["GET"] });
  });

  test("usableMetricsToken mirrors the engine's 16-character floor", () => {
    expect(MIN_METRICS_TOKEN_LENGTH).toBe(16);
    expect(usableMetricsToken(undefined)).toBeNull();
    expect(usableMetricsToken(null)).toBeNull();
    expect(usableMetricsToken("")).toBeNull();
    expect(usableMetricsToken("x".repeat(15))).toBeNull();
    expect(usableMetricsToken("x".repeat(16))).toBe("x".repeat(16));
    expect(usableMetricsToken(`${"x".repeat(16)}\n`)).toBeNull();
    expect(usableMetricsToken(METRICS_TOKEN)).toBe(METRICS_TOKEN);
  });

  test("readConsoleConfig reads VITRAL_METRICS_TOKEN; missing or short never stops startup and never prints the value", () => {
    const base = { CONSOLE_SESSION_SECRET: SESSION_SECRET, VITRAL_URL: ENGINE_URL };
    expect(readConsoleConfig({ ...base, VITRAL_METRICS_TOKEN: METRICS_TOKEN }).metricsToken).toBe(METRICS_TOKEN);
    const unset = readConsoleConfig(base);
    expect(unset.metricsToken).toBeNull();
    expect(unset.warnings.join("\n")).not.toContain("VITRAL_METRICS_TOKEN");
    expect(readConsoleConfig({ ...base, VITRAL_METRICS_TOKEN: "" }).metricsToken).toBeNull();
    const short = readConsoleConfig({ ...base, VITRAL_METRICS_TOKEN: "too-short-tok" });
    expect(short.metricsToken).toBeNull();
    expect(short.warnings.join("\n")).toContain("VITRAL_METRICS_TOKEN is set but unusable");
    expect(short.warnings.join("\n")).not.toContain("too-short-tok");
    const spaced = readConsoleConfig({ ...base, VITRAL_METRICS_TOKEN: "metrics token with a space 0123" });
    expect(spaced.metricsToken).toBeNull();
    expect(spaced.warnings.join("\n")).not.toContain("with a space");
  });
});
