import { afterEach, expect, test } from "bun:test";
import { createVitralAuth, type VitralAuthClient } from "./auth";
import { VitralAuthError } from "./errors";
import { memoryStorage, serializeRecord, type TokenStorage } from "./storage";
import type { AuthTransport } from "./transport";
import {
  NAMESPACE,
  PASSWORD,
  URL_BASE,
  channelHub,
  fakeAuthEngine,
  manualEnv,
  setupTabs,
  storageHub,
  unsignedJwt,
  until,
  type TabsSetup,
} from "./test/fakes";

const cleanups: (() => void)[] = [];
afterEach(() => {
  for (const c of cleanups.splice(0)) c();
});

function track(setup: TabsSetup): TabsSetup {
  cleanups.push(() => setup.dispose());
  return setup;
}

function single(o: { storage?: TokenStorage } = {}) {
  const env = manualEnv();
  const engine = fakeAuthEngine({ now: env.now, latencyMs: 5 });
  const storage = o.storage ?? memoryStorage();
  const auth = createVitralAuth({ url: URL_BASE, storage, sync: false, locks: null, fetch: engine.fetch, env, autoRefresh: false });
  cleanups.push(() => auth.dispose());
  return { env, engine, storage, auth };
}

function recordFor(env: ReturnType<typeof manualEnv>, engine: ReturnType<typeof fakeAuthEngine>, ageMs: number) {
  const body = engine.signInBody("ana@x.test");
  return {
    body,
    raw: serializeRecord({
      v: 1,
      refreshToken: body.refreshToken,
      accessToken: body.accessToken,
      expiresAt: env.now() + 295_000 - ageMs,
      userId: "u-ana@x.test",
      sessionId: body.sid,
      issuer: "vitral-fake",
      updatedAt: env.now() - ageMs,
    }),
  };
}

test("load: with no record it stays signedOut", async () => {
  const { auth } = single();
  expect(auth.getState()).toEqual({ status: "signedOut" });
  expect(await auth.fetchAccessToken()).toBeNull();
});

test("load: a fresh record gives signedIn immediately, with no network", () => {
  const env = manualEnv();
  const engine = fakeAuthEngine({ now: env.now });
  const storage = memoryStorage();
  const { raw, body } = recordFor(env, engine, 0);
  storage.set(NAMESPACE, raw);
  const auth = createVitralAuth({ url: URL_BASE, storage, sync: false, locks: null, fetch: engine.fetch, env, autoRefresh: false });
  cleanups.push(() => auth.dispose());
  const state = auth.getState();
  expect(state.status).toBe("signedIn");
  if (state.status === "signedIn") {
    expect(state.sessionId).toBe(body.sid);
    expect(state.userId).toBe("u-ana@x.test");
  }
  expect(engine.stats.refreshCalls).toBe(0);
});

test("load: an old record goes through loading and one refresh", async () => {
  const env = manualEnv();
  const engine = fakeAuthEngine({ now: env.now, latencyMs: 5 });
  const storage = memoryStorage();
  storage.set(NAMESPACE, recordFor(env, engine, 280_000).raw);
  const auth = createVitralAuth({ url: URL_BASE, storage, sync: false, locks: null, fetch: engine.fetch, env, autoRefresh: false });
  cleanups.push(() => auth.dispose());
  expect(auth.getState().status).toBe("loading");
  const state = await auth.ready();
  expect(state.status).toBe("signedIn");
  expect(engine.stats.refreshCalls).toBe(1);
});

