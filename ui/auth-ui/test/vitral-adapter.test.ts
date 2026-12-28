// The Vitral adapter on the wire: exact URL, method, body and credentials, direct and through
// the proxy; the engine-text → UI-code table; the pending store; `wrong_browser`.
import "./happy-dom";
import { afterEach, describe, expect, test } from "bun:test";
import { memoryStorage } from "../../../client/auth/storage";
import {
  MAGIC_TTL_MS,
  MAX_ENTRIES,
  OAUTH_TTL_MS,
  PENDING_PREFIX,
  browserPendingStore,
  memoryPendingStore,
  memoryStorageLike,
  type StorageLike,
} from "../src/adapters/pending";
import { createVitralAdapter, fromVitralError, vitralCapabilities } from "../src/adapters/vitral";
import type { AuthClient, MfaChallenge, PendingCode } from "../src/core/client";
import { VitralAuthError, createVitralAuth, createVitralProxyAuth, type VitralAuthClient } from "../src/vitral/auth-client";
import { CLAUDE_ISSUER, FAKE_TOTP, fakeVitralEngine } from "./fakes/vitral-engine";

const PASSWORD = "Test-Password-9";

type Sent = { url: string; method: string; body: unknown; credentials: RequestCredentials | undefined; authorization: string | null };

const disposers: (() => void)[] = [];
afterEach(() => {
  for (const d of disposers.splice(0)) d();
});

function setup(mode: "direct" | "proxy", o: { pending?: ReturnType<typeof memoryPendingStore> } = {}) {
  const engine = fakeVitralEngine(mode === "proxy" ? { proxyBasePath: "/api/vitral-auth" } : {});
  const sent: Sent[] = [];
  const f = (async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input);
    if (!url.endsWith("/auth/token/refresh")) {
      sent.push({
        url,
        method: init?.method ?? "GET",
        body: init?.body ? JSON.parse(String(init.body)) : undefined,
        credentials: init?.credentials,
        authorization: new Headers(init?.headers).get("authorization"),
      });
    }
    return engine.fetch(input, init);
  }) as typeof fetch;
  const auth: VitralAuthClient =
    mode === "proxy"
      ? createVitralProxyAuth({
          url: "http://vitral.test",
          basePath: "/api/vitral-auth",
          origin: "https://app.test",
          fetch: f,
          locks: null,
          leaseStorage: memoryStorage(),
          browser: true,
          sync: false,
          autoRefresh: false,
        })
      : createVitralAuth({ url: "http://vitral.test", fetch: f, storage: "memory", locks: null, sync: false, autoRefresh: false });
  disposers.push(() => auth.dispose());
  const pending = o.pending ?? memoryPendingStore();
  const client = createVitralAdapter({ auth, methods: ["password", "magic", "otp", "google", "github", "claude", "totp"], pending });
  return { engine, sent, auth, client, pending };
}

const BASES = { direct: "http://vitral.test", proxy: "https://app.test/api/vitral-auth" } as const;
const CREDENTIALS = { direct: "omit", proxy: "same-origin" } as const;

