// (d) Against the real engine: sign-up, cross-tab refresh, revocation over the socket, and sign-out.
// Starts the server like `client/vitral.test.ts`: its own database via psql and the engine (`test/server.ts`).
import { afterAll, beforeAll, expect, test } from "bun:test";
import { VitralClient, type Json } from "../vitral";
import { createVitralAuth, type VitralAuthClient, type VitralAuthOptions } from "./auth";
import { VitralAuthError } from "./errors";
import { channelHub, fakeLockManager, storageHub, until } from "./test/fakes";
import { startServer, type TestServer } from "./test/server";

const PASSWORD = "secure-test-password-1";

let server: TestServer | null = null;
let httpUrl = "";
let wsUrl = "";
const disposers: (() => void)[] = [];

function verificationCode(email: string): Promise<string> {
  return server!.verificationCode(email);
}

beforeAll(async () => {
  server = await startServer({ dbPrefix: "vitral_c1_" });
  httpUrl = server.httpUrl;
  wsUrl = server.wsUrl;
}, 150_000);

afterAll(async () => {
  for (const d of disposers.splice(0)) {
    try {
      d();
    } catch {
      // keep going
    }
  }
  await server?.stop();
}, 30_000);

/** A "browser": storage, channel, and Web Locks shared by its tabs. Local clock with an offset. */
function browser(o: { fetch?: typeof fetch } = {}) {
  const hub = storageHub();
  const channels = channelHub();
  const locks = fakeLockManager();
  let offset = 0;
  const env = {
    now: () => Date.now() + offset,
    random: Math.random,
    setTimeout,
    clearTimeout,
  } as VitralAuthOptions["env"];
  const tabs: VitralAuthClient[] = [];
  const tab = (extra: Partial<VitralAuthOptions> = {}) => {
    const auth = createVitralAuth({
      url: wsUrl,
      storage: hub.tab(),
      sync: channels.channel(storageKeyFor()),
      locks,
      fetch: o.fetch,
      env,
      autoRefresh: false,
      ...extra,
    });
    tabs.push(auth);
    disposers.push(() => auth.dispose());
    return auth;
  };
  return {
    hub,
    tabs,
    tab,
    advance(ms: number) {
      offset += ms;
    },
    record: () => {
      const raw = hub.map.get(storageKeyFor());
      return raw ? (JSON.parse(raw) as { accessToken: string; refreshToken: string; sessionId: string; userId: string }) : null;
    },
  };
}

function storageKeyFor(): string {
  return `vitral-auth:v1:${httpUrl}`;
}

/** A `fetch` that counts refreshes. */
function countingFetch() {
  const counter = { refresh: 0 };
  const f = (async (input: RequestInfo | URL, init?: RequestInit) => {
    if (String(input).endsWith("/auth/token/refresh")) counter.refresh += 1;
    return fetch(input, init);
  }) as typeof fetch;
  return { counter, fetch: f };
}

function watchWhoami(client: VitralClient) {
  const seen: Json[] = [];
  const errors: string[] = [];
  const unsub = client.subscribe("whoami", {}, (v) => seen.push(v), (m) => errors.push(m));
  disposers.push(unsub);
  return { seen, errors, unsub };
}

async function rawSessions(accessToken: string) {
  const res = await fetch(`${httpUrl}/auth/sessions`, { headers: { authorization: `Bearer ${accessToken}` } });
  return { status: res.status, body: (await res.json()) as { sessions?: { id: string }[]; error?: string } };
}

const email = `c1-${crypto.randomUUID()}@x.test`;
let firstSession = "";
let userId = "";
const first = { browser: null as ReturnType<typeof browser> | null, client: null as VitralClient | null, counter: null as { refresh: number } | null };

