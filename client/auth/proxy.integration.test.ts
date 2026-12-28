// Against the real engine, through the in-process proxy: sign-up and verification, cookies, getSession
// against the real JWKS, rotations, the grace period, multiple tabs, and sign-out. A single sign-up in this file.
import { afterAll, beforeAll, expect, test } from "bun:test";
import type { VitralAuthClient, VitralAuthOptions } from "./auth";
import { createVitralProxyAuth, type VitralProxyAuthOptions } from "./proxy";
import { createVitralAuthServer, type VitralAuthServer } from "./server/index";
import { parseRecord, type TokenStorage } from "./storage";
import { cookieJar } from "./test/cookies";
import { channelHub, fakeLockManager, until } from "./test/fakes";
import { psql, startServer, type TestServer } from "./test/server";
import { totpNow } from "./test/totp";

const APP = "https://app.test";
const BASE = "/api/vitral-auth";
const REFRESH = "__Host-vitral-refresh";
const ACCESS = "__Host-vitral-access";
const AUDIENCE = "vitral-auth-c1";
const CLIENT_IP = "203.0.113.10";
const PASSWORD = "secure-test-password-2";
const USER_AGENT =
  "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

let engine: TestServer | null = null;
let proxy: VitralAuthServer | null = null;
const upstream = { refresh: 0, total: 0 };
const disposers: (() => void)[] = [];

beforeAll(async () => {
  engine = await startServer({
    dbPrefix: "vitral_c2_",
    env: { VITRAL_TRUSTED_PROXIES: "127.0.0.1", VITRAL_TRUSTED_PROXY_HEADER: "x-vitral-client-ip" },
  });
  const counting = (async (input: RequestInfo | URL, init?: RequestInit) => {
    upstream.total += 1;
    if (String(input).endsWith("/auth/token/refresh")) upstream.refresh += 1;
    return fetch(input, init);
  }) as typeof fetch;
  proxy = createVitralAuthServer({
    engineUrl: engine.httpUrl,
    audience: AUDIENCE,
    appOrigins: [APP],
    basePath: BASE,
    clientIp: () => CLIENT_IP,
    fetch: counting,
  });
}, 150_000);

afterAll(async () => {
  for (const d of disposers.splice(0)) {
    try {
      d();
    } catch {
      // keep going
    }
  }
  await engine?.stop();
}, 30_000);

/** A browser: shared cookie jar, Web Locks, and channel; local clock with an offset. */
function browser() {
  const jar = cookieJar();
  const channels = channelHub();
  const locks = fakeLockManager();
  const responses: string[] = [];
  let requests = 0;
  let offset = 0;
  const env = { now: () => Date.now() + offset, random: Math.random, setTimeout, clearTimeout } as VitralAuthOptions["env"];
  const browserFetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = new URL(String(input));
    if (url.origin !== APP || init?.credentials !== "same-origin") throw new TypeError("fetch failed");
    const headers = new Headers(init?.headers);
    headers.set("origin", APP);
    headers.set("sec-fetch-site", "same-origin");
    headers.set("user-agent", USER_AGENT);
    const cookie = jar.header();
    if (cookie) headers.set("cookie", cookie);
    requests += 1;
    const req = new Request(url, { method: init?.method ?? "GET", headers, body: init?.body ?? undefined });
    const res = await (req.method === "GET" ? proxy!.GET(req) : proxy!.POST(req));
    jar.apply(res);
    responses.push(await res.clone().text());
    return res;
  }) as typeof fetch;
  const tabs: VitralAuthClient[] = [];
  const tab = (extra: Partial<VitralProxyAuthOptions> = {}) => {
    const auth = createVitralProxyAuth({
      url: engine!.wsUrl,
      basePath: BASE,
      origin: APP,
      browser: true,
      fetch: browserFetch,
      locks,
      sync: channels.channel(`vitral-auth:v1:${engine!.httpUrl}`),
      env,
      autoRefresh: false,
      ...extra,
    });
    tabs.push(auth);
    disposers.push(() => auth.dispose());
    return auth;
  };
  return {
    jar,
    locks,
    responses,
    tabs,
    tab,
    advance(ms: number) {
      offset += ms;
    },
    /** Until nothing goes out for 150 ms (adoptions over the channel are done). */
    async settle() {
      let last = -1;
      while (last !== requests) {
        last = requests;
        await Bun.sleep(150);
      }
    },
  };
}