test("load: a broken record is deleted; v:2 is respected and not deleted; a throwing get gives signedOut", () => {
  const env = manualEnv();
  const engine = fakeAuthEngine({ now: env.now });
  for (const bad of ["{no json", JSON.stringify({ v: 1, refreshToken: "has space", accessToken: null }), JSON.stringify([1])]) {
    const storage = memoryStorage();
    storage.set(NAMESPACE, bad);
    const auth = createVitralAuth({ url: URL_BASE, storage, sync: false, locks: null, fetch: engine.fetch, env, autoRefresh: false });
    expect(auth.getState()).toEqual({ status: "signedOut" });
    expect(storage.get(NAMESPACE)).toBeNull();
    auth.dispose();
  }
  const future = memoryStorage();
  const v2 = JSON.stringify({ v: 2, something: "new" });
  future.set(NAMESPACE, v2);
  const auth = createVitralAuth({ url: URL_BASE, storage: future, sync: false, locks: null, fetch: engine.fetch, env, autoRefresh: false });
  expect(auth.getState()).toEqual({ status: "signedOut" });
  expect(future.get(NAMESPACE)).toBe(v2);
  auth.dispose();

  const broken: TokenStorage = {
    shared: false,
    get: () => {
      throw new Error("blocked");
    },
    set: () => {},
    remove: () => {},
  };
  const b = createVitralAuth({ url: URL_BASE, storage: broken, sync: false, locks: null, fetch: engine.fetch, env, autoRefresh: false });
  expect(b.getState()).toEqual({ status: "signedOut" });
  b.dispose();
});

test("sign-in writes the v1 record; MFA writes nothing and mfa.verify signs in", async () => {
  const env = manualEnv();
  const engine = fakeAuthEngine({ now: env.now, latencyMs: 2, mfaEmails: ["mfa@x.test"] });
  const hub = storageHub();
  const auth = createVitralAuth({ url: URL_BASE, storage: hub.tab(), sync: false, locks: null, fetch: engine.fetch, env, autoRefresh: false });
  cleanups.push(() => auth.dispose());

  const r = await auth.signIn.password({ email: "ana@x.test", password: PASSWORD });
  expect(r.status).toBe("signedIn");
  const rec = hub.record()!;
  expect(rec.v).toBe(1);
  expect(rec.userId).toBe("u-ana@x.test");
  expect(engine.issuedFor(rec.sessionId as string)).toEqual([rec.refreshToken as string]);
  expect(rec.expiresAt).toBe(env.now() + 295_000);

  const other = createVitralAuth({ url: URL_BASE, storage: memoryStorage(), sync: false, locks: null, fetch: engine.fetch, env, autoRefresh: false });
  cleanups.push(() => other.dispose());
  const mfa = await other.signIn.password({ email: "mfa@x.test", password: PASSWORD });
  expect(mfa).toEqual({ status: "mfaRequired", challenge: { id: "mfa-mfa@x.test", mfaToken: "mfa_token_1" } });
  expect(other.getState()).toEqual({ status: "signedOut" });
  if (mfa.status !== "mfaRequired") throw new Error("expected MFA");
  const done = await other.mfa.verify({ ...mfa.challenge, code: "123456" });
  expect(done.status).toBe("signedIn");
  if (done.status === "signedIn") {
    expect(done.state.amr).toEqual(["pwd", "totp"]);
    expect(typeof done.state.authTime).toBe("number");
  }
});

test("freshness: normal uses the stored token; forced never receives the same token twice", async () => {
  const setup = track(setupTabs(1));
  const [auth] = setup.tabs;
  await setupSignIn(setup);
  const t0 = await auth.fetchAccessToken();
  expect(await auth.fetchAccessToken()).toBe(t0);
  expect(setup.engine.stats.refreshCalls).toBe(0);

  // Forced with more than half the lifetime left: the first gets the stored token; the next, a new one.
  const f1 = await auth.fetchAccessToken({ forceRefreshToken: true });
  expect(f1).toBe(t0);
  expect(setup.engine.stats.refreshCalls).toBe(0);
  setup.env.advance(1000);
  const f2 = await auth.fetchAccessToken({ forceRefreshToken: true });
  expect(f2).not.toBe(f1);
  expect(setup.engine.stats.refreshCalls).toBe(1);
  setup.env.advance(1000);
  const f3 = await auth.fetchAccessToken({ forceRefreshToken: true });
  expect(f3).not.toBe(f2);
  expect(setup.engine.stats.refreshCalls).toBe(2);

  // Normal with less than 60 s left: refreshes.
  setup.env.advance(250_000);
  const n = await auth.fetchAccessToken();
  expect(n).not.toBe(f3);
  expect(setup.engine.stats.refreshCalls).toBe(3);
  expect(setup.engine.stats.revocations).toBe(0);
});