test("1. password sign-up, verification, and whoami over the WebSocket", async () => {
  const { counter, fetch: f } = countingFetch();
  const b = browser({ fetch: f });
  first.browser = b;
  first.counter = counter;
  const a = b.tab();
  expect(a.getState()).toEqual({ status: "signedOut" });
  const challenge = await a.signUp.password({ email, password: PASSWORD });
  expect(Object.keys(challenge).sort()).toEqual(["browserSecret", "id"]);
  const result = await a.signUp.verify({ ...challenge, code: await verificationCode(email) });
  expect(result.status).toBe("signedIn");
  const state = a.getState();
  if (state.status !== "signedIn") throw new Error("no session");
  firstSession = state.sessionId;
  userId = state.userId;
  expect(b.record()!.sessionId).toBe(firstSession);

  const client = new VitralClient(wsUrl);
  first.client = client;
  disposers.push(a.attach(client));
  const who = watchWhoami(client);
  await until(() => who.seen.length > 0, 10_000, "whoami");
  const identity = who.seen.at(-1) as { subject?: string };
  expect(identity.subject).toBe(userId);
}, 60_000);

test("2. five tabs near expiry: one refresh, the session stays alive (Web Locks and lease)", async () => {
  const b = first.browser!;
  const counter = first.counter!;
  for (let i = 0; i < 4; i += 1) b.tab();
  await until(() => b.tabs.every((t) => t.getState().status === "signedIn"), 5000, "tabs with a session");

  for (const variant of ["webLocks", "lease"] as const) {
    const tabs = variant === "webLocks" ? b.tabs.slice(0, 5) : Array.from({ length: 5 }, () => b.tab({ locks: undefined }));
    b.advance(290_000);
    const before = counter.refresh;
    const results = await Promise.all(tabs.map((t) => t.fetchAccessToken({ forceRefreshToken: true })));
    expect(counter.refresh - before).toBe(1);
    expect(new Set(results).size).toBe(1);
    const token = results[0]!;
    expect(b.record()!.accessToken).toBe(token);
    // Not revoked: the session is still listed with the new token.
    const listed = await rawSessions(token);
    expect(listed.status).toBe(200);
    expect(listed.body.sessions!.map((s) => s.id)).toContain(firstSession);
  }
  // whoami still answers over the socket.
  const again = watchWhoami(first.client!);
  await until(() => again.seen.length > 0, 10_000, "whoami after the refresh");
  expect((again.seen.at(-1) as { subject?: string }).subject).toBe(userId);
  again.unsub();
}, 60_000);

test("3. revoking from another browser: NOT_LOGGED_IN over the socket and all tabs sign out", async () => {
  const b1 = first.browser!;
  const b2 = browser();
  const other = b2.tab();
  const r = await other.signIn.password({ email, password: PASSWORD });
  expect(r.status).toBe("signedIn");
  const st = other.getState();
  if (st.status !== "signedIn") throw new Error("no session");
  expect(st.sessionId).not.toBe(firstSession);

  const who = watchWhoami(first.client!);
  await until(() => who.seen.length > 0, 10_000, "whoami before revoking");
  await other.revokeSession(firstSession);
  await until(() => who.errors.includes("NOT_LOGGED_IN"), 10_000, "NOT_LOGGED_IN on the subscription");
  await until(() => b1.tabs.every((t) => t.getState().status === "signedOut"), 10_000, "first browser's tabs without a session");
  expect(b1.record()).toBeNull();
  await until(() => !first.client!.getAuthState().isLoading, 10_000);
  expect(first.client!.getAuthState().isAuthenticated).toBe(false);
  // The other browser keeps its session.
  expect(other.getState().status).toBe("signedIn");
  expect((await other.listSessions()).find((s) => s.current)?.id).toBe(st.sessionId);
}, 60_000);

