// The proxy route handler against the fake engine: cookies, the refresh token never leaking,
// Origin and Sec-Fetch-Site, and what gets forwarded to the engine.
import { expect, test } from "bun:test";
import { PASSWORD, fakeAuthEngine, manualEnv, type FakeEngine } from "../test/fakes";
import { cookieJar, parseSetCookie } from "../test/cookies";
import { createVitralAuthServer, type VitralAuthServerOptions } from "./index";

const APP = "https://app.test";
const BASE = "/api/vitral-auth";
const ENGINE = "http://engine.test";
const REFRESH = "__Host-vitral-refresh";
const ACCESS = "__Host-vitral-access";

/** Every response in this file, for the final leak sweep. */
const seen: { engine: FakeEngine; texts: string[] }[] = [];

type CallInit = {
  method?: string;
  body?: unknown;
  /** null removes the header. */
  headers?: Record<string, string | null>;
  /** false: do not send the jar. A string: use it as the Cookie header. */
  cookie?: false | string;
  path?: string;
};

function setup(
  o: Partial<VitralAuthServerOptions> = {},
  extra: { wrap?: (f: typeof fetch) => typeof fetch; origin?: string } = {},
) {
  const env = manualEnv();
  const engine = fakeAuthEngine({ now: env.now, mfaEmails: ["mfa@x.test"] });
  const upstream = extra.wrap ? extra.wrap(engine.fetch) : engine.fetch;
  const server = createVitralAuthServer({
    engineUrl: ENGINE,
    audience: "fake",
    appOrigins: [APP],
    basePath: BASE,
    clientIp: () => "203.0.113.7",
    fetch: upstream,
    now: env.now,
    ...o,
  });
  const origin = extra.origin ?? APP;
  const jar = cookieJar();
  const texts: string[] = [];
  seen.push({ engine, texts });

  async function call(route: string, init: CallInit = {}) {
    const method = init.method ?? "POST";
    const headers = new Headers({ origin, "sec-fetch-site": "same-origin", "content-type": "application/json" });
    for (const [k, v] of Object.entries(init.headers ?? {})) {
      if (v === null) headers.delete(k);
      else headers.set(k, v);
    }
    const cookie = init.cookie === undefined ? jar.header() : init.cookie === false ? null : init.cookie;
    if (cookie) headers.set("cookie", cookie);
    const hasBody = method !== "GET" && method !== "HEAD";
    const body = !hasBody ? undefined : typeof init.body === "string" ? init.body : JSON.stringify(init.body ?? {});
    const url = `${origin}${init.path ?? BASE}${route}`;
    const req = new Request(url, { method, headers, body });
    const res = await (method === "GET" ? server.GET(req) : server.POST(req));
    const text = await res.clone().text();
    texts.push(text);
    const set = jar.apply(res);
    let json: Record<string, unknown> = {};
    try {
      json = JSON.parse(text) as Record<string, unknown>;
    } catch {
      json = {};
    }
    return { res, status: res.status, json, set, text };
  }

  async function signIn(email = "ana@x.test") {
    const r = await call("/auth/password/sign-in", { body: { email, password: PASSWORD } });
    expect(r.status).toBe(200);
    const sid = refreshParts().sid;
    return { ...r, sid };
  }

  function refreshParts() {
    const value = jar.get(REFRESH) ?? "";
    const [v, sid, rt] = value.split(".");
    return { v, sid, rt };
  }

  return { env, engine, server, jar, call, signIn, refreshParts };
}

const cleared = (set: ReturnType<typeof parseSetCookie>[]) =>
  set.filter((c) => c.attrs.get("max-age") === "0" && c.value === "").map((c) => c.name).sort();

// ── cookies ─────────────────────────────────────────────────────────────────

test("sign-in sets both __Host- cookies with the exact attributes; the refresh cookie is v1.<sid>.<rt>", async () => {
  const s = setup();
  const r = await s.signIn();
  expect(r.set.map((c) => c.name).sort()).toEqual([ACCESS, REFRESH]);
  for (const c of r.set) {
    expect([...c.attrs.keys()].sort()).toEqual(["httponly", "max-age", "path", "samesite", "secure"]);
    expect(c.attrs.get("path")).toBe("/");
    expect(c.attrs.get("samesite")).toBe("Lax");
    expect(c.attrs.has("domain")).toBe(false);
  }
  const refresh = r.set.find((c) => c.name === REFRESH)!;
  const access = r.set.find((c) => c.name === ACCESS)!;
  expect(refresh.attrs.get("max-age")).toBe("2592000");
  expect(access.attrs.get("max-age")).toBe("300");
  const { v, sid, rt } = s.refreshParts();
  expect(v).toBe("v1");
  expect(s.engine.issuedFor(sid)).toEqual([rt]);
  expect(refresh.value).toBe(`v1.${sid}.${rt}`);
  expect(access.value).toBe(r.json.accessToken as string);
  expect(r.json.expiresIn).toBe(300);
  expect("refreshToken" in r.json).toBe(false);
  expect(r.res.headers.get("cache-control")).toBe("no-store");
  expect(r.res.headers.get("x-content-type-options")).toBe("nosniff");
  expect(r.res.headers.get("content-type")).toBe("application/json; charset=utf-8");
});