async function rawSessions(accessToken: string) {
  const res = await fetch(`${engine!.httpUrl}/auth/sessions`, { headers: { authorization: `Bearer ${accessToken}` } });
  return { status: res.status, body: (await res.json()) as { sessions?: { id: string }[]; error?: string } };
}

function refreshTokenOf(cookieValue: string | undefined): string {
  const parts = (cookieValue ?? "").split(".");
  if (parts.length !== 3 || parts[0] !== "v1") throw new Error("unexpected refresh cookie");
  return parts[2];
}

const email = `c2-${crypto.randomUUID()}@x.test`;
const shared = { b: null as ReturnType<typeof browser> | null, a: null as VitralAuthClient | null, sid: "", userId: "" };
/** Every refresh token seen in the cookie: none may appear in a body. */
const seenRefresh = new Set<string>();

test("1. sign-up and verification through the proxy: __Host- cookies, no refresh token in JS, the per-IP limit uses the client's IP", async () => {
  const b = browser();
  shared.b = b;
  const a = b.tab();
  shared.a = a;
  expect((await a.ready()).status).toBe("signedOut");
  expect(upstream.total).toBe(0);
  const challenge = await a.signUp.password({ email, password: PASSWORD });
  const r = await a.signUp.verify({ ...challenge, code: await engine!.verificationCode(email) });
  expect(r.status).toBe("signedIn");
  const st = a.getState();
  if (st.status !== "signedIn") throw new Error("no session");
  shared.sid = st.sessionId;
  shared.userId = st.userId;
  expect([...b.jar.map.keys()].sort()).toEqual([ACCESS, REFRESH]);
  const rt = refreshTokenOf(b.jar.get(REFRESH));
  seenRefresh.add(rt);
  expect(b.jar.get(REFRESH)).toBe(`v1.${st.sessionId}.${rt}`);
  const storage = (a as unknown as { storage: TokenStorage }).storage;
  const parsed = parseRecord(storage.get(a.namespace));
  expect(parsed.kind === "ok" && parsed.record.refreshToken).toBeNull();
  for (const text of b.responses) {
    expect(text.includes("refreshToken")).toBe(false);
    expect(text.includes(rt)).toBe(false);
  }
  const rows = (
    await psql(engine!.dbUrl, ["-tAc", "SELECT subject_kind || ':' || subject FROM auth_rate_limits WHERE scope = 'sign_up' ORDER BY 1"])
  )
    .trim()
    .split("\n");
  expect(rows).toContain(`ip:${CLIENT_IP}`);
  expect(rows).not.toContain("ip:127.0.0.1");
}, 60_000);

test("2. getSession verifies the cookie against the real JWKS; another audience does not", async () => {
  const b = shared.b!;
  const cookie = b.jar.header()!;
  const session = await proxy!.getSession(cookie);
  expect(session).not.toBeNull();
  expect(session!.userId).toBe(shared.userId);
  expect(session!.sessionId).toBe(shared.sid);
  expect(session!.issuer).toMatch(/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/);
  expect((await proxy!.getSession(cookie, { live: true }))?.userId).toBe(shared.userId);
  const other = createVitralAuthServer({
    engineUrl: engine!.httpUrl,
    audience: "other-app",
    appOrigins: [APP],
    basePath: BASE,
    clientIp: "none",
  });
  expect((await other.getSessionStatus(cookie)).status).not.toBe("signedIn");
  const wrongIssuer = createVitralAuthServer({
    engineUrl: engine!.httpUrl,
    audience: AUDIENCE,
    issuer: "00000000-0000-4000-8000-000000000000",
    appOrigins: [APP],
    basePath: BASE,
    clientIp: "none",
  });
  expect((await wrongIssuer.getSessionStatus(cookie)).status).toBe("stale");
  const right = createVitralAuthServer({
    engineUrl: engine!.httpUrl,
    audience: AUDIENCE,
    issuer: session!.issuer,
    appOrigins: [APP],
    basePath: BASE,
    clientIp: "none",
  });
  expect((await right.getSessionStatus(new Headers({ cookie }))).status).toBe("signedIn");
}, 30_000);