async function setupSignIn(setup: TabsSetup) {
  const body = setup.engine.signInBody("ana@x.test");
  await setup.tabs[0].acceptSignInResponse({ accessToken: body.accessToken, refreshToken: body.refreshToken });
  await until(() => setup.tabs.every((t) => t.getState().status === "signedIn"));
  return body;
}

test("network down: retries inside the lock with the same token", async () => {
  const setup = track(setupTabs(1));
  const [auth] = setup.tabs;
  await setupSignIn(setup);
  setup.env.advance(260_000);
  const before = setup.hub.record()!.refreshToken;
  setup.engine.faults.push("network", 503);
  const token = await auth.fetchAccessToken();
  expect(token).not.toBeNull();
  expect(setup.engine.stats.presented).toEqual([before, before, before] as string[]);
  expect(setup.engine.stats.refreshCalls).toBe(3);
  expect(setup.engine.stats.revocations).toBe(0);
});

test("lost response: the retry lands within the grace period and gets the same successor", async () => {
  const setup = track(setupTabs(1));
  const [auth] = setup.tabs;
  const body = await setupSignIn(setup);
  setup.env.advance(260_000);
  setup.engine.faults.push("lost");
  await auth.fetchAccessToken();
  expect(setup.engine.stats.refreshCalls).toBe(2);
  expect(setup.engine.stats.revocations).toBe(0);
  expect(setup.engine.issuedFor(body.sid)).toEqual([setup.hub.record()!.refreshToken as string]);
});

test("no network after the retries: stays signedIn, returns the current token, and later throws network", async () => {
  const setup = track(setupTabs(1));
  const [auth] = setup.tabs;
  const body = await setupSignIn(setup);
  setup.env.advance(260_000);
  setup.engine.setOffline(true);
  const token = await auth.fetchAccessToken();
  expect(token).toBe(body.accessToken);
  expect(auth.getState().status).toBe("signedIn");
  expect(setup.hub.record()!.refreshToken).toBe(body.refreshToken);
  setup.env.advance(60_000);
  const err = await auth.fetchAccessToken().catch((e: unknown) => e);
  expect(err).toBeInstanceOf(VitralAuthError);
  expect((err as VitralAuthError).code).toBe("network");
  expect(auth.getState().status).toBe("signedIn");
});

test("409 too many outstanding refresh tokens is transient: does not close the session", async () => {
  const setup = track(setupTabs(1));
  const [auth] = setup.tabs;
  await setupSignIn(setup);
  setup.env.advance(260_000);
  setup.engine.faults.push(409);
  await auth.fetchAccessToken();
  expect(setup.engine.stats.refreshCalls).toBe(1);
  expect(auth.getState().status).toBe("signedIn");
});

test("terminal responses: NOT_LOGGED_IN, inactive session and invalid refresh delete the record", async () => {
  for (const kind of ["revoked", "inactive", "deleted"] as const) {
    const setup = track(setupTabs(2));
    const body = await setupSignIn(setup);
    setup.env.advance(260_000);
    if (kind === "revoked") {
      setup.engine.faults.push(() => new Response(JSON.stringify({ error: "NOT_LOGGED_IN" }), { status: 401 }));
    } else if (kind === "inactive") {
      setup.engine.setInactive(true);
    } else {
      setup.engine.revoke(body.sid);
    }
    expect(await setup.tabs[0].fetchAccessToken()).toBeNull();
    expect(setup.tabs[0].getState()).toEqual({ status: "signedOut" });
    expect(setup.hub.record()).toBeNull();
    await until(() => setup.tabs[1].getState().status === "signedOut", 2000, `the other tab (${kind})`);
    setup.dispose();
  }
});