test("MFA: the challenge passes without cookies; verify sets the cookies; step-up sets only the access cookie for the same session", async () => {
  const s = setup();
  const mfa = await s.call("/auth/password/sign-in", { body: { email: "mfa@x.test", password: PASSWORD } });
  expect(mfa.json).toEqual({ mfaRequired: true, id: "mfa-mfa@x.test", mfaToken: "mfa_token_1" });
  expect(mfa.set).toEqual([]);
  const done = await s.call("/auth/totp/verify", { body: { id: "mfa-mfa@x.test", mfaToken: "mfa_token_1", code: "123456" } });
  expect(done.status).toBe(200);
  expect(done.set.map((c) => c.name).sort()).toEqual([ACCESS, REFRESH]);

  s.env.advance(10_000);
  const bearer = s.jar.get(ACCESS)!;
  const up = await s.call("/auth/totp/verify", { body: { code: "123456" }, headers: { authorization: `Bearer ${bearer}` } });
  expect(up.status).toBe(200);
  expect(up.set.map((c) => c.name)).toEqual([ACCESS]);
  expect(s.jar.get(ACCESS)).toBe(up.json.accessToken as string);
  expect(up.json.expiresIn).toBe(300);

  // Step-up from another session (without its cookie): the cookies are left alone.
  const other = s.engine.signInBody("other@x.test");
  const foreign = await s.call("/auth/totp/verify", { body: { code: "123456" }, headers: { authorization: `Bearer ${other.accessToken}` } });
  expect(foreign.status).toBe(200);
  expect(foreign.set).toEqual([]);
});

test("a refresh token that does not fit in a cookie is a 502 and sets nothing", async () => {
  const s = setup({}, {
    wrap: (f) =>
      (async (input: RequestInfo | URL, init?: RequestInit) => {
        const res = await f(input, init);
        if (!String(input).endsWith("/auth/password/sign-in")) return res;
        const body = (await res.json()) as Record<string, unknown>;
        return new Response(JSON.stringify({ ...body, refreshToken: "has space" }), { status: 200 });
      }) as typeof fetch,
  });
  const r = await s.call("/auth/password/sign-in", { body: { email: "ana@x.test", password: PASSWORD } });
  expect(r.status).toBe(502);
  expect(r.json).toEqual({ error: "internal error" });
  expect(r.set).toEqual([]);
});

// ── refresh ─────────────────────────────────────────────────────────────────

test("refresh: sends the cookie's token (not the client's) and rewrites both cookies", async () => {
  const s = setup();
  const { sid } = await s.signIn();
  const before = s.refreshParts().rt;
  const r = await s.call("/auth/token/refresh", { body: { refreshToken: "rt_from_client" } });
  expect(r.status).toBe(200);
  expect(s.engine.stats.presented).toEqual([before]);
  expect(Object.keys(r.json).sort()).toEqual(["accessToken", "expiresIn"]);
  expect(r.set.map((c) => c.name).sort()).toEqual([ACCESS, REFRESH]);
  const after = s.refreshParts().rt;
  expect(after).not.toBe(before);
  expect(s.engine.issuedFor(sid)).toEqual([after]);
  expect(s.jar.get(ACCESS)).toBe(r.json.accessToken as string);
});

test("refresh with reuse: with more than half the lifetime it does not call the engine; with less it rotates; {} always rotates", async () => {
  const s = setup();
  const signed = await s.signIn();
  s.env.advance(100_000);
  const reused = await s.call("/auth/token/refresh", { body: { reuse: true } });
  expect(reused.status).toBe(200);
  expect(reused.json).toEqual({ accessToken: signed.json.accessToken, expiresIn: 200 });
  expect(reused.set).toEqual([]);
  expect(s.engine.stats.refreshCalls).toBe(0);

  const plain = await s.call("/auth/token/refresh", { body: {} });
  expect(plain.status).toBe(200);
  expect(s.engine.stats.refreshCalls).toBe(1);
  expect(plain.json.accessToken).not.toBe(signed.json.accessToken);

  s.env.advance(160_000);
  const rotated = await s.call("/auth/token/refresh", { body: { reuse: true } });
  expect(rotated.status).toBe(200);
  expect(s.engine.stats.refreshCalls).toBe(2);
  expect(rotated.set.length).toBe(2);
  expect(rotated.json.expiresIn).toBe(300);

  // reuse with another session's access token in the cookie: rotates.
  const other = s.engine.signInBody("other@x.test");
  const mixed = await s.call("/auth/token/refresh", {
    body: { reuse: true },
    cookie: `${REFRESH}=${s.jar.get(REFRESH)}; ${ACCESS}=${other.accessToken}`,
  });
  expect(mixed.status).toBe(200);
  expect(s.engine.stats.refreshCalls).toBe(3);
});