test("3. three forced refreshes in a row each rotate; the session stays in the list", async () => {
  const b = shared.b!;
  const a = shared.a!;
  for (let i = 0; i < 3; i += 1) {
    b.advance(200_000);
    const before = upstream.refresh;
    const prevRt = refreshTokenOf(b.jar.get(REFRESH));
    expect(typeof (await a.fetchAccessToken({ forceRefreshToken: true }))).toBe("string");
    expect(upstream.refresh - before).toBe(1);
    const rt = refreshTokenOf(b.jar.get(REFRESH));
    expect(rt).not.toBe(prevRt);
    seenRefresh.add(rt);
  }
  const listed = await a.listSessions();
  expect(listed.find((s) => s.current)?.id).toBe(shared.sid);
}, 30_000);

test("3b. the engine sees the browser behind the proxy; closing the other sessions keeps the cookies", async () => {
  const b = shared.b!;
  const a = shared.a!;
  const other = browser().tab();
  expect((await other.signIn.password({ email, password: PASSWORD })).status).toBe("signedIn");
  const listed = await a.listSessions();
  expect(listed.map((s) => s.device)).toEqual(["Chrome on Windows", "Chrome on Windows"]);
  expect(await a.revokeOtherSessions()).toEqual({ revoked: 1 });
  expect((await a.listSessions()).map((s) => s.id)).toEqual([shared.sid]);
  expect(b.jar.get(REFRESH)).toBeDefined();
  expect(b.jar.get(ACCESS)).toBeDefined();
  expect(a.getState().status).toBe("signedIn");
  await expect(other.listSessions()).rejects.toMatchObject({ code: "not_logged_in" });
}, 30_000);

test("3c. account summary and TOTP through the proxy: an old session steps up and only the access cookie changes", async () => {
  const b = shared.b!;
  const a = shared.a!;
  const summary = { userId: shared.userId, email, emailVerified: true, hasPassword: true, passkeyCount: 0, providers: [] };
  expect(await a.getAccount()).toEqual({ ...summary, totpEnabled: false });

  await psql(engine!.dbUrl, ["-qc", `UPDATE auth_sessions SET created_at = now() - interval '1 hour' WHERE id = '${shared.sid}'`]);
  await expect(a.totp.enroll()).rejects.toMatchObject({ code: "reauth_required" });
  // Nothing to step up with yet: enroll while the session is recent.
  await psql(engine!.dbUrl, ["-qc", `UPDATE auth_sessions SET created_at = now() WHERE id = '${shared.sid}'`]);
  const { secret, otpauthUri } = await a.totp.enroll();
  expect(otpauthUri.startsWith("otpauth://totp/")).toBe(true);
  const { backupCodes } = await a.totp.completeEnrollment({ code: await totpNow(secret) });
  expect(backupCodes.length).toBeGreaterThan(2);
  expect(await a.getAccount()).toEqual({ ...summary, totpEnabled: true });

  await psql(engine!.dbUrl, ["-qc", `UPDATE auth_sessions SET created_at = now() - interval '1 hour' WHERE id = '${shared.sid}'`]);
  await expect(a.totp.enroll()).rejects.toMatchObject({ code: "reauth_required" });
  const refresh = b.jar.get(REFRESH);
  await a.totp.stepUp({ backupCode: backupCodes[0] });
  expect(a.getState()).toMatchObject({ status: "signedIn", sessionId: shared.sid, amr: ["totp"] });
  expect(b.jar.get(REFRESH)).toBe(refresh);
  expect(b.jar.get(ACCESS)).toBe((await a.fetchAccessToken())!);
  // Past the 10-minute check now: the answer is about the factor.
  await expect(a.totp.enroll()).rejects.toMatchObject({ code: "factor_active" });
  await a.totp.remove({ backupCode: backupCodes[1] });
  expect((await a.getAccount()).totpEnabled).toBe(false);
}, 30_000);

