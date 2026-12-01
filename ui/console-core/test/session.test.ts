import { describe, expect, test } from "bun:test";
import { createSessionStore, parseNetwork, SECURE_SESSION_COOKIE, SESSION_COOKIE } from "../src/server";
import {
  ADMIN_TOKEN,
  apiRequest,
  cookiePair,
  ENGINE_URL,
  engineJson,
  mockEngine,
  SESSION_SECRET,
  signIn,
  testServer,
} from "./helpers";

function login(token: string, headers?: Record<string, string>) {
  return apiRequest("/api/session", { method: "POST", body: JSON.stringify({ token }), headers });
}

function fail(): never {
  throw new Error("bad network");
}

function base64(text: string): string {
  return Buffer.from(text).toString("base64");
}

describe("sign-in", () => {
  test("a valid token sets a sealed HttpOnly, SameSite=Strict session cookie", async () => {
    const { app, engine } = testServer();
    const response = await app.fetch(login(ADMIN_TOKEN));
    expect(response.status).toBe(200);

    const setCookie = response.headers.get("set-cookie") ?? "";
    expect(setCookie.startsWith(`${SECURE_SESSION_COOKIE}=v1.`)).toBe(true);
    expect(setCookie).toContain("HttpOnly");
    expect(setCookie).toContain("SameSite=Strict");
    expect(setCookie).toContain("Path=/");
    expect(setCookie).toContain("Secure");
    expect(setCookie).not.toContain("Domain");

    const body = await response.text();
    for (const text of [body, setCookie]) {
      expect(text).not.toContain(ADMIN_TOKEN);
      expect(text).not.toContain(base64(ADMIN_TOKEN));
      expect(text).not.toContain(base64(ADMIN_TOKEN).replaceAll("=", ""));
    }
    expect(JSON.parse(body)).toEqual({ authenticated: true, expiresAt: expect.any(String) });

    // The token was checked against the engine from the server.
    expect(engine.requests).toHaveLength(1);
    expect(engine.requests[0]?.url).toBe(`${ENGINE_URL}/admin/data/tables`);
    expect(engine.requests[0]?.headers.authorization).toBe(`Bearer ${ADMIN_TOKEN}`);
  });

  test("without Secure (plain-HTTP development) the cookie drops the __Host- prefix", async () => {
    const { app } = testServer(mockEngine(), { secureCookies: false });
    const response = await app.fetch(login(ADMIN_TOKEN));
    const setCookie = response.headers.get("set-cookie") ?? "";
    expect(setCookie.startsWith(`${SESSION_COOKIE}=`)).toBe(true);
    expect(setCookie).not.toContain("Secure");
    expect(setCookie).toContain("HttpOnly");
  });

  test("a token the engine rejects (401) gets no cookie", async () => {
    const { app } = testServer();
    const response = await app.fetch(login("wrong-token-0123456789"));
    expect(response.status).toBe(401);
    expect(response.headers.get("set-cookie")).toBeNull();
    expect(await response.json()).toEqual({ error: { code: "invalid_token", message: expect.any(String) } });
  });

  test("a short or malformed token never reaches the engine", async () => {
    const { app, engine } = testServer();
    for (const token of ["short", "", "has space in the middle!!", "ünïcode-ünïcode-ünïcode"]) {
      const response = await app.fetch(login(token));
      expect(response.status).toBe(400);
      expect(response.headers.get("set-cookie")).toBeNull();
    }
    const notJson = await app.fetch(apiRequest("/api/session", { method: "POST", body: "token=x" }));
    expect(notJson.status).toBe(400);
    expect(engine.requests).toHaveLength(0);
  });

  test("API and data-browser keys are refused before the engine is asked", async () => {
    const { app, engine } = testServer();
    for (const token of ["vtk_0123456789abcdef0123", "vak_0123456789abcdef0123"]) {
      const response = await app.fetch(login(token));
      expect(response.status).toBe(400);
      expect((await response.json()).error.code).toBe("wrong_credential");
    }
    expect(engine.requests).toHaveLength(0);
  });

  test("engine without an admin token (404) and an unreachable engine are 502", async () => {
    const disabled = testServer(mockEngine(() => new Response("Not Found", { status: 404 })));
    const a = await disabled.app.fetch(login(ADMIN_TOKEN));
    expect(a.status).toBe(502);
    expect((await a.json()).error.code).toBe("admin_disabled");

    const down = testServer(
      mockEngine(() => {
        throw new TypeError("connection refused");
      }),
    );
    const b = await down.app.fetch(login(ADMIN_TOKEN));
    expect(b.status).toBe(502);
    expect((await b.json()).error.code).toBe("engine_unreachable");
    expect(b.headers.get("set-cookie")).toBeNull();
  });

  test("a request without the console header, or a cross-site fetch, is refused", async () => {
    const { app, engine } = testServer();
    const noHeader = new Request("http://console.test/api/session", {
      method: "POST",
      body: JSON.stringify({ token: ADMIN_TOKEN }),
    });
    expect((await app.fetch(noHeader)).status).toBe(403);
    const crossSite = login(ADMIN_TOKEN, { "sec-fetch-site": "cross-site" });
    expect((await app.fetch(crossSite)).status).toBe(403);
    expect(engine.requests).toHaveLength(0);
  });

  test("repeated failures from one address are rate limited", async () => {
    const { app, engine } = testServer(mockEngine(), { loginAttempts: { max: 3, windowMs: 60_000 } });
    for (let i = 0; i < 3; i += 1) {
      const response = await app.fetch(login("wrong-token-0123456789"), { clientAddress: "198.51.100.7" });
      expect(response.status).toBe(401);
    }
    const limited = await app.fetch(login(ADMIN_TOKEN), { clientAddress: "198.51.100.7" });
    expect(limited.status).toBe(429);
    expect(Number(limited.headers.get("retry-after"))).toBeGreaterThan(0);
    expect(engine.requests).toHaveLength(3);
    // Another address is not affected.
    expect((await app.fetch(login(ADMIN_TOKEN), { clientAddress: "198.51.100.8" })).status).toBe(200);
  });
});