test("refresh: 401 NOT_LOGGED_IN, reuse, inactive session, invalid refresh, and a broken cookie all clear both cookies", async () => {
  for (const kind of ["notLoggedIn", "reuse", "inactive", "deleted", "malformed"] as const) {
    const s = setup();
    const { sid } = await s.signIn();
    let cookie: string | undefined;
    if (kind === "notLoggedIn") {
      s.engine.faults.push(() => new Response(JSON.stringify({ error: "NOT_LOGGED_IN" }), { status: 401 }));
    } else if (kind === "reuse") {
      cookie = s.jar.header()!;
      expect((await s.call("/auth/token/refresh")).status).toBe(200);
      s.env.advance(6000);
    } else if (kind === "inactive") {
      s.engine.setInactive(true);
    } else if (kind === "deleted") {
      s.engine.revoke(sid);
    } else {
      cookie = `${REFRESH}=garbage; ${ACCESS}=${s.jar.get(ACCESS)}`;
    }
    const calls = s.engine.stats.refreshCalls;
    const r = await s.call("/auth/token/refresh", cookie ? { cookie } : {});
    expect({ kind, status: r.status }).toEqual({ kind, status: 401 });
    expect(cleared(r.set)).toEqual([ACCESS, REFRESH]);
    for (const c of r.set) expect(c.attrs.has("secure") && c.attrs.has("httponly") && c.attrs.get("path") === "/").toBe(true);
    if (kind === "malformed") {
      expect(r.json).toEqual({ error: "NOT_LOGGED_IN" });
      expect(s.engine.stats.refreshCalls).toBe(calls);
    }
    if (kind === "reuse") expect(s.engine.stats.revocations).toBe(1);
    if (kind === "inactive") expect(r.json).toEqual({ error: "session inactive" });
    if (kind === "deleted") expect(r.json).toEqual({ error: "invalid refresh" });
    expect(s.jar.header()).toBeNull();
  }
});

test("refresh: 5xx, 409, 429 (with Retry-After), and a network failure leave the cookies alone; no cookie is a 401 without Set-Cookie", async () => {
  const s = setup();
  await s.signIn();
  const jar = s.jar.header();
  s.engine.faults.push(503);
  const a = await s.call("/auth/token/refresh");
  expect(a.status).toBe(503);
  expect(a.json).toEqual({ error: "internal error" });
  s.engine.faults.push(409);
  const b = await s.call("/auth/token/refresh");
  expect(b.status).toBe(409);
  expect(b.json).toEqual({ error: "too many outstanding refresh tokens" });
  s.engine.faults.push(
    () => new Response(JSON.stringify({ error: "too many attempts" }), { status: 429, headers: { "retry-after": "12" } }),
  );
  const c = await s.call("/auth/token/refresh");
  expect(c.status).toBe(429);
  expect(c.res.headers.get("retry-after")).toBe("12");
  s.engine.faults.push("network");
  const d = await s.call("/auth/token/refresh");
  expect(d.status).toBe(502);
  expect(d.json).toEqual({ error: "internal error" });
  for (const r of [a, b, c, d]) expect(r.set).toEqual([]);
  expect(s.jar.header()).toBe(jar);

  const none = await s.call("/auth/token/refresh", { cookie: false });
  expect(none.status).toBe(401);
  expect(none.json).toEqual({ error: "NOT_LOGGED_IN" });
  expect(none.res.headers.getSetCookie()).toEqual([]);
});

test("refresh: an engine that does not answer in time is a 502 (refreshTimeoutMs) and the cookies stay", async () => {
  const s = setup(
    { refreshTimeoutMs: 50 },
    {
      wrap: (f) =>
        (async (input: RequestInfo | URL, init?: RequestInit) => {
          if (String(input).endsWith("/auth/token/refresh")) {
            return new Promise<Response>((_, reject) => {
              init?.signal?.addEventListener("abort", () => reject(new DOMException("aborted", "AbortError")));
            });
          }
          return f(input, init);
        }) as typeof fetch,
    },
  );
  await s.signIn();
  const started = Date.now();
  const r = await s.call("/auth/token/refresh");
  expect(r.status).toBe(502);
  expect(Date.now() - started).toBeLessThan(1000);
  expect(r.set).toEqual([]);
});

// ── sign-out ────────────────────────────────────────────────────────────────