for (const mode of ["direct", "proxy"] as const) {
  describe(`wire: ${mode}`, () => {
    const base = BASES[mode];

    test("password sign-up → verify, sign-in, recovery: exact routes and bodies", async () => {
      const { engine, sent, client } = setup(mode);
      const up = await client.signUpWithPassword({ email: "ana@x.test", password: PASSWORD, name: "Ana" });
      if (!up.ok || up.value.status !== "verificationRequired" || up.value.pending.kind !== "code") throw new Error("sign-up");
      const code = engine.lastCode("ana@x.test", "verify_email")!;
      const verified = await client.verifyEmail({ pending: up.value.pending, code: code.code });
      expect(verified).toEqual({ ok: true, value: { status: "signedIn" } });
      await client.signOut();
      await client.signInWithPassword({ email: "ana@x.test", password: PASSWORD });
      const reset = await client.requestPasswordReset({ email: "ana@x.test" });
      if (!reset.ok || reset.value.kind !== "code") throw new Error("reset");
      const rcode = engine.lastCode("ana@x.test", "recovery")!;
      expect(await client.resetPassword({ pending: reset.value, code: rcode.code, newPassword: `${PASSWORD}-2` })).toEqual({ ok: true, value: undefined });

      const routes = sent.map((s) => [s.method, s.url.slice(base.length)]);
      expect(routes).toEqual([
        ["POST", "/auth/password/sign-up"],
        ["POST", "/auth/password/verify"],
        ["POST", "/auth/sign-out"],
        ["POST", "/auth/password/sign-in"],
        ["POST", "/auth/password/recovery"],
        ["POST", "/auth/password/recovery/complete"],
      ]);
      for (const s of sent) {
        expect(s.url.startsWith(`${base}/auth/`)).toBe(true);
        expect(s.credentials).toBe(CREDENTIALS[mode]);
      }
      // `name` is not sent: createUser receives `{ email }` only.
      expect(sent[0].body).toEqual({ email: "ana@x.test", password: PASSWORD });
      expect(sent[1].body).toEqual({ id: code.id, browserSecret: expect.any(String), code: code.code });
      expect(sent[3].body).toEqual({ email: "ana@x.test", password: PASSWORD });
      expect(sent[4].body).toEqual({ email: "ana@x.test" });
      expect(sent[5].body).toEqual({ id: rcode.id, browserSecret: expect.any(String), code: rcode.code, newPassword: `${PASSWORD}-2` });
      if (mode === "direct") expect(sent[2].authorization).toMatch(/^Bearer /);
    });

    test("email OTP, magic link, MFA and OAuth: exact routes and bodies", async () => {
      const { engine, sent, client, pending } = setup(mode);
      engine.seedUser({ email: "mfa@x.test", password: PASSWORD, mfa: true });
      const otp = await client.sendEmailSignIn({ email: "mfa@x.test", kind: "otp" });
      if (!otp.ok || otp.value.kind !== "code") throw new Error("otp");
      const otpCode = engine.lastCode("mfa@x.test", "otp")!;
      const done = await client.completeEmailSignIn({ pending: otp.value as PendingCode, code: otpCode.code });
      if (!done.ok || done.value.status !== "mfaRequired") throw new Error("otp mfa");
      const challenge: MfaChallenge = done.value.challenge;
      expect(await client.verifyMfa({ challenge, method: "totp", code: FAKE_TOTP })).toEqual({ ok: true, value: { status: "signedIn" } });

      const magic = await client.sendEmailSignIn({ email: "mfa@x.test", kind: "magic" });
      expect(magic).toEqual({ ok: true, value: expect.objectContaining({ kind: "link" }) });
      const link = engine.lastCode("mfa@x.test", "magic")!;
      expect(pending.readMagic(link.id)).toEqual(expect.any(String));
      const viaLink = await client.completeEmailSignIn({ link: { id: link.id, code: link.code } });
      if (!viaLink.ok || viaLink.value.status !== "mfaRequired") throw new Error("magic mfa");
      expect(pending.readMagic(link.id)).toBeNull();
      expect(await client.verifyMfa({ challenge: viaLink.value.challenge, method: "backup_code", code: "ABCDEFGH23" })).toEqual({
        ok: true,
        value: { status: "signedIn" },
      });

      const start = await client.startOAuth({ provider: "github" });
      if (!start.ok) throw new Error("oauth start");
      const state = new URL(start.value.redirectTo).searchParams.get("state")!;
      const cb = await client.completeOAuth({ provider: "github", params: { code: "octo", state } });
      expect(cb).toEqual({ ok: true, value: { status: "signedIn" } });

      // The auth client closes the session it replaces (best-effort sign-out) when a new one lands.
      expect(sent.map((s) => s.url.slice(base.length))).toEqual([
        "/auth/email/otp",
        "/auth/email/otp/complete",
        "/auth/totp/verify",
        "/auth/email/magic",
        "/auth/email/magic/complete",
        "/auth/totp/verify",
        "/auth/sign-out",
        "/auth/oauth/github/start",
        "/auth/oauth/github/callback",
        "/auth/sign-out",
      ]);
      sent.splice(0, sent.length, ...sent.filter((s) => !s.url.endsWith("/auth/sign-out")));
      expect(sent[0].body).toEqual({ email: "mfa@x.test" });
      expect(sent[1].body).toEqual({ id: otpCode.id, browserSecret: expect.any(String), code: otpCode.code });
      expect(sent[2].body).toEqual({ id: expect.any(String), mfaToken: expect.any(String), code: FAKE_TOTP });
      expect(sent[4].body).toEqual({ id: link.id, browserSecret: expect.any(String), code: link.code });
      expect(sent[5].body).toEqual({ id: expect.any(String), mfaToken: expect.any(String), backupCode: "ABCDEFGH23" });
      expect(sent[6].body).toEqual({});
      expect(sent[7].body).toEqual({ code: "octo", state, codeVerifier: expect.any(String), nonce: expect.any(String) });
      for (const s of sent) expect(s.credentials).toBe(CREDENTIALS[mode]);
    });

    test("OAuth: the iss of the redirect is sent for Claude and for no other provider", async () => {
      const { sent, client } = setup(mode);
      for (const provider of ["claude", "google", "github"] as const) {
        const start = await client.startOAuth({ provider });
        if (!start.ok) throw new Error("oauth start");
        const state = new URL(start.value.redirectTo).searchParams.get("state")!;
        const params = { code: "c", state, iss: CLAUDE_ISSUER };
        expect(await client.completeOAuth({ provider, params })).toEqual({ ok: true, value: { status: "signedIn" } });
        const call = sent.find((s) => s.url === `${base}/auth/oauth/${provider}/callback`)!;
        const body = { code: "c", state, codeVerifier: expect.any(String), nonce: expect.any(String) };
        expect(call.body).toEqual(provider === "claude" ? { ...body, iss: CLAUDE_ISSUER } : body);
      }
    });

    test("OAuth: a Claude redirect without iss, or with another one, is oauth_failed", async () => {
      const { client } = setup(mode);
      for (const extra of [{}, { iss: "https://auth.claude.com" }]) {
        const start = await client.startOAuth({ provider: "claude" });
        if (!start.ok) throw new Error("oauth start");
        const state = new URL(start.value.redirectTo).searchParams.get("state")!;
        const r = await client.completeOAuth({ provider: "claude", params: { code: "c", state, ...extra } });
        expect(r).toMatchObject({ ok: false, error: { code: "oauth_failed" } });
      }
    });
  });
}

