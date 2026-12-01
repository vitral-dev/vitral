// Browser and proxy in-process: proxy-mode tabs (`createVitralProxyAuth`) whose `fetch` goes
// through the route handler with a shared cookie jar, against the fake engine.
import { afterEach, expect, test } from "bun:test";
import type { VitralAuthClient } from "./auth";
import { createVitralProxyAuth, type VitralProxyAuthOptions } from "./proxy";
import { createVitralAuthServer } from "./server/index";
import { parseRecord, type TokenStorage } from "./storage";
import { cookieJar } from "./test/cookies";
import {
  NAMESPACE,
  PASSWORD,
  URL_BASE,
  channelHub,
  fakeAuthEngine,
  fakeLockManager,
  manualEnv,
  storageHub,
  until,
} from "./test/fakes";

const APP = "https://app.test";
const BASE = "/api/vitral-auth";
const REFRESH = "__Host-vitral-refresh";
const ACCESS = "__Host-vitral-access";

const cleanups: (() => void)[] = [];
afterEach(() => {
  for (const c of cleanups.splice(0)) c();
});

/** A browser: cookie jar, Web Locks, and channel shared by its tabs, plus the app's proxy. */
function proxyBrowser(o: { latencyMs?: number } = {}) {
  const env = manualEnv();
  const engine = fakeAuthEngine({ now: env.now, latencyMs: o.latencyMs ?? 5 });
  const server = createVitralAuthServer({
    engineUrl: "http://engine.test",
    audience: "fake",
    appOrigins: [APP],
    basePath: BASE,
    clientIp: () => "203.0.113.7",
    fetch: engine.fetch,
    now: env.now,
  });
  const jar = cookieJar();
  const channels = channelHub();
  const locks = fakeLockManager();
  const hub = storageHub();
  const responses: string[] = [];
  const requests: { path: string; body: unknown }[] = [];
  /** The browser's `fetch`: adds the jar's cookies and `Origin`, and applies `Set-Cookie` before resolving. */
  const browserFetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = new URL(String(input));
    if (url.origin !== APP) throw new TypeError("fetch failed");
    if (init?.credentials !== "same-origin") throw new Error("the proxy transport must send cookies");
    const headers = new Headers(init?.headers);
    headers.set("origin", APP);
    headers.set("sec-fetch-site", "same-origin");
    const cookie = jar.header();
    if (cookie) headers.set("cookie", cookie);
    const body = typeof init?.body === "string" ? init.body : undefined;
    requests.push({ path: url.pathname.slice(BASE.length), body: body === undefined ? undefined : JSON.parse(body) });
    const req = new Request(url, { method: init?.method ?? "GET", headers, body });
    const res = await (req.method === "GET" ? server.GET(req) : server.POST(req));
    jar.apply(res);
    responses.push(await res.clone().text());
    return res;
  }) as typeof fetch;
  const tabs: VitralAuthClient[] = [];
  const syncs: ReturnType<typeof channels.channel>[] = [];
  const tab = (extra: Partial<VitralProxyAuthOptions> = {}) => {
    const sync = channels.channel(NAMESPACE);
    syncs.push(sync);
    const auth = createVitralProxyAuth({
      url: URL_BASE,
      basePath: BASE,
      origin: APP,
      browser: true,
      fetch: browserFetch,
      locks,
      sync,
      env,
      autoRefresh: false,
      ...extra,
    });
    tabs.push(auth);
    cleanups.push(() => auth.dispose());
    return auth;
  };
  return { env, engine, server, jar, channels, locks, hub, responses, requests, tabs, tab };
}

/** Waits until no request goes out for 100 ms (adoptions over the channel are done). */
async function settle(b: ReturnType<typeof proxyBrowser>) {
  let last = -1;
  while (last !== b.requests.length) {
    last = b.requests.length;
    await Bun.sleep(100);
  }
}

async function signInFirst(b: ReturnType<typeof proxyBrowser>, n = 5) {
  for (let i = 0; i < n; i += 1) b.tab();
  await Promise.all(b.tabs.map((t) => t.ready()));
  expect(b.tabs.every((t) => t.getState().status === "signedOut")).toBe(true);
  const r = await b.tabs[0].signIn.password({ email: "ana@x.test", password: PASSWORD });
  expect(r.status).toBe("signedIn");
  await until(() => b.tabs.every((t) => t.getState().status === "signedIn"), 3000, "all with a session");
  await settle(b);
  const st = b.tabs[0].getState();
  if (st.status !== "signedIn") throw new Error("no session");
  return st.sessionId;
}

