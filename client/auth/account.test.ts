// Account summary, TOTP and passkey wrappers, and how a step-up token is adopted: direct mode here, and
// the same calls through the proxy handler at the end.
import { afterEach, expect, test } from "bun:test";
import { createVitralAuth, type VitralAuthClient } from "./auth";
import { VitralAuthError } from "./errors";
import { createVitralProxyAuth } from "./proxy";
import { createVitralAuthServer } from "./server/index";
import { memoryStorage } from "./storage";
import { cookieJar } from "./test/cookies";
import {
  NAMESPACE,
  TOTP_CODE,
  TOTP_SECRET,
  URL_BASE,
  fakeAuthEngine,
  manualEnv,
  setupTabs,
  signInAll,
  unsignedJwt,
  until,
} from "./test/fakes";

const cleanups: (() => void)[] = [];
afterEach(() => {
  for (const c of cleanups.splice(0)) c();
});

const EMAIL = "ana@x.test";
const CREDENTIAL = { id: "Y3JlZA", rawId: "Y3JlZA", type: "public-key", response: {} };
const ELEVEN_MINUTES = 11 * 60_000;

async function direct() {
  const env = manualEnv();
  const engine = fakeAuthEngine({ now: env.now });
  const storage = memoryStorage();
  const auth = createVitralAuth({ url: URL_BASE, storage, sync: false, locks: null, fetch: engine.fetch, env, autoRefresh: false });
  cleanups.push(() => auth.dispose());
  const body = engine.signInBody(EMAIL);
  await auth.acceptSignInResponse(body);
  const record = () => JSON.parse(storage.get(NAMESPACE)!) as { accessToken: string; refreshToken: string | null; sessionId: string; expiresAt: number };
  return { env, engine, auth, sid: body.sid, record };
}

/** The browser client against the real proxy handler, which talks to the fake engine. */
async function proxied() {
  const app = "https://app.test";
  const env = manualEnv();
  const engine = fakeAuthEngine({ now: env.now });
  const server = createVitralAuthServer({
    engineUrl: "http://engine.test",
    audience: "fake",
    appOrigins: [app],
    basePath: "/api/auth",
    clientIp: "none",
    fetch: engine.fetch,
    now: env.now,
  });
  const jar = cookieJar();
  const browserFetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
    const headers = new Headers(init?.headers);
    headers.set("origin", app);
    headers.set("sec-fetch-site", "same-origin");
    const cookie = jar.header();
    if (cookie) headers.set("cookie", cookie);
    const req = new Request(String(input), { method: init?.method, headers, body: init?.body });
    const res = req.method === "GET" ? await server.GET(req) : await server.POST(req);
    jar.apply(res);
    return res;
  }) as typeof fetch;
  const auth = createVitralProxyAuth({
    url: URL_BASE,
    origin: app,
    basePath: "/api/auth",
    browser: true,
    sync: false,
    locks: null,
    fetch: browserFetch,
    env,
    autoRefresh: false,
  });
  cleanups.push(() => auth.dispose());
  await auth.ready();
  await auth.signIn.password({ email: EMAIL, password: "test-password-1" });
  return { env, engine, auth, jar };
}

function signedIn(auth: VitralAuthClient) {
  const state = auth.getState();
  if (state.status !== "signedIn") throw new Error("not signed in");
  return state;
}

async function codeOf(p: Promise<unknown>): Promise<string> {
  try {
    await p;
  } catch (error) {
    if (error instanceof VitralAuthError) return error.code;
    throw error;
  }
  return "ok";
}

/** What the bearer of the last request to `path` was. */
function bearerTo(engine: ReturnType<typeof fakeAuthEngine>, path: string): string | undefined {
  const sent = engine.stats.headers.filter((h) => h.path === path).at(-1);
  return sent?.headers.find(([name]) => name === "authorization")?.[1].slice("Bearer ".length);
}