test("sign-out with a bearer for the cookie's session: the engine revokes it and the cookies are cleared", async () => {
  const s = setup();
  const { sid } = await s.signIn();
  const r = await s.call("/auth/sign-out", { headers: { authorization: `Bearer ${s.jar.get(ACCESS)}` } });
  expect(r.status).toBe(200);
  expect(r.json).toEqual({ ok: true });
  expect(s.engine.isRevoked(sid)).toBe(true);
  expect(cleared(r.set)).toEqual([ACCESS, REFRESH]);
  expect(s.jar.header()).toBeNull();
});

test("sign-out with a bearer for another session: revokes it and leaves the cookies alone (cleanup after a new sign-in)", async () => {
  const s = setup();
  const { sid } = await s.signIn();
  const other = s.engine.signInBody("ana@x.test");
  const r = await s.call("/auth/sign-out", { headers: { authorization: `Bearer ${other.accessToken}` } });
  expect(r.status).toBe(200);
  expect(s.engine.isRevoked(other.sid)).toBe(true);
  expect(s.engine.isRevoked(sid)).toBe(false);
  expect(r.set).toEqual([]);
  expect(s.refreshParts().sid).toBe(sid);
});

test("sign-out without a bearer: uses the cookie's access token, or rotates and closes; with nothing at all it answers ok and clears", async () => {
  const s = setup();
  const first = await s.signIn();
  const r = await s.call("/auth/sign-out");
  expect(r.status).toBe(200);
  expect(s.engine.stats.signOutTokens.at(-1)).toBe(first.json.accessToken as string);
  expect(s.engine.stats.refreshCalls).toBe(0);
  expect(s.engine.isRevoked(first.sid)).toBe(true);
  expect(s.jar.header()).toBeNull();

  const second = await s.signIn("bea@x.test");
  s.env.advance(295_000); // the access token has 5 s left
  const rotated = await s.call("/auth/sign-out");
  expect(rotated.status).toBe(200);
  expect(s.engine.stats.refreshCalls).toBe(1);
  expect(s.engine.isRevoked(second.sid)).toBe(true);
  expect(cleared(rotated.set)).toEqual([ACCESS, REFRESH]);

  const empty = await s.call("/auth/sign-out", { cookie: false });
  expect(empty.status).toBe(200);
  expect(empty.json).toEqual({ ok: true });
  expect(cleared(empty.set)).toEqual([ACCESS, REFRESH]);
});

test("sign-out with the engine returning 500: still clears the cookies and answers 502", async () => {
  const s = setup({}, {
    wrap: (f) =>
      (async (input: RequestInfo | URL, init?: RequestInit) => {
        if (String(input).endsWith("/auth/sign-out")) return new Response("boom", { status: 500 });
        return f(input, init);
      }) as typeof fetch,
  });
  const { sid } = await s.signIn();
  const r = await s.call("/auth/sign-out");
  expect(r.status).toBe(502);
  expect(r.json).toEqual({ error: "internal error" });
  expect(cleared(r.set)).toEqual([ACCESS, REFRESH]);
  expect(s.engine.isRevoked(sid)).toBe(false);
});

test("a new sign-in over another session's cookie closes the previous session in the engine", async () => {
  const s = setup();
  const a = await s.signIn();
  const b = await s.signIn();
  expect(b.sid).not.toBe(a.sid);
  expect(s.engine.isRevoked(a.sid)).toBe(true);
  expect(s.engine.isRevoked(b.sid)).toBe(false);
  expect(s.engine.stats.signOutTokens).toEqual([a.json.accessToken as string]);
});

test("sessions/revoke of the cookie's session clears the cookies; another session does not", async () => {
  const s = setup();
  const { sid } = await s.signIn();
  const other = s.engine.signInBody("ana@x.test");
  const bearer = { authorization: `Bearer ${s.jar.get(ACCESS)}` };
  const a = await s.call("/auth/sessions/revoke", { body: { sessionId: other.sid }, headers: bearer });
  expect(a.status).toBe(200);
  expect(a.set).toEqual([]);
  const b = await s.call("/auth/sessions/revoke", { body: { sessionId: sid }, headers: bearer });
  expect(b.status).toBe(200);
  expect(cleared(b.set)).toEqual([ACCESS, REFRESH]);
});