describe("engine text → UI code", () => {
  const rows: [number, string, string][] = [
    [401, "incorrect email or password", "invalid_credentials"],
    [400, "incorrect password", "invalid_credentials"],
    [400, "invalid email", "invalid_email"],
    [400, "password too short", "password_too_short"],
    [400, "password too long", "password_too_long"],
    [400, "invalid code", "invalid_code"],
    [409, "this email is already registered", "email_taken"],
    [401, "NOT_LOGGED_IN", "account_disabled"],
    [409, "too many sessions", "session_limit"],
    [409, "too many outstanding refresh tokens", "session_limit"],
    [400, "native auth is off", "method_unavailable"],
    [400, "method unavailable", "method_unavailable"],
    [400, "oauth is not configured", "method_unavailable"],
    [400, "passkey is not configured", "method_unavailable"],
    [400, "createUser is required", "misconfigured"],
    [400, "sendEmail is required", "misconfigured"],
    [400, "createUser must be an internalMutation", "misconfigured"],
    [400, "sendEmail must be an internalAction", "misconfigured"],
    [400, "sendEmail does not accept the arguments", "misconfigured"],
    [403, "origin not allowed", "misconfigured"],
    [400, "email not verified", "provider_email_unverified"],
    [409, "this account is already linked", "account_conflict"],
    [409, "could not link the account", "account_conflict"],
    [400, "invalid state", "oauth_failed"],
    [400, "invalid pkce", "oauth_failed"],
    [400, "invalid nonce", "oauth_failed"],
    [400, "provider unavailable", "oauth_failed"],
    [400, "request expired", "expired"],
    [400, "could not store the password", "unknown"],
    [400, "invalid json", "unknown"],
    [413, "the body exceeds the limit", "unknown"],
    [400, "invalid data", "unknown"],
    [409, "duplicate challenge (23505)", "unknown"],
    [500, "internal error", "unknown"],
    [400, "a factor is already active", "unknown"],
    [401, "reauthentication required", "unknown"],
    [400, "too many passkeys", "unknown"],
  ];
  for (const [status, text, code] of rows) {
    test(`${status} ${text} → ${code}`, async () => {
      const { engine, client } = setup("direct");
      engine.inject({ status, error: text });
      const r = await client.signInWithPassword({ email: "a@x.test", password: PASSWORD });
      expect(r.ok).toBe(false);
      if (!r.ok) expect(r.error.code).toBe(code as never);
    });
  }

  test("429 keeps Retry-After; an unmapped 400 is unknown with the server text as detail", async () => {
    const { engine, client } = setup("direct");
    engine.inject({ status: 429, error: "too many attempts", retryAfter: 17 });
    expect(await client.signInWithPassword({ email: "a@x.test", password: PASSWORD })).toEqual({
      ok: false,
      error: { code: "rate_limited", retryAfterSeconds: 17, detail: "rate_limited" },
    });
    engine.inject({ status: 400, error: "sign-up rejected by the app" });
    expect(await client.signUpWithPassword({ email: "a@x.test", password: PASSWORD })).toEqual({
      ok: false,
      error: { code: "unknown", detail: "sign-up rejected by the app" },
    });
  });

  test("NOT_LOGGED_IN after a credential is account_disabled; on a bearer route it is not_signed_in", async () => {
    const { engine, client } = setup("direct");
    engine.seedUser({ email: "off@x.test", password: PASSWORD, disabled: true });
    const r = await client.signInWithPassword({ email: "off@x.test", password: PASSWORD });
    expect(r).toEqual({ ok: false, error: { code: "account_disabled", detail: "not_logged_in" } });
    const bearer = fromVitralError(new VitralAuthError("not_logged_in", "NOT_LOGGED_IN", { status: 401 }), "bearer");
    expect(bearer).toEqual({ ok: false, error: { code: "not_signed_in", detail: "not_logged_in" } });
    for (const c1 of ["invalid_token", "missing_token", "session_not_found", "invalid_refresh", "session_inactive"] as const) {
      expect(fromVitralError(new VitralAuthError(c1, "x"))).toEqual({ ok: false, error: { code: "not_signed_in", detail: c1 } });
    }
    expect(fromVitralError(new VitralAuthError("timeout", "x"))).toEqual({ ok: false, error: { code: "network", detail: "timeout" } });
    expect(fromVitralError(new TypeError("boom"))).toEqual({ ok: false, error: { code: "unknown", detail: "unexpected" } });
  });

  test("a secret echoed by the server never reaches detail", async () => {
    const { engine, client } = setup("direct");
    engine.inject({ status: 400, error: `received ${PASSWORD}` });
    const r = await client.signInWithPassword({ email: "a@x.test", password: PASSWORD });
    expect(JSON.stringify(r)).not.toContain(PASSWORD);
  });
});