test("five tabs near expiry: refreshes go one at a time and there is no reuse", async () => {
  const b = proxyBrowser();
  const sid = await signInFirst(b);
  // Signing in the other tabs was an adoption without rotation.
  expect(b.engine.stats.refreshCalls).toBe(0);
  for (let round = 1; round <= 2; round += 1) {
    b.env.advance(260_000);
    const tokens = await Promise.all(b.tabs.map((t) => t.fetchAccessToken({ forceRefreshToken: true })));
    expect(tokens.every((t) => typeof t === "string")).toBe(true);
    expect(b.locks.maxHeld).toBe(1);
    expect(b.engine.stats.revocations).toBe(0);
    expect(b.engine.stats.presentedSpent).toBe(0);
    // Each refresh presented the previous one's successor: the jar's cookie.
    expect(b.engine.issuedFor(sid)).toEqual([b.jar.get(REFRESH)!.split(".")[2]]);
  }
  expect(b.engine.stats.refreshCalls).toBe(10);
  expect(b.engine.isRevoked(sid)).toBe(false);
});

test("a new tab with a fresh access cookie does not rotate; its expiresAt comes from expiresIn", async () => {
  const b = proxyBrowser();
  await signInFirst(b, 1);
  b.env.advance(100_000);
  const fresh = b.tab();
  const st = await fresh.ready();
  expect(st.status).toBe("signedIn");
  expect(b.engine.stats.refreshCalls).toBe(0);
  if (st.status === "signedIn") expect(st.expiresAt).toBe(b.env.now() + 200_000 - 5000);
  expect(b.requests.at(-1)).toEqual({ path: "/auth/token/refresh", body: { reuse: true } });
  await settle(b);
  expect(b.engine.stats.refreshCalls).toBe(0);
  // Past half the lifetime, another new tab does rotate.
  b.env.advance(60_000);
  const late = b.tab();
  expect((await late.ready()).status).toBe("signedIn");
  expect(b.engine.stats.refreshCalls).toBe(1);
});

test("a sign-in in tab 1 is adopted by the others without rotating", async () => {
  const b = proxyBrowser();
  const sid = await signInFirst(b, 4);
  expect(b.engine.stats.refreshCalls).toBe(0);
  const states = b.tabs.map((t) => t.getState());
  expect(states.every((s) => s.status === "signedIn" && s.sessionId === sid)).toBe(true);
  // Every load and every adoption was a refresh with reuse answered by the proxy without the engine.
  const bodies = b.requests.filter((r) => r.path === "/auth/token/refresh").map((r) => r.body);
  expect(bodies.length).toBeGreaterThanOrEqual(7);
  expect(bodies.every((body) => JSON.stringify(body) === JSON.stringify({ reuse: true }))).toBe(true);
  expect(b.engine.stats.requests.filter((r) => r.endsWith("/auth/token/refresh"))).toEqual([]);
});

test("a sign-out in tab 1 closes every tab, empties the jar, and revokes the session", async () => {
  const b = proxyBrowser();
  const sid = await signInFirst(b);
  expect(await b.tabs[0].signOut()).toEqual({ serverRevoked: true });
  await until(() => b.tabs.every((t) => t.getState().status === "signedOut"), 3000, "all without a session");
  expect(b.jar.header()).toBeNull();
  expect(b.engine.isRevoked(sid)).toBe(true);
  // A new tab does not get signed in.
  expect((await b.tab().ready()).status).toBe("signedOut");
});

test("without Web Locks: the lease in shared storage serializes and never carries a token", async () => {
  const b = proxyBrowser();
  const leaseValues: string[] = [];
  const leaseTab = (): TokenStorage => {
    const inner = b.hub.tab();
    return {
      ...inner,
      shared: true,
      set: (key, value) => {
        leaseValues.push(value);
        inner.set(key, value);
      },
    };
  };
  for (let i = 0; i < 4; i += 1) b.tab({ locks: null, leaseStorage: leaseTab() });
  await Promise.all(b.tabs.map((t) => t.ready()));
  await b.tabs[0].signIn.password({ email: "ana@x.test", password: PASSWORD });
  await until(() => b.tabs.every((t) => t.getState().status === "signedIn"), 5000, "all with a session");
  await settle(b);
  expect(b.engine.stats.refreshCalls).toBe(0);
  const sid = (b.tabs[0].getState() as { sessionId: string }).sessionId;
  b.env.advance(260_000);
  await Promise.all(b.tabs.map((t) => t.fetchAccessToken({ forceRefreshToken: true })));
  expect(b.engine.stats.refreshCalls).toBe(4);
  expect(b.engine.stats.revocations).toBe(0);
  expect(b.engine.stats.presentedSpent).toBe(0);
  expect(b.engine.isRevoked(sid)).toBe(false);
  expect(leaseValues.length).toBeGreaterThan(0);
  const secrets = [...b.engine.stats.issuedRefresh, b.jar.get(ACCESS) ?? ""].filter(Boolean);
  for (const value of leaseValues) {
    expect(Object.keys(JSON.parse(value)).sort()).toEqual(["owner", "until"]);
    for (const secret of secrets) expect(value.includes(secret)).toBe(false);
  }
  // Apart from the lease, nothing in shared storage.
  expect([...b.hub.map.keys()].every((k) => k.endsWith(":lock"))).toBe(true);
});