test("sessions/revoke-others closes the rest, keeps the cookies, and has the same gates as any POST", async () => {
  const s = setup();
  const { sid } = await s.signIn();
  const other = s.engine.signInBody("ana@x.test");
  const bearer = { authorization: `Bearer ${s.jar.get(ACCESS)}` };
  const route = "/auth/sessions/revoke-others";
  expect((await s.call(route, { headers: { ...bearer, origin: "https://evil.test" } })).status).toBe(403);
  expect((await s.call(route, { headers: { ...bearer, origin: null } })).status).toBe(403);
  expect((await s.call(route, { headers: { ...bearer, "sec-fetch-site": "cross-site" } })).status).toBe(403);
  expect((await s.call(route, { method: "DELETE", headers: bearer })).status).toBe(405);
  // The cookies alone are not a credential for it.
  expect((await s.call(route)).status).toBe(401);
  expect(s.engine.isRevoked(other.sid)).toBe(false);

  const done = await s.call(route, { headers: bearer });
  expect(done.status).toBe(200);
  expect(done.json).toEqual({ ok: true, revoked: 1 });
  expect(done.set).toEqual([]);
  expect(s.engine.isRevoked(other.sid)).toBe(true);
  expect(s.engine.isRevoked(sid)).toBe(false);
  expect((await s.call("/auth/token/refresh")).status).toBe(200);
});

// ── Origin and other rejections ─────────────────────────────────────────────

test("POST without Origin, with null, from another site, scheme, or port, or with Sec-Fetch-Site not same-origin: 403", async () => {
  const s = setup();
  await s.signIn();
  const bad: Record<string, string | null>[] = [
    { origin: null },
    { origin: "null" },
    { origin: "https://evil.test" },
    { origin: "http://app.test" },
    { origin: "https://app.test:8443" },
    { origin: "https://app.test.evil.test" },
    { "sec-fetch-site": "cross-site" },
    { "sec-fetch-site": "same-site" },
    { "sec-fetch-site": "none" },
  ];
  const before = s.engine.stats.requests.length;
  for (const headers of bad) {
    for (const route of ["/auth/token/refresh", "/auth/sign-out", "/auth/password/sign-in"]) {
      const r = await s.call(route, { headers, body: { email: "ana@x.test", password: PASSWORD } });
      expect({ headers, route, status: r.status, json: r.json }).toEqual({
        headers,
        route,
        status: 403,
        json: { error: "origin not allowed" },
      });
      expect(r.set).toEqual([]);
      expect([...r.res.headers.keys()].some((k) => k.startsWith("access-control-"))).toBe(false);
    }
  }
  expect(s.engine.stats.requests.length).toBe(before);
  // Without Sec-Fetch-Site (old browser) it passes.
  expect((await s.call("/auth/token/refresh", { headers: { "sec-fetch-site": null } })).status).toBe(200);
});

test("content type, size and body shape", async () => {
  const s = setup();
  for (const type of ["application/x-www-form-urlencoded", "text/plain", "multipart/form-data; boundary=x"]) {
    const r = await s.call("/auth/password/sign-in", { headers: { "content-type": type }, body: "email=a" });
    expect({ type, status: r.status, json: r.json }).toEqual({ type, status: 415, json: { error: "invalid json" } });
  }
  expect((await s.call("/auth/token/refresh", { headers: { "content-type": "application/json; charset=utf-8" } })).status).toBe(401);
  const big = await s.call("/auth/password/sign-in", { body: { email: "a@x.test", password: "x".repeat(17_000) } });
  expect(big.status).toBe(413);
  expect(big.json).toEqual({ error: "the body exceeds the limit" });

  // Without content-length: the cap is applied while reading the stream.
  const chunk = new TextEncoder().encode(`{"x":"${"y".repeat(20_000)}"}`);
  const streamed = await s.server.POST(
    new Request(`${APP}${BASE}/auth/password/sign-in`, {
      method: "POST",
      headers: { origin: APP, "content-type": "application/json" },
      body: new ReadableStream({
        start(c) {
          c.enqueue(chunk);
          c.close();
        },
      }),
      // @ts-expect-error duplex comes from undici/Bun
      duplex: "half",
    }),
  );
  expect(streamed.status).toBe(413);

  for (const body of ["[1]", "null", '"x"', "42", "not json", ""]) {
    const r = await s.call("/auth/password/sign-in", { body });
    expect({ body, status: r.status, json: r.json }).toEqual({ body, status: 400, json: { error: "invalid json" } });
  }
  expect(s.engine.stats.requests).toEqual([]);
});