describe("sign-in limiter behind a proxy", () => {
  const limits = { loginAttempts: { max: 2, windowMs: 60_000 } };
  const wrong = (forwardedFor: string) => login("wrong-token-0123456789", { "x-forwarded-for": forwardedFor });

  test("without trusted proxies, a spoofed X-Forwarded-For does not change the bucket", async () => {
    const { app } = testServer(mockEngine(), limits);
    const peer = { clientAddress: "203.0.113.7" };
    expect((await app.fetch(wrong("198.51.100.1"), peer)).status).toBe(401);
    expect((await app.fetch(wrong("198.51.100.2"), peer)).status).toBe(401);
    // A third forged client address from the same peer is still the same bucket.
    const limited = await app.fetch(login(ADMIN_TOKEN, { "x-forwarded-for": "198.51.100.3" }), peer);
    expect(limited.status).toBe(429);
  });

  test("an untrusted peer cannot pick its bucket even when proxies are configured", async () => {
    const { app } = testServer(mockEngine(), {
      ...limits,
      trustedProxies: { networks: [parseNetwork("10.0.0.0/8") ?? fail()], header: "x-forwarded-for" },
    });
    const peer = { clientAddress: "203.0.113.7" };
    await app.fetch(wrong("198.51.100.1"), peer);
    await app.fetch(wrong("198.51.100.2"), peer);
    expect((await app.fetch(login(ADMIN_TOKEN, { "x-forwarded-for": "198.51.100.3" }), peer)).status).toBe(429);
  });

  test("a trusted proxy names the client: one client is limited, another behind the same proxy is not", async () => {
    const { app } = testServer(mockEngine(), {
      ...limits,
      trustedProxies: { networks: [parseNetwork("10.0.0.0/8") ?? fail()], header: "x-forwarded-for" },
    });
    const proxy = { clientAddress: "::ffff:10.0.0.2" };
    // The client prepends a forged hop; the proxy appends the real one on the right.
    expect((await app.fetch(wrong("6.6.6.6, 198.51.100.1"), proxy)).status).toBe(401);
    expect((await app.fetch(wrong("7.7.7.7, 198.51.100.1"), proxy)).status).toBe(401);
    expect((await app.fetch(login(ADMIN_TOKEN, { "x-forwarded-for": "198.51.100.1" }), proxy)).status).toBe(429);
    expect((await app.fetch(login(ADMIN_TOKEN, { "x-forwarded-for": "198.51.100.2" }), proxy)).status).toBe(200);
  });
});