test("invalid refresh with a newer stored token: adopts it instead of signing out", async () => {
  const setup = track(setupTabs(1));
  const [auth] = setup.tabs;
  await setupSignIn(setup);
  setup.env.advance(260_000);
  const newer = setup.engine.signInBody("ana@x.test");
  setup.engine.faults.push(() => {
    // Another tab saved the successor while this one was waiting (grace period expired).
    setup.hub.map.set(
      NAMESPACE,
      serializeRecord({
        v: 1,
        refreshToken: newer.refreshToken,
        accessToken: newer.accessToken,
        expiresAt: setup.env.now() + 295_000,
        userId: "u-ana@x.test",
        sessionId: newer.sid,
        issuer: "vitral-fake",
        updatedAt: setup.env.now(),
      }),
    );
    return new Response(JSON.stringify({ error: "invalid refresh" }), { status: 401 });
  });
  const token = await auth.fetchAccessToken();
  expect(token).toBe(newer.accessToken);
  const state = auth.getState();
  expect(state.status === "signedIn" && state.sessionId).toBe(newer.sid);
  expect(setup.hub.record()!.refreshToken).toBe(newer.refreshToken);
});

test("sessions: list with current, revoke another, revoking your own is sign-out", async () => {
  const setup = track(setupTabs(1, { engine: { latencyMs: 1 } }));
  const [auth] = setup.tabs;
  const mine = await setupSignIn(setup);
  const other = setup.engine.signInBody("ana@x.test");
  const list = await auth.listSessions();
  expect(list.map((s) => [s.id, s.current])).toEqual([
    [mine.sid, true],
    [other.sid, false],
  ]);
  await auth.revokeSession(other.sid);
  expect(setup.engine.isRevoked(other.sid)).toBe(true);
  expect(auth.getState().status).toBe("signedIn");
  await auth.revokeSession(mine.sid);
  expect(setup.engine.isRevoked(mine.sid)).toBe(true);
  expect(auth.getState()).toEqual({ status: "signedOut" });
  await expect(auth.listSessions()).rejects.toMatchObject({ code: "not_logged_in" });
});

test("listSessions returns device and lastSeenAt, and fills them in for an engine that does not send them", async () => {
  for (const oldSessionList of [false, true]) {
    const setup = track(setupTabs(1, { engine: { latencyMs: 1, oldSessionList } }));
    const [auth] = setup.tabs;
    const mine = await setupSignIn(setup);
    const [row, ...rest] = await auth.listSessions();
    expect(rest).toEqual([]);
    expect(row).toEqual({
      id: mine.sid,
      createdAt: row.createdAt,
      expiresAt: row.expiresAt,
      lastSeenAt: oldSessionList ? row.createdAt : new Date(Date.parse(row.createdAt) + 1000).toISOString(),
      device: oldSessionList ? "Unknown" : "Chrome on macOS",
      current: true,
    });
  }
});

test("revokeOtherSessions closes the user's other sessions and keeps this one", async () => {
  const setup = track(setupTabs(1, { engine: { latencyMs: 1 } }));
  const [auth] = setup.tabs;
  const mine = await setupSignIn(setup);
  const others = [setup.engine.signInBody("ana@x.test"), setup.engine.signInBody("ana@x.test")];
  const stranger = setup.engine.signInBody("beto@x.test");
  expect(await auth.revokeOtherSessions()).toEqual({ revoked: 2 });
  for (const other of others) expect(setup.engine.isRevoked(other.sid)).toBe(true);
  expect(setup.engine.isRevoked(mine.sid)).toBe(false);
  expect(setup.engine.isRevoked(stranger.sid)).toBe(false);
  expect(auth.getState().status).toBe("signedIn");
  expect(await auth.revokeOtherSessions()).toEqual({ revoked: 0 });
  await auth.signOut();
  await expect(auth.revokeOtherSessions()).rejects.toMatchObject({ code: "not_logged_in" });
});