test("methods and routes: 405 without CORS, 404 outside the list, and GET /auth/sessions requires a bearer", async () => {
  const s = setup();
  for (const method of ["GET", "OPTIONS", "PUT", "DELETE"]) {
    const r = await s.call("/auth/token/refresh", { method });
    expect({ method, status: r.status, json: r.json }).toEqual({ method, status: 405, json: { error: "method not allowed" } });
    expect([...r.res.headers.keys()].some((k) => k.startsWith("access-control-"))).toBe(false);
  }
  const head = await s.server.GET(new Request(`${APP}${BASE}/auth/token/refresh`, { method: "HEAD" }));
  expect(head.status).toBe(405);
  expect((await s.call("/auth/sessions", { method: "POST" })).status).toBe(405);
  for (const path of [
    `${BASE}/auth/nothing`,
    `${BASE}/auth/.well-known/jwks.json`,
    `${BASE}/auth/token%2Frefresh`,
    `${BASE}/auth/token%2frefresh`,
    `${BASE}/auth%5Ctoken/refresh`,
    `${BASE}/../auth/token/refresh`,
    `${BASE}//auth/token/refresh`,
    `/api/other/auth/token/refresh`,
    `/api/vitral-authx/auth/token/refresh`,
    `/auth/token/refresh`,
    BASE,
  ]) {
    const r = await s.call("", { path });
    expect({ path, status: r.status, json: r.json }).toEqual({ path, status: 404, json: { error: "route not found" } });
  }
  // A trailing slash is tolerated.
  expect((await s.call("/auth/token/refresh/")).status).toBe(401);
  expect(s.engine.stats.requests).toEqual([]);

  const noBearer = await s.call("/auth/sessions", { method: "GET" });
  expect(noBearer.status).toBe(401);
  expect(noBearer.json).toEqual({ error: "token is required" });
  await s.signIn();
  const listed = await s.call("/auth/sessions", { method: "GET", headers: { authorization: `Bearer ${s.jar.get(ACCESS)}` } });
  expect(listed.status).toBe(200);
  expect((listed.json.sessions as unknown[]).length).toBe(1);
  const evil = await s.call("/auth/sessions", {
    method: "GET",
    headers: { authorization: `Bearer ${s.jar.get(ACCESS)}`, origin: "https://evil.test" },
  });
  expect(evil.status).toBe(403);
  const site = await s.call("/auth/sessions", {
    method: "GET",
    headers: { authorization: `Bearer ${s.jar.get(ACCESS)}`, "sec-fetch-site": "cross-site" },
  });
  expect(site.status).toBe(403);
});

test("GET /auth/account: same rules as /auth/sessions, and the summary passes through unchanged", async () => {
  const s = setup();
  const route = "/auth/account";
  const noBearer = await s.call(route, { method: "GET" });
  expect({ status: noBearer.status, json: noBearer.json }).toEqual({ status: 401, json: { error: "token is required" } });
  expect((await s.call(route)).status).toBe(405);
  expect(s.engine.stats.requests).toEqual([]);

  await s.signIn();
  const bearer = { authorization: `Bearer ${s.jar.get(ACCESS)}` };
  for (const headers of [{ origin: "https://evil.test" }, { "sec-fetch-site": "cross-site" }]) {
    const r = await s.call(route, { method: "GET", headers: { ...bearer, ...headers } });
    expect({ headers, status: r.status }).toEqual({ headers, status: 403 });
  }
  expect(s.engine.stats.requests).not.toContain("GET /auth/account");

  const got = await s.call(route, { method: "GET", headers: bearer });
  expect(got.status).toBe(200);
  // Exactly what the engine answers: no `expiresIn` added, no cookie set.
  expect(got.json).toEqual({
    userId: "u-ana@x.test",
    email: "ana@x.test",
    emailVerified: true,
    hasPassword: true,
    totpEnabled: false,
    passkeyCount: 0,
    providers: [],
  });
  expect(got.set).toEqual([]);

  s.engine.revoke(s.engine.sessionOf(s.jar.get(ACCESS)!));
  const revoked = await s.call(route, { method: "GET", headers: bearer });
  expect({ status: revoked.status, json: revoked.json }).toEqual({ status: 401, json: { error: "NOT_LOGGED_IN" } });
});

// ── forwarding ──────────────────────────────────────────────────────────────

test("cookie, origin, referer, and the browser's IP headers never reach the engine; user-agent does", async () => {
  const s = setup();
  await s.call("/auth/password/sign-in", {
    body: { email: "ana@x.test", password: PASSWORD },
    headers: {
      referer: `${APP}/login`,
      "user-agent": "Browser/1.0",
      "x-forwarded-for": "198.51.100.1",
      "x-vitral-client-ip": "198.51.100.2",
      "x-real-ip": "198.51.100.3",
      "accept-language": "es",
    },
  });
  await s.call("/auth/token/refresh", { headers: { "x-vitral-client-ip": "198.51.100.2", "user-agent": "Browser/1.0" } });
  await s.call("/auth/sessions", {
    method: "GET",
    headers: { authorization: `Bearer ${s.jar.get(ACCESS)}`, "user-agent": "Browser/1.0" },
  });
  expect(s.engine.stats.headers.length).toBe(3);
  for (const req of s.engine.stats.headers) {
    const names = req.headers.map(([k]) => k);
    for (const banned of ["cookie", "origin", "referer", "x-forwarded-for", "x-real-ip", "sec-fetch-site", "accept-language"]) {
      expect({ path: req.path, banned, has: names.includes(banned) }).toEqual({ path: req.path, banned, has: false });
    }
    const ip = req.headers.filter(([k]) => k === "x-vitral-client-ip").map(([, v]) => v);
    expect(ip).toEqual(["203.0.113.7"]);
    expect(req.headers.filter(([k]) => k === "user-agent").map(([, v]) => v)).toEqual(["Browser/1.0"]);
    expect(names.every((k) => ["accept", "content-type", "authorization", "user-agent", "x-vitral-client-ip"].includes(k))).toBe(true);
  }
  // The refresh token goes only in the body, never in a header.
  const refreshReq = s.engine.stats.bodies.find((b) => b.path === "/auth/token/refresh")!;
  expect(Object.keys(refreshReq.body as object)).toEqual(["refreshToken"]);
});