test("4. five raw refreshes at once with the same cookie (no lock): all 200 with the same successor", async () => {
  const b = shared.b!;
  const cookie = b.jar.header()!;
  const before = upstream.refresh;
  const results = await Promise.all(
    Array.from({ length: 5 }, () =>
      proxy!.POST(
        new Request(`${APP}${BASE}/auth/token/refresh`, {
          method: "POST",
          headers: { origin: APP, "content-type": "application/json", cookie },
          body: "{}",
        }),
      ),
    ),
  );
  expect(upstream.refresh - before).toBe(5);
  expect(results.map((r) => r.status)).toEqual([200, 200, 200, 200, 200]);
  const values = results.map((r) => r.headers.getSetCookie().find((c) => c.startsWith(`${REFRESH}=`))!.split(";")[0]);
  expect(new Set(values).size).toBe(1);
  const bodies = (await Promise.all(results.map((r) => r.json()))) as { accessToken: string; refreshToken?: string }[];
  expect(bodies.every((x) => !("refreshToken" in x))).toBe(true);
  b.jar.apply(results[0]);
  seenRefresh.add(refreshTokenOf(b.jar.get(REFRESH)));
  const listed = await rawSessions(bodies[0].accessToken);
  expect(listed.status).toBe(200);
  expect(listed.body.sessions!.map((s) => s.id)).toContain(shared.sid);
}, 30_000);

test("5. five tabs forcing at once with Web Locks: no revocation, the session stays alive", async () => {
  const b = shared.b!;
  for (let i = 0; i < 4; i += 1) b.tab();
  await until(() => b.tabs.every((t) => t.getState().status === "signedIn"), 10_000, "tabs with a session");
  await b.settle();
  b.advance(200_000);
  const before = upstream.refresh;
  const tokens = await Promise.all(b.tabs.map((t) => t.fetchAccessToken({ forceRefreshToken: true })));
  expect(tokens.every((t) => typeof t === "string")).toBe(true);
  expect(upstream.refresh - before).toBe(5);
  expect(b.locks.maxHeld).toBe(1);
  seenRefresh.add(refreshTokenOf(b.jar.get(REFRESH)));
  const listed = await rawSessions(tokens.at(-1)!);
  expect(listed.status).toBe(200);
  expect(listed.body.sessions!.map((s) => s.id)).toContain(shared.sid);
  expect(b.tabs.every((t) => t.getState().status === "signedIn")).toBe(true);
}, 60_000);

test("6. a new tab (initial) with a fresh access cookie: zero refreshes to the engine", async () => {
  const b = shared.b!;
  await b.settle();
  const before = upstream.refresh;
  const fresh = b.tab();
  expect((await fresh.ready()).status).toBe("signedIn");
  await b.settle();
  expect(upstream.refresh - before).toBe(0);
}, 30_000);

test("7. sign-out: empty jar, the saved cookie no longer works, the raw refresh is invalid refresh, and live gives null", async () => {
  const b = shared.b!;
  const saved = b.jar.header()!;
  const savedRt = refreshTokenOf(b.jar.get(REFRESH));
  expect(await shared.a!.signOut()).toEqual({ serverRevoked: true });
  await until(() => b.tabs.every((t) => t.getState().status === "signedOut"), 10_000, "tabs without a session");
  expect(b.jar.header()).toBeNull();

  const again = await proxy!.POST(
    new Request(`${APP}${BASE}/auth/token/refresh`, {
      method: "POST",
      headers: { origin: APP, "content-type": "application/json", cookie: saved },
      body: "{}",
    }),
  );
  expect(again.status).toBe(401);
  const cleared = again.headers
    .getSetCookie()
    .filter((c) => /Max-Age=0/.test(c))
    .map((c) => c.split("=")[0])
    .sort();
  expect(cleared).toEqual([ACCESS, REFRESH]);

  const raw = await fetch(`${engine!.httpUrl}/auth/token/refresh`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ refreshToken: savedRt }),
  });
  expect(raw.status).toBe(401);
  expect(((await raw.json()) as { error: string }).error).toBe("invalid refresh");
  expect(await proxy!.getSession(saved, { live: true })).toBeNull();

  // No proxy response to this browser carried a refresh token.
  for (const text of b.responses) {
    expect(text.includes("refreshToken")).toBe(false);
    for (const rt of seenRefresh) expect(text.includes(rt)).toBe(false);
  }
}, 30_000);