for (const [mode, open] of [["direct", direct], ["proxy", proxied]] as const) {
  test(`${mode}: account summary, TOTP and passkeys from end to end`, async () => {
    const { auth, engine } = await open();
    expect(await auth.getAccount()).toEqual({
      userId: `u-${EMAIL}`,
      email: EMAIL,
      emailVerified: true,
      hasPassword: true,
      totpEnabled: false,
      passkeyCount: 0,
      providers: [],
    });

    expect(await auth.totp.enroll()).toEqual({ secret: TOTP_SECRET, otpauthUri: expect.stringContaining("otpauth://totp/") });
    expect(await codeOf(auth.totp.completeEnrollment({ code: "000000" }))).toBe("invalid_code");
    expect(await auth.totp.completeEnrollment({ code: TOTP_CODE })).toEqual({ backupCodes: ["backup-1", "backup-2"] });
    expect(await codeOf(auth.totp.enroll())).toBe("factor_active");
    expect((await auth.getAccount()).totpEnabled).toBe(true);
    expect(await auth.totp.regenerateBackupCodes({ code: TOTP_CODE })).toEqual({ backupCodes: ["backup-3", "backup-4"] });
    await auth.totp.remove({ backupCode: "backup-1" });
    expect(engine.stats.bodies.at(-1)).toEqual({ path: "/auth/totp/remove", body: { backupCode: "backup-1" } });
    expect((await auth.getAccount()).totpEnabled).toBe(false);

    const start = await auth.passkeys.registerStart();
    expect(start.publicKey.challenge).toBe("Y2hhbGxlbmdl");
    const key = await auth.passkeys.registerComplete({ id: start.id, credential: CREDENTIAL, name: "Laptop" });
    expect(key).toEqual({ id: expect.any(String), name: "Laptop" });
    expect(await auth.passkeys.rename({ id: key.id, name: "Old laptop" })).toEqual({ id: key.id, name: "Old laptop" });
    expect(await auth.passkeys.list()).toEqual([
      { id: key.id, name: "Old laptop", transports: ["internal"], createdAt: expect.any(String), credentialId: "Y3JlZA" },
    ]);
    await auth.passkeys.remove({ id: key.id });
    expect(await auth.passkeys.list()).toEqual([]);

    // Without a name the field is not sent: the engine picks the default.
    const again = await auth.passkeys.registerStart();
    await auth.passkeys.registerComplete({ id: again.id, credential: CREDENTIAL });
    expect(engine.stats.bodies.at(-1)!.body).toEqual({ id: again.id, credential: CREDENTIAL });
  });

  test(`${mode}: an old session needs a step-up, and the next call uses the new token`, async () => {
    const { auth, env, engine } = await open();
    await auth.totp.enroll();
    await auth.totp.completeEnrollment({ code: TOTP_CODE });
    const { id } = await auth.passkeys.registerStart();
    await auth.passkeys.registerComplete({ id, credential: CREDENTIAL });
    const sid = signedIn(auth).sessionId;

    for (const kind of ["totp", "passkey"] as const) {
      env.advance(ELEVEN_MINUTES);
      expect(await codeOf(auth.passkeys.registerStart())).toBe("reauth_required");
      expect(signedIn(auth).authTime).toBeUndefined();
      if (kind === "totp") await auth.totp.stepUp({ code: TOTP_CODE });
      else {
        const step = await auth.passkeys.stepUpStart();
        expect(engine.stats.bodies.at(-1)!.body).toEqual({ stepUp: true });
        await auth.passkeys.stepUpComplete({ id: step.id, credential: CREDENTIAL });
      }
      expect(signedIn(auth)).toMatchObject({ sessionId: sid, amr: [kind], authTime: Math.floor(env.now() / 1000) });
      const refreshes = engine.stats.refreshCalls;
      await auth.passkeys.registerStart();
      expect(bearerTo(engine, "/auth/passkey/register/start")).toBe((await auth.fetchAccessToken())!);
      expect(engine.stats.refreshCalls).toBe(refreshes);
    }
    expect(engine.stats.revocations).toBe(0);
  });
}

test("a step-up keeps the refresh token, and the next refresh still works", async () => {
  const { auth, env, engine, record, sid } = await direct();
  const before = record();
  env.advance(30_000);
  await auth.acceptStepUpResponse({ accessToken: engine.stepUpToken(sid, "totp") });
  const after = record();
  expect(after.refreshToken).toBe(before.refreshToken);
  expect(after.sessionId).toBe(sid);
  expect(after.accessToken).not.toBe(before.accessToken);
  expect(after.expiresAt).toBe(before.expiresAt + 30_000);
  env.advance(ELEVEN_MINUTES);
  expect(await auth.fetchAccessToken()).not.toBeNull();
  expect(engine.stats.presented).toEqual([before.refreshToken!]);
  expect(engine.stats.revocations).toBe(0);
  // The refresh drops the proof.
  expect(signedIn(auth).authTime).toBeUndefined();
});