test("sign-up and recovery bodies reach the engine as they came, with and without botToken; its error comes back", async () => {
  const answers = [
    Response.json({ message: "check your email", id: "c1", browserSecret: "bs" }),
    Response.json({ error: "bot check failed" }, { status: 403 }),
  ];
  const sent: { path: string; body: string }[] = [];
  const s = setup({
    fetch: (async (input: RequestInfo | URL, init?: RequestInit) => {
      const req = new Request(input, init);
      sent.push({ path: new URL(req.url).pathname, body: await req.text() });
      return answers[(sent.length - 1) % 2].clone();
    }) as typeof fetch,
  });
  for (const [route, fields] of [
    ["/auth/password/sign-up", { email: "ana@x.test", password: PASSWORD }],
    ["/auth/password/recovery", { email: "ana@x.test" }],
  ] as const) {
    sent.length = 0;
    const plain = await s.call(route, { body: fields });
    expect([plain.status, plain.json.id]).toEqual([200, "c1"]);
    const withToken = await s.call(route, { body: { ...fields, botToken: "tok-1" } });
    expect([withToken.status, withToken.json]).toEqual([403, { error: "bot check failed" }]);
    expect(sent.map((r) => [r.path, JSON.parse(r.body)])).toEqual([
      [route, fields],
      [route, { ...fields, botToken: "tok-1" }],
    ]);
  }
});

test("user-agent: only printable ASCII, at most 512 characters, and no header when nothing is left", async () => {
  const cases: [string | null, string | null][] = [
    ["Mozilla/5.0 (X11; Linux x86_64) Firefox/132.0", "Mozilla/5.0 (X11; Linux x86_64) Firefox/132.0"],
    ["Fire\tfox/1\x01\x7f\x1b[31m", "Firefox/1[31m"],
    ["Firefox/1 \xe9\xff", "Firefox/1"],
    ["x".repeat(5000), "x".repeat(512)],
    [`${"x".repeat(511)} y`, "x".repeat(511)],
    ["\xe9", null],
    ["", null],
    [null, null],
  ];
  for (const [sent, expected] of cases) {
    const s = setup();
    await s.call("/auth/password/sign-in", { body: { email: "ana@x.test", password: PASSWORD }, headers: { "user-agent": sent } });
    const got = s.engine.stats.headers[0].headers.filter(([k]) => k === "user-agent").map(([, v]) => v);
    expect(got).toEqual(expected === null ? [] : [expected]);
  }
});

test("signing out the previous session after a new sign-in also carries the user-agent", async () => {
  const s = setup();
  await s.signIn();
  await s.call("/auth/password/sign-in", {
    body: { email: "beto@x.test", password: PASSWORD },
    headers: { "user-agent": "Browser/1.0" },
  });
  const out = s.engine.stats.headers.find((r) => r.path === "/auth/sign-out")!;
  expect(out.headers.filter(([k]) => k === "user-agent")).toEqual([["user-agent", "Browser/1.0"]]);
});

test("clientIp: IPv6 passes; garbage, a function that throws, or none send no header", async () => {
  const cases: [VitralAuthServerOptions["clientIp"], string | null][] = [
    [() => "2001:db8::1", "2001:db8::1"],
    [() => "203.0.113.7, 10.0.0.1", null],
    [() => "999.1.1.1", null],
    [() => "01.2.3.4", null],
    [() => "fe80::1%eth0", null],
    [() => "localhost", null],
    [() => "", null],
    [() => null, null],
    [
      () => {
        throw new Error("no ip");
      },
      null,
    ],
    ["none", null],
  ];
  for (const [clientIp, expected] of cases) {
    const s = setup({ clientIp });
    await s.call("/auth/password/sign-in", { body: { email: "ana@x.test", password: PASSWORD } });
    const ip = s.engine.stats.headers[0].headers.filter(([k]) => k === "x-vitral-client-ip").map(([, v]) => v);
    expect(ip).toEqual(expected === null ? [] : [expected]);
  }
  const custom = setup({ clientIpHeader: "X-My-Ip" });
  await custom.call("/auth/password/sign-in", { body: { email: "ana@x.test", password: PASSWORD } });
  expect(custom.engine.stats.headers[0].headers.filter(([k]) => k === "x-my-ip").map(([, v]) => v)).toEqual(["203.0.113.7"]);
});