describe("OAuth and magic link state", () => {
  test("OAuth: one shot, unknown state and provider error are oauth_failed without a request", async () => {
    const { sent, client } = setup("direct");
    const start = await client.startOAuth({ provider: "google" });
    if (!start.ok) throw new Error("start");
    const state = new URL(start.value.redirectTo).searchParams.get("state")!;
    const before = sent.length;
    expect(await client.completeOAuth({ provider: "google", params: { code: "c", state: "other" } })).toEqual({
      ok: false,
      error: { code: "oauth_failed", detail: "unknown state" },
    });
    expect(await client.completeOAuth({ provider: "google", params: { error: "access_denied", state } })).toEqual({
      ok: false,
      error: { code: "oauth_failed", detail: "provider error" },
    });
    // The provider error consumed the entry: the same state no longer works.
    expect(await client.completeOAuth({ provider: "google", params: { code: "c", state } })).toEqual({
      ok: false,
      error: { code: "oauth_failed", detail: "unknown state" },
    });
    expect(sent.length).toBe(before);

    const again = await client.startOAuth({ provider: "github" });
    if (!again.ok) throw new Error("start");
    const s2 = new URL(again.value.redirectTo).searchParams.get("state")!;
    expect(await client.completeOAuth({ provider: "google", params: { code: "c", state: s2 } })).toEqual({
      ok: false,
      error: { code: "oauth_failed", detail: "provider mismatch" },
    });
  });

  test("magic link: wrong_browser without the secret; kept on a wrong code; deleted on success", async () => {
    const { engine, client, pending } = setup("direct");
    engine.seedUser({ email: "ana@x.test", password: PASSWORD });
    await client.sendEmailSignIn({ email: "ana@x.test", kind: "magic" });
    const link = engine.lastCode("ana@x.test", "magic")!;

    const other = setup("direct", { pending: memoryPendingStore() });
    expect(await other.client.completeEmailSignIn({ link: { id: link.id, code: link.code } })).toEqual({
      ok: false,
      error: { code: "wrong_browser" },
    });

    const wrong = link.code === "00000000" ? "11111111" : "00000000";
    const bad = await client.completeEmailSignIn({ link: { id: link.id, code: wrong } });
    expect(bad).toEqual({ ok: false, error: { code: "invalid_code", detail: "invalid_code" } });
    expect(pending.readMagic(link.id)).not.toBeNull();

    expect(await client.completeEmailSignIn({ link: { id: link.id } })).toEqual({
      ok: false,
      error: { code: "invalid_code", detail: "link without id or code" },
    });
    expect(await client.completeEmailSignIn({ link: { id: link.id, code: link.code } })).toEqual({ ok: true, value: { status: "signedIn" } });
    expect(pending.readMagic(link.id)).toBeNull();
  });

  test("a pending value from another flow, or a forged one, is expired without a request", async () => {
    const { client, sent } = setup("direct");
    const reset = await client.requestPasswordReset({ email: "nobody@x.test" });
    if (!reset.ok || reset.value.kind !== "code") throw new Error("reset");
    const before = sent.length;
    expect(await client.verifyEmail({ pending: reset.value, code: "12345678" })).toEqual({
      ok: false,
      error: { code: "expired", detail: "unknown pending" },
    });
    expect(await client.verifyMfa({ challenge: { methods: ["totp"], handle: {} }, method: "totp", code: "123456" })).toEqual({
      ok: false,
      error: { code: "expired", detail: "unknown challenge" },
    });
    expect(sent.length).toBe(before);
  });

  test("capabilities follow methods", () => {
    expect(vitralCapabilities(["password"])).toMatchObject({
      password: true,
      magicLink: false,
      emailOtp: false,
      oauth: [],
      recovery: "code",
      signUp: { name: "hidden" },
      resendVerification: false,
      emailCodeLength: 8,
      passwordPolicy: { minLength: 10 },
      mfa: { totp: true, backupCode: true },
    });
    expect(vitralCapabilities(["claude", "google"]).oauth).toEqual(["google", "claude"]);
    expect(vitralCapabilities(["magic", "otp", "github"])).toMatchObject({ password: false, magicLink: "app", emailOtp: true, oauth: ["github"], recovery: false });
  });

  test("resend and reset-by-token are method_unavailable", async () => {
    const { client } = setup("direct");
    expect((await client.resendVerification({ email: "a@x.test" })).ok).toBe(false);
    expect(await client.resetPassword({ token: "t", newPassword: PASSWORD })).toEqual({
      ok: false,
      error: { code: "method_unavailable", detail: "reset by link" },
    });
  });
});