test("a step-up never switches the user or the session, and never adopts a refresh token", async () => {
  const { auth, env, engine, record, sid } = await direct();
  const before = record();
  const state = auth.getState();
  const iat = Math.floor(env.now() / 1000);
  const token = (claims: Record<string, unknown>) =>
    unsignedJwt({ iss: "vitral-fake", sub: `u-${EMAIL}`, sid, iat, exp: iat + 300, ...claims });

  const other = engine.signInBody("other@x.test");
  const sameUser = engine.signInBody(EMAIL);
  for (const body of [
    { accessToken: other.accessToken, refreshToken: other.refreshToken },
    { accessToken: sameUser.accessToken },
    { accessToken: token({ sub: "u-other" }) },
    { accessToken: token({ sid: "s-other" }) },
    { accessToken: token({ iss: "someone-else" }) },
  ]) {
    expect(await codeOf(auth.acceptStepUpResponse(body))).toBe("session_inactive");
  }
  for (const body of [null, {}, [], { accessToken: "x" }, { mfaRequired: true, id: "a", mfaToken: "b" }, { accessToken: token({ sid: undefined }) }]) {
    expect(await codeOf(auth.acceptStepUpResponse(body))).toBe("internal");
  }
  expect(record()).toEqual(before);
  expect(auth.getState()).toEqual(state);
  expect(engine.stats.signOuts).toBe(0);

  await auth.acceptStepUpResponse({ accessToken: token({ amr: ["totp"] }), refreshToken: "planted" });
  expect(record().refreshToken).toBe(before.refreshToken);
});

test("a step-up that answers after a sign-out leaves the tab signed out", async () => {
  const { auth, engine, sid } = await direct();
  const accessToken = engine.stepUpToken(sid, "totp");
  await auth.signOut();
  expect(await codeOf(auth.acceptStepUpResponse({ accessToken }))).toBe("not_logged_in");
  expect(auth.getState()).toEqual({ status: "signedOut" });
  expect(await auth.fetchAccessToken()).toBeNull();
});

test("direct mode: the other tabs adopt the step-up token without a request", async () => {
  const setup = setupTabs(2);
  cleanups.push(() => setup.dispose());
  const { sid } = await signInAll(setup);
  const [a, b] = setup.tabs;
  const accessToken = setup.engine.stepUpToken(sid, "totp");
  await a.acceptStepUpResponse({ accessToken });
  await until(() => signedIn(b).amr?.[0] === "totp", 3000, "the other tab");
  expect(await b.fetchAccessToken()).toBe(accessToken);
  expect(setup.engine.stats.refreshCalls).toBe(0);
});

test("proxy mode: the step-up swaps the access cookie, and no refresh token reaches the browser", async () => {
  const { auth, engine, jar } = await proxied();
  await auth.totp.enroll();
  await auth.totp.completeEnrollment({ code: TOTP_CODE });
  const refreshCookie = jar.get("__Host-vitral-refresh");
  await auth.totp.stepUp({ code: TOTP_CODE });
  const token = await auth.fetchAccessToken();
  expect(jar.get("__Host-vitral-access")).toBe(token!);
  expect(jar.get("__Host-vitral-refresh")).toBe(refreshCookie);
  expect(signedIn(auth).amr).toEqual(["totp"]);
  expect(engine.stats.refreshCalls).toBe(0);
});

test("answers with another shape are internal errors", async () => {
  const env = manualEnv();
  const engine = fakeAuthEngine({ now: env.now });
  let answer: unknown = {};
  const auth = createVitralAuth({
    url: URL_BASE,
    storage: "memory",
    sync: false,
    locks: null,
    fetch: (async () => new Response(JSON.stringify(answer))) as unknown as typeof fetch,
    env,
    autoRefresh: false,
  });
  cleanups.push(() => auth.dispose());
  await auth.acceptSignInResponse(engine.signInBody(EMAIL));
  const calls: Record<string, () => Promise<unknown>> = {
    getAccount: () => auth.getAccount(),
    enroll: () => auth.totp.enroll(),
    completeEnrollment: () => auth.totp.completeEnrollment({ code: "1" }),
    regenerateBackupCodes: () => auth.totp.regenerateBackupCodes({ code: "1" }),
    stepUp: () => auth.totp.stepUp({ code: "1" }),
    registerStart: () => auth.passkeys.registerStart(),
    registerComplete: () => auth.passkeys.registerComplete({ id: "a", credential: {} }),
    stepUpStart: () => auth.passkeys.stepUpStart(),
    stepUpComplete: () => auth.passkeys.stepUpComplete({ id: "a", credential: {} }),
    list: () => auth.passkeys.list(),
    rename: () => auth.passkeys.rename({ id: "a", name: "b" }),
  };
  for (const body of [{}, null, { passkeys: [{}] }, { backupCodes: [1] }, { id: "a", publicKey: "x" }]) {
    answer = body;
    for (const [name, call] of Object.entries(calls)) expect({ name, code: await codeOf(call()) }).toEqual({ name, code: "internal" });
  }
});