test("a bearer route that answers NOT_LOGGED_IN checks the session and signs out", async () => {
  const setup = track(setupTabs(1, { engine: { latencyMs: 1 } }));
  const [auth] = setup.tabs;
  const body = await setupSignIn(setup);
  setup.engine.revoke(body.sid);
  await expect(auth.listSessions()).rejects.toMatchObject({ code: "not_logged_in" });
  expect(auth.getState()).toEqual({ status: "signedOut" });
});

test("sign-in with another stored session closes the previous one (best-effort)", async () => {
  const setup = track(setupTabs(1, { engine: { latencyMs: 1 } }));
  const [auth] = setup.tabs;
  const first = await setupSignIn(setup);
  await auth.signIn.password({ email: "ana@x.test", password: PASSWORD });
  expect(setup.engine.isRevoked(first.sid)).toBe(true);
  expect(setup.engine.stats.signOuts).toBe(1);
});

test("channel messages never carry tokens", async () => {
  const setup = track(setupTabs(2));
  const seen: unknown[] = [];
  const spy = setup.channels.channel();
  cleanups.push(spy.subscribe((m) => seen.push(m)) as () => void, () => spy.close());
  const body = await setupSignIn(setup);
  setup.env.advance(260_000);
  await setup.tabs[0].fetchAccessToken();
  await setup.tabs[0].signOut();
  await until(() => seen.length >= 3);
  const text = JSON.stringify(seen);
  expect(text).not.toContain(body.refreshToken);
  expect(text).not.toContain(body.accessToken);
  for (const m of seen as Record<string, unknown>[]) {
    expect(Object.keys(m).sort()).toEqual(["from", "kind", "sessionId", "v"]);
  }
});

test("proxy mode: with no record it tries a refresh with { reuse: true } and stores no refresh token", async () => {
  const env = manualEnv();
  const engine = fakeAuthEngine({ now: env.now });
  const body = engine.signInBody("ana@x.test");
  const sent: unknown[] = [];
  const auth: VitralAuthClient = createVitralAuth({
    url: URL_BASE,
    storage: "memory",
    sync: false,
    locks: null,
    env,
    autoRefresh: false,
    transport: {
      refreshTokenInJs: false,
      async send(req) {
        sent.push(req.body);
        // The proxy adds the cookie: here, the session's refresh token.
        const res = await engine.fetch(`${URL_BASE}${req.path}`, {
          method: req.method,
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ refreshToken: body.refreshToken }),
        });
        const json = (await res.json()) as Record<string, unknown>;
        delete json.refreshToken;
        return { status: res.status, body: json };
      },
    },
  });
  cleanups.push(() => auth.dispose());
  expect(auth.getState().status).toBe("loading");
  const state = await auth.ready();
  expect(state.status).toBe("signedIn");
  expect(sent).toEqual([{ reuse: true }]);
  expect(typeof (await auth.fetchAccessToken())).toBe("string");
});

test("an access token without sub or sid is an invalid response", async () => {
  const { auth } = single();
  await expect(
    auth.acceptSignInResponse({ accessToken: unsignedJwt({ exp: 1 }), refreshToken: "rt_x" }),
  ).rejects.toMatchObject({ code: "internal" });
  expect(auth.getState()).toEqual({ status: "signedOut" });
});

// ── proxy mode: the four changes from the direct auth client ───────────────

/** Timers 50 times faster; the clock stays manual. */
function fastEnv() {
  const env = manualEnv();
  return Object.assign(env, {
    setTimeout: ((fn: () => void, ms?: number) => setTimeout(fn, Math.ceil((ms ?? 0) / 50))) as unknown as typeof setTimeout,
  });
}