test("checkSession after revoking in the engine sends {}, every tab signs out, and the jar is emptied", async () => {
  const b = proxyBrowser();
  const sid = await signInFirst(b, 3);
  b.engine.revoke(sid);
  await b.tabs[1].checkSession();
  expect(b.requests.at(-1)).toEqual({ path: "/auth/token/refresh", body: {} });
  await until(() => b.tabs.every((t) => t.getState().status === "signedOut"), 3000, "all without a session");
  expect(b.jar.header()).toBeNull();
});

test("JS state never holds a refresh token: records, channel, and responses", async () => {
  const b = proxyBrowser();
  const spy = b.channels.channel(NAMESPACE);
  const messages: unknown[] = [];
  cleanups.push(spy.subscribe((m) => messages.push(m)), () => spy.close());
  // Each tab's memory, read the same way the client reads it.
  const records: string[] = [];
  const sid = await signInFirst(b, 3);
  b.env.advance(260_000);
  await Promise.all(b.tabs.map((t) => t.fetchAccessToken({ forceRefreshToken: true })));
  await b.tabs[2].fetchAccessToken();
  for (const t of b.tabs) {
    const storage = (t as unknown as { storage: TokenStorage }).storage;
    expect(storage.shared).toBe(false);
    const raw = storage.get(NAMESPACE);
    records.push(raw ?? "");
    const parsed = parseRecord(raw);
    expect(parsed.kind).toBe("ok");
    if (parsed.kind === "ok") {
      expect(parsed.record.refreshToken).toBeNull();
      expect(parsed.record.sessionId).toBe(sid);
    }
  }
  await b.tabs[0].signOut();
  await until(() => messages.length >= 3, 3000);
  const secrets = b.engine.stats.issuedRefresh;
  expect(secrets.length).toBeGreaterThan(3);
  for (const m of messages as Record<string, unknown>[]) expect(Object.keys(m).sort()).toEqual(["from", "kind", "sessionId", "v"]);
  for (const text of [...b.responses, JSON.stringify(messages)]) expect(text.includes("refreshToken")).toBe(false);
  for (const text of [...records, ...b.responses, JSON.stringify(messages)]) {
    for (const secret of secrets) expect(text.includes(secret)).toBe(false);
  }
});

test("SSR: without window or location, creating the proxy client neither throws nor makes requests", async () => {
  const g = globalThis as { window?: unknown; location?: unknown };
  expect(g.window).toBeUndefined();
  expect(g.location).toBeUndefined();
  const calls: string[] = [];
  const spyFetch = (async (input: RequestInfo | URL) => {
    calls.push(String(input));
    throw new TypeError("fetch failed");
  }) as typeof fetch;
  // Like a "use client" module evaluated on the server: no `origin`.
  const auth = createVitralProxyAuth({ url: URL_BASE, basePath: BASE, fetch: spyFetch });
  cleanups.push(() => auth.dispose());
  expect(auth.getState().status).toBe("loading");
  // With an explicit `origin`, the initial refresh does not start on the server either.
  const withOrigin = createVitralProxyAuth({ url: URL_BASE, basePath: BASE, origin: APP, fetch: spyFetch });
  cleanups.push(() => withOrigin.dispose());
  await Bun.sleep(50);
  expect(calls).toEqual([]);
  expect(withOrigin.getState().status).toBe("loading");
  // The origin is resolved on the first send: without `location`, that send fails and nothing goes out.
  await expect(auth.signIn.password({ email: "ana@x.test", password: PASSWORD })).rejects.toThrow();
  expect(calls).toEqual([]);
});