describe("session lifecycle", () => {
  test("GET /api/session reflects the cookie", async () => {
    const { app } = testServer();
    expect((await app.fetch(apiRequest("/api/session"))).status).toBe(401);
    const cookie = await signIn(app);
    const response = await app.fetch(apiRequest("/api/session", { cookie }));
    expect(response.status).toBe(200);
    const text = await response.text();
    expect(text).not.toContain(ADMIN_TOKEN);
    expect(JSON.parse(text).authenticated).toBe(true);
  });

  test("sign-out clears the cookie and the old cookie stops working", async () => {
    const { app } = testServer();
    const cookie = await signIn(app);
    const out = await app.fetch(apiRequest("/api/session", { method: "DELETE", cookie }));
    expect(out.status).toBe(200);
    const cleared = out.headers.get("set-cookie") ?? "";
    expect(cleared).toContain("Max-Age=0");
    expect(cookiePair(out)).toBe(`${SECURE_SESSION_COOKIE}=`);
    expect((await app.fetch(apiRequest("/api/session", { cookie }))).status).toBe(401);
  });

  test("a session expires", async () => {
    let now = Date.UTC(2026, 11, 1);
    const { app } = testServer(mockEngine(), { now: () => now, sessionTtlSeconds: 3600 });
    const cookie = await signIn(app);
    now += 3599_000;
    expect((await app.fetch(apiRequest("/api/session", { cookie }))).status).toBe(200);
    now += 2_000;
    expect((await app.fetch(apiRequest("/api/session", { cookie }))).status).toBe(401);
  });

  test("a tampered cookie, or one sealed with another secret, is not a session", async () => {
    const { app } = testServer();
    const cookie = await signIn(app);
    const [name, value = ""] = cookie.split("=");
    // Change one character in the middle of the sealed value to a different one. (The earlier version
    // chose the new character by looking at the last character but replaced the one before it, so now
    // and then it wrote back the same character and the cookie stayed valid.)
    const at = Math.floor(value.length / 2);
    const flipped = value.slice(0, at) + (value[at] === "A" ? "B" : "A") + value.slice(at + 1);
    expect((await app.fetch(apiRequest("/api/session", { cookie: `${name}=${flipped}` }))).status).toBe(401);
    expect((await app.fetch(apiRequest("/api/session", { cookie: `${name}=v1.e30.e30` }))).status).toBe(401);

    const other = testServer(mockEngine(), { sessionSecret: `${SESSION_SECRET}-rotated` });
    expect((await other.app.fetch(apiRequest("/api/session", { cookie }))).status).toBe(401);
  });

  test("the session store refuses a short secret", () => {
    expect(() => createSessionStore({ secret: "too-short", ttlSeconds: 60, secure: true })).toThrow();
  });

  test("an engine 401 during login does not leak the engine's message", async () => {
    const { app } = testServer(mockEngine(() => engineJson(401, { error: { code: "unauthorized", message: "invalid key" } })));
    const response = await app.fetch(login(ADMIN_TOKEN));
    expect(await response.text()).not.toContain("invalid key");
  });
});