/** An in-memory proxy: the "cookie" is `rt`. Records every request. */
function memoryProxy(engine: ReturnType<typeof fakeAuthEngine>) {
  const state = { rt: null as string | null };
  const calls: { path: string; body: unknown; accessToken?: string }[] = [];
  const faults: "network"[] = [];
  const transport: AuthTransport = {
    refreshTokenInJs: false,
    async send(req) {
      calls.push({ path: req.path, body: req.body, accessToken: req.accessToken });
      if (faults.length > 0) {
        faults.shift();
        throw new VitralAuthError("network", "could not connect to the server");
      }
      if (req.path === "/auth/token/refresh") {
        if (!state.rt) return { status: 401, body: { error: "NOT_LOGGED_IN" } };
        const res = await engine.fetch(`${URL_BASE}/auth/token/refresh`, {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ refreshToken: state.rt }),
        });
        const json = (await res.json()) as Record<string, unknown>;
        if (res.ok) state.rt = json.refreshToken as string;
        else if (res.status === 401) state.rt = null;
        delete json.refreshToken;
        return { status: res.status, body: json };
      }
      if (req.path === "/auth/sign-out") {
        if (!req.accessToken) {
          state.rt = null;
          return { status: 200, body: { ok: true } };
        }
        const res = await engine.fetch(`${URL_BASE}/auth/sign-out`, {
          method: "POST",
          headers: { authorization: `Bearer ${req.accessToken}` },
        });
        state.rt = null;
        return { status: res.status, body: await res.json() };
      }
      return { status: 404, body: { error: "does not exist" } };
    },
  };
  return { state, calls, faults, transport };
}

test("proxy mode: the refresh body depends on the mode", async () => {
  const env = fastEnv();
  const engine = fakeAuthEngine({ now: env.now });
  const proxy = memoryProxy(engine);
  const signed = engine.signInBody("ana@x.test");
  proxy.state.rt = signed.refreshToken;
  const channels = channelHub();
  const spy = channels.channel();
  const auth = createVitralAuth({
    url: URL_BASE,
    storage: "memory",
    sync: channels.channel(),
    locks: null,
    env,
    autoRefresh: false,
    transport: proxy.transport,
  });
  cleanups.push(
    () => auth.dispose(),
    () => spy.close(),
  );
  const refreshBodies = () => proxy.calls.filter((c) => c.path === "/auth/token/refresh").map((c) => c.body);

  expect((await auth.ready()).status).toBe("signedIn");
  expect(refreshBodies()).toEqual([{ reuse: true }]); // initial

  env.advance(260_000);
  await auth.fetchAccessToken();
  expect(refreshBodies().at(-1)).toEqual({ reuse: true }); // normal

  env.advance(260_000);
  await auth.fetchAccessToken({ forceRefreshToken: true });
  expect(refreshBodies().at(-1)).toEqual({}); // forced

  await auth.checkSession();
  expect(refreshBodies().at(-1)).toEqual({}); // check

  const before = refreshBodies().length;
  spy.post({ v: 1, kind: "signedIn", from: "other-tab", sessionId: signed.sid });
  await until(() => refreshBodies().length > before, 2000, "adopt");
  expect(refreshBodies().at(-1)).toEqual({ reuse: true }); // adopt

  // proactive: the backoff after a transient failure with a record.
  env.advance(260_000);
  proxy.faults.push("network", "network", "network");
  await auth.fetchAccessToken();
  const n = refreshBodies().length;
  await until(() => refreshBodies().length > n, 2000, "backoff proactive");
  expect(refreshBodies().at(-1)).toEqual({ reuse: true });

  env.advance(290_000);
  const out = await auth.signOut();
  expect(refreshBodies().at(-1)).toEqual({}); // signout
  expect(out).toEqual({ serverRevoked: true });
  expect(engine.isRevoked(signed.sid)).toBe(true);
});