test("construction: secure:false requires localhost; names without __Host- and without Secure", async () => {
  const base = { engineUrl: ENGINE, audience: "fake", basePath: BASE, clientIp: "none" as const };
  expect(() => createVitralAuthServer({ ...base, appOrigins: ["https://app.test"], secure: false })).toThrow();
  expect(() => createVitralAuthServer({ ...base, appOrigins: ["http://app.test"], secure: false })).toThrow();
  expect(() => createVitralAuthServer({ ...base, appOrigins: ["http://localhost:3000", "https://app.test"], secure: false })).toThrow();
  expect(() => createVitralAuthServer({ ...base, appOrigins: ["https://app.test/path"] })).toThrow();
  expect(() => createVitralAuthServer({ ...base, appOrigins: [APP], basePath: "/api/" })).toThrow();
  expect(() => createVitralAuthServer({ ...base, appOrigins: [APP], basePath: "api" })).toThrow();
  expect(() => createVitralAuthServer({ ...base, appOrigins: [APP], clientIp: undefined as unknown as "none" })).toThrow();
  expect(() => createVitralAuthServer({ ...base, appOrigins: [APP], engineUrl: "ftp://x" })).toThrow();
  // engineUrl is the origin only: a path is not silently dropped.
  for (const bad of ["http://engine.test/vitral", "http://engine.test/?x=1", "http://u:p@engine.test"]) {
    expect(() => createVitralAuthServer({ ...base, appOrigins: [APP], engineUrl: bad })).toThrow(/engineUrl/);
  }
  expect(() => createVitralAuthServer({ ...base, appOrigins: [APP], engineUrl: "http://engine.test/" })).not.toThrow();
  // clientIpHeader cannot override a header the proxy already sends to the engine.
  for (const bad of ["Authorization", "content-type", "content-length", "host", "cookie", "accept", "origin", "User-Agent"]) {
    expect(() => createVitralAuthServer({ ...base, appOrigins: [APP], clientIpHeader: bad })).toThrow(/clientIpHeader/);
  }
  for (const ok of ["http://127.0.0.1:3000", "http://[::1]:3000"]) {
    expect(createVitralAuthServer({ ...base, appOrigins: [ok], secure: false }).cookieNames).toEqual({
      refresh: "vitral-refresh",
      access: "vitral-access",
    });
  }
  // Origins are normalized.
  const norm = setup({ appOrigins: ["HTTPS://APP.TEST:443/"] });
  expect((await norm.call("/auth/token/refresh")).status).toBe(401);

  const dev = setup({ appOrigins: ["http://localhost:3000"], secure: false }, { origin: "http://localhost:3000" });
  expect(dev.server.cookieNames).toEqual({ refresh: "vitral-refresh", access: "vitral-access" });
  const r = await dev.signIn();
  expect(r.set.map((c) => c.name).sort()).toEqual(["vitral-access", "vitral-refresh"]);
  for (const c of r.set) {
    expect(c.attrs.has("secure")).toBe(false);
    expect(c.attrs.has("httponly")).toBe(true);
  }
  expect(setup().server.cookieNames).toEqual({ refresh: REFRESH, access: ACCESS });
});

// ── final sweep ─────────────────────────────────────────────────────────────

function hasKeyDeep(value: unknown, key: string): boolean {
  if (!value || typeof value !== "object") return false;
  if (Array.isArray(value)) return value.some((v) => hasKeyDeep(v, key));
  return Object.entries(value).some(([k, v]) => k === key || hasKeyDeep(v, key));
}

// Goes last: tests in a file run in order.
test("no leaks: no response in this file carries refreshToken or an issued refresh", () => {
  let scanned = 0;
  for (const { engine, texts } of seen) {
    const secrets = new Set([...engine.stats.issuedRefresh, ...engine.stats.presented].filter((t) => t.length > 0));
    for (const text of texts) {
      scanned += 1;
      let parsed: unknown = null;
      try {
        parsed = JSON.parse(text);
      } catch {
        parsed = null;
      }
      expect(hasKeyDeep(parsed, "refreshToken")).toBe(false);
      for (const secret of secrets) expect(text.includes(secret)).toBe(false);
    }
  }
  expect(scanned).toBeGreaterThan(50);
  expect(seen.reduce((n, s) => n + s.engine.stats.issuedRefresh.length, 0)).toBeGreaterThan(20);
});