describe("pending store", () => {
  function clock(start = 1_000_000) {
    let t = start;
    return { now: () => t, advance: (ms: number) => (t += ms) };
  }

  test("OAuth: sessionStorage, 10 minutes, one shot", () => {
    const c = clock();
    const session = memoryStorageLike();
    const local = memoryStorageLike();
    const store = browserPendingStore({ session, local, now: c.now });
    store.saveOAuth("st1", { provider: "google", nonce: "n", codeVerifier: "v" });
    expect(session.getItem(`${PENDING_PREFIX}oauth:st1`)).not.toBeNull();
    expect(local.length).toBe(0);
    expect(store.takeOAuth("st1")).toEqual({ provider: "google", nonce: "n", codeVerifier: "v" });
    expect(store.takeOAuth("st1")).toBeNull();
    store.saveOAuth("st2", { provider: "github", nonce: "n", codeVerifier: "v" });
    c.advance(OAUTH_TTL_MS);
    expect(store.takeOAuth("st2")).toBeNull();
    expect(session.length).toBe(0);
  });

  test("magic: localStorage, 1 hour, swept on save, at most MAX_ENTRIES", () => {
    const c = clock();
    const local = memoryStorageLike();
    const store = browserPendingStore({ session: memoryStorageLike(), local, now: c.now });
    store.saveMagic("old", "s-old");
    c.advance(MAGIC_TTL_MS - 1);
    expect(store.readMagic("old")).toBe("s-old");
    c.advance(1);
    expect(store.readMagic("old")).toBeNull();
    store.saveMagic("a", "s-a");
    c.advance(1);
    c.advance(MAGIC_TTL_MS);
    // Expired "a" is swept by the next save even though nobody read it.
    store.saveMagic("b", "s-b");
    expect(local.getItem(`${PENDING_PREFIX}magic:a`)).toBeNull();
    for (let i = 0; i < MAX_ENTRIES + 2; i += 1) {
      c.advance(1);
      store.saveMagic(`m${i}`, `s${i}`);
    }
    expect(local.length).toBe(MAX_ENTRIES);
    expect(store.readMagic("b")).toBeNull();
    expect(store.readMagic(`m${MAX_ENTRIES + 1}`)).toBe(`s${MAX_ENTRIES + 1}`);
    // Foreign keys are not touched; corrupt entries are dropped.
    local.setItem("someone-else", "x");
    local.setItem(`${PENDING_PREFIX}magic:bad`, "{not json");
    store.saveMagic("z", "s-z");
    expect(local.getItem("someone-else")).toBe("x");
    expect(local.getItem(`${PENDING_PREFIX}magic:bad`)).toBeNull();
  });

  test("storage that throws falls back to memory", () => {
    const broken: StorageLike = {
      get length(): number {
        throw new Error("SecurityError");
      },
      key: () => {
        throw new Error("SecurityError");
      },
      getItem: () => {
        throw new Error("SecurityError");
      },
      setItem: () => {
        throw new Error("QuotaExceededError");
      },
      removeItem: () => {
        throw new Error("SecurityError");
      },
    };
    const store = browserPendingStore({ session: broken, local: broken });
    store.saveMagic("id", "secret");
    expect(store.readMagic("id")).toBe("secret");
    store.saveOAuth("st", { provider: "github", nonce: "n", codeVerifier: "v" });
    expect(store.takeOAuth("st")?.provider).toBe("github");
    // No storage at all also works.
    const none = browserPendingStore({ session: null, local: null });
    none.saveMagic("x", "y");
    expect(none.readMagic("x")).toBe("y");
  });

  test("the default store uses the page's sessionStorage and localStorage, and never stores a code", async () => {
    globalThis.localStorage?.clear();
    globalThis.sessionStorage?.clear();
    const engine = fakeVitralEngine();
    const auth = createVitralAuth({ url: "http://vitral.test", fetch: engine.fetch, storage: "memory", locks: null, sync: false, autoRefresh: false });
    disposers.push(() => auth.dispose());
    const client: AuthClient = createVitralAdapter({ auth, methods: ["magic", "google"] });
    engine.seedUser({ email: "ana@x.test", password: PASSWORD });
    await client.sendEmailSignIn({ email: "ana@x.test", kind: "magic" });
    await client.startOAuth({ provider: "google" });
    const link = engine.lastCode("ana@x.test", "magic")!;
    const localDump = JSON.stringify({ ...globalThis.localStorage });
    const sessionDump = JSON.stringify({ ...globalThis.sessionStorage });
    expect(localDump).toContain(`${PENDING_PREFIX}magic:${link.id}`);
    expect(localDump).not.toContain(link.code);
    expect(sessionDump).toContain(`${PENDING_PREFIX}oauth:`);
    expect(localDump).not.toContain("oauth:");
    globalThis.localStorage?.clear();
    globalThis.sessionStorage?.clear();
  });
});