test("proxy mode: expiresIn takes precedence over exp − iat, capped at the token lifetime; direct mode ignores it", async () => {
  const env = manualEnv();
  const iat = Math.floor(env.now() / 1000);
  const token = unsignedJwt({ iss: "i", sub: "u1", sid: "s1", iat, exp: iat + 300 });
  const cases: [unknown, number][] = [
    [100, 95_000],
    [300, 295_000],
    [1000, 295_000],
    [0, 295_000],
    [-5, 295_000],
    ["100", 295_000],
    [Number.NaN, 295_000],
  ];
  for (const [expiresIn, expected] of cases) {
    const auth = createVitralAuth({
      url: URL_BASE,
      storage: "memory",
      sync: false,
      locks: null,
      env,
      autoRefresh: false,
      transport: { refreshTokenInJs: false, send: async () => ({ status: 200, body: { accessToken: token, expiresIn } }) },
    });
    const state = await auth.ready();
    expect({ expiresIn, left: state.status === "signedIn" ? state.expiresAt - env.now() : null }).toEqual({
      expiresIn,
      left: expected,
    });
    auth.dispose();
  }
  const { auth, env: e2 } = single();
  const now = Math.floor(e2.now() / 1000);
  await auth.acceptSignInResponse({
    accessToken: unsignedJwt({ iss: "i", sub: "u1", sid: "s1", iat: now, exp: now + 300 }),
    refreshToken: "rt_direct",
    expiresIn: 100,
  });
  const st = auth.getState();
  expect(st.status === "signedIn" && st.expiresAt - e2.now()).toBe(295_000);
});

test("proxy mode: signOut() with no record still sends POST /auth/sign-out without a bearer", async () => {
  const env = manualEnv();
  const engine = fakeAuthEngine({ now: env.now });
  const proxy = memoryProxy(engine);
  const auth = createVitralAuth({ url: URL_BASE, storage: "memory", sync: false, locks: null, env, autoRefresh: false, transport: proxy.transport });
  cleanups.push(() => auth.dispose());
  expect((await auth.ready()).status).toBe("signedOut");
  // The cookie shows up later (another flow left it): sign-out closes it anyway.
  proxy.state.rt = engine.signInBody("ana@x.test").refreshToken;
  expect(await auth.signOut()).toEqual({ serverRevoked: true });
  expect(proxy.calls.at(-1)).toEqual({ path: "/auth/sign-out", body: undefined, accessToken: undefined });
  expect(proxy.state.rt).toBeNull();

  // In direct mode, with no record nothing is sent.
  const direct = single();
  expect(await direct.auth.signOut()).toEqual({ serverRevoked: false });
  expect(direct.engine.stats.requests).toEqual([]);
});

test("proxy mode: a transient failure on load leaves signedOut and the backoff retries initial", async () => {
  const env = fastEnv();
  const engine = fakeAuthEngine({ now: env.now });
  const proxy = memoryProxy(engine);
  const signed = engine.signInBody("ana@x.test");
  proxy.state.rt = signed.refreshToken;
  proxy.faults.push("network", "network", "network");
  const auth = createVitralAuth({ url: URL_BASE, storage: "memory", sync: false, locks: null, env, autoRefresh: false, transport: proxy.transport });
  cleanups.push(() => auth.dispose());
  expect((await auth.ready()).status).toBe("signedOut");
  await until(() => auth.getState().status === "signedIn", 3000, "initial retry");
  const st = auth.getState();
  expect(st.status === "signedIn" && st.sessionId).toBe(signed.sid);
  const bodies = proxy.calls.filter((c) => c.path === "/auth/token/refresh").map((c) => c.body);
  expect(bodies).toEqual([{ reuse: true }, { reuse: true }, { reuse: true }, { reuse: true }]);
});