test("3b. closing the other sessions: this one stays, the other browser signs out over the socket", async () => {
  const from = (userAgent: string) =>
    browser({
      fetch: ((input: RequestInfo | URL, init?: RequestInit) => {
        const headers = new Headers(init?.headers);
        headers.set("user-agent", userAgent);
        return fetch(input, { ...init, headers });
      }) as typeof fetch,
    }).tab();
  const laptop = from("Mozilla/5.0 (X11; Linux x86_64; rv:132.0) Gecko/20100101 Firefox/132.0");
  const phone = from(
    "Mozilla/5.0 (iPhone; CPU iPhone OS 18_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.1 Mobile/15E148 Safari/604.1",
  );
  for (const auth of [laptop, phone]) {
    expect((await auth.signIn.password({ email, password: PASSWORD })).status).toBe("signedIn");
  }
  const client = new VitralClient(wsUrl);
  disposers.push(phone.attach(client));
  const who = watchWhoami(client);
  await until(() => who.seen.length > 0, 10_000, "whoami on the phone");

  const listed = await laptop.listSessions();
  expect(listed.find((s) => s.current)?.device).toBe("Firefox on Linux");
  expect(listed.map((s) => s.device)).toContain("Safari on iOS");
  for (const s of listed) expect(Date.parse(s.lastSeenAt)).toBeGreaterThanOrEqual(Date.parse(s.createdAt));

  expect(await laptop.revokeOtherSessions()).toEqual({ revoked: listed.length - 1 });
  await until(() => who.errors.includes("NOT_LOGGED_IN"), 10_000, "NOT_LOGGED_IN on the phone's subscription");
  await until(() => phone.getState().status === "signedOut", 10_000, "the phone without a session");
  expect(laptop.getState().status).toBe("signedIn");
  expect((await laptop.listSessions()).map((s) => s.current)).toEqual([true]);
}, 60_000);

test("4. sign-out in A: B signs out, and neither the stored refresh token nor the access token works anymore", async () => {
  const b = browser();
  const a = b.tab();
  const tabB = b.tab();
  await a.signIn.password({ email, password: PASSWORD });
  await until(() => tabB.getState().status === "signedIn", 5000);
  const stored = b.record()!;
  expect(await a.signOut()).toEqual({ serverRevoked: true });
  await until(() => tabB.getState().status === "signedOut", 5000);
  expect(b.record()).toBeNull();

  const refresh = await fetch(`${httpUrl}/auth/token/refresh`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ refreshToken: stored.refreshToken }),
  });
  expect(refresh.status).toBe(401);
  expect(((await refresh.json()) as { error: string }).error).toBe("invalid refresh");
  const listed = await rawSessions(stored.accessToken);
  expect(listed.status).toBe(401);
  expect(listed.body.error).toBe("NOT_LOGGED_IN");
}, 60_000);

test("5. an Origin outside allowedOrigins is origin_not_allowed; an allowed one gets CORS headers", async () => {
  const evil = (async (input: RequestInfo | URL, init?: RequestInit) => {
    const headers = new Headers(init?.headers);
    headers.set("origin", "http://evil.test");
    return fetch(input, { ...init, headers });
  }) as typeof fetch;
  const a = browser({ fetch: evil }).tab();
  const err = await a.signIn.password({ email, password: PASSWORD }).catch((e: unknown) => e);
  expect(err).toBeInstanceOf(VitralAuthError);
  expect((err as VitralAuthError).code).toBe("origin_not_allowed");
  expect((err as VitralAuthError).status).toBe(403);

  const ok = await fetch(`${httpUrl}/auth/token/refresh`, {
    method: "POST",
    headers: { "content-type": "application/json", origin: "http://app.test" },
    body: JSON.stringify({ refreshToken: "does-not-exist" }),
  });
  expect(ok.status).toBe(401);
  expect(ok.headers.get("access-control-allow-origin")).toBe("http://app.test");
}, 30_000);

test("6. a wrong password is invalid_credentials", async () => {
  const a = browser().tab();
  const err = await a.signIn.password({ email, password: "other-wrong-password" }).catch((e: unknown) => e);
  expect(err).toBeInstanceOf(VitralAuthError);
  expect((err as VitralAuthError).code).toBe("invalid_credentials");
  expect((err as VitralAuthError).message).not.toContain("other-wrong-password");
  expect(a.getState()).toEqual({ status: "signedOut" });
}, 30_000);
