// The magic link, email code, and OAuth wrappers (C1b-min), with a fake transport.
import { afterEach, expect, test } from "bun:test";
import { createVitralAuth, type VitralAuthClient } from "./auth";
import { VitralAuthError } from "./errors";
import { memoryStorage, type TokenStorage } from "./storage";
import type { SyncChannel, SyncMessage } from "./sync";
import type { AuthRequest, AuthResponse, AuthTransport } from "./transport";
import { NAMESPACE, URL_BASE, manualEnv, unsignedJwt } from "./test/fakes";

const cleanups: (() => void)[] = [];
afterEach(() => {
  for (const c of cleanups.splice(0)) c();
});

type Reply = AuthResponse | ((req: AuthRequest) => AuthResponse);

function stubTransport(replies: Record<string, Reply>) {
  const sent: AuthRequest[] = [];
  const transport: AuthTransport = {
    refreshTokenInJs: true,
    async send(req) {
      sent.push(req);
      const reply = replies[req.path];
      if (!reply) return { status: 404, body: { error: "does not exist" } };
      return typeof reply === "function" ? reply(req) : reply;
    },
  };
  return { transport, sent };
}

function recordingSync() {
  const posted: SyncMessage[] = [];
  const channel: SyncChannel = {
    post: (m) => posted.push(m),
    subscribe: () => () => undefined,
    close: () => undefined,
  };
  return { channel, posted };
}

function setup(replies: Record<string, Reply>) {
  const env = manualEnv();
  const { transport, sent } = stubTransport(replies);
  const { channel, posted } = recordingSync();
  const storage: TokenStorage = memoryStorage();
  const auth: VitralAuthClient = createVitralAuth({ url: URL_BASE, storage, transport, sync: channel, locks: null, env, autoRefresh: false });
  cleanups.push(() => auth.dispose());
  const now = Math.floor(env.now() / 1000);
  const tokens = (sid: string) => ({
    accessToken: unsignedJwt({ iss: "i", sub: "u1", sid, iat: now, exp: now + 300 }),
    refreshToken: `rt_${sid}`,
  });
  return { auth, sent, posted, storage, tokens };
}

const CHALLENGE = { message: "check your email", id: "ch1", browserSecret: "bs-secret-123" };

test("email.start: path per kind, body with only the email, returns id and browserSecret", async () => {
  const { auth, sent } = setup({
    "/auth/email/magic": { status: 200, body: CHALLENGE },
    "/auth/email/otp": { status: 200, body: CHALLENGE },
  });
  expect(await auth.email.start({ email: "a@x.test", kind: "magic" })).toEqual({ id: "ch1", browserSecret: "bs-secret-123" });
  expect(await auth.email.start({ email: "a@x.test", kind: "otp" })).toEqual({ id: "ch1", browserSecret: "bs-secret-123" });
  expect(sent.map((r) => [r.method, r.path, r.body, r.accessToken])).toEqual([
    ["POST", "/auth/email/magic", { email: "a@x.test" }, undefined],
    ["POST", "/auth/email/otp", { email: "a@x.test" }, undefined],
  ]);
});

test("email.complete: with tokens it writes the record under the lock and broadcasts signedIn", async () => {
  const s = setup({});
  const body = s.tokens("s-otp");
  const { auth, sent, posted, storage } = setup({ "/auth/email/otp/complete": { status: 200, body } });
  s.auth.dispose();
  const result = await auth.email.complete({ id: "ch1", browserSecret: "bs-secret-123", code: "12345678", kind: "otp" });
  expect(result.status).toBe("signedIn");
  expect(auth.getState()).toMatchObject({ status: "signedIn", sessionId: "s-otp", userId: "u1" });
  expect(sent[0]).toMatchObject({
    method: "POST",
    path: "/auth/email/otp/complete",
    body: { id: "ch1", browserSecret: "bs-secret-123", code: "12345678" },
  });
  expect(JSON.parse(storage.get(NAMESPACE)!)).toMatchObject({ sessionId: "s-otp", refreshToken: "rt_s-otp" });
  expect(posted.map((m) => [m.kind, m.sessionId])).toEqual([["signedIn", "s-otp"]]);
});

test("email.complete and oauth.callback: an MFA challenge passes through as-is and nothing is written", async () => {
  const mfa = { status: 200, body: { mfaRequired: true, id: "m1", mfaToken: "mfa-tok" } };
  const { auth, posted, storage } = setup({ "/auth/email/magic/complete": mfa, "/auth/oauth/github/callback": mfa });
  expect(await auth.email.complete({ id: "c", browserSecret: "b", code: "12345678", kind: "magic" })).toEqual({
    status: "mfaRequired",
    challenge: { id: "m1", mfaToken: "mfa-tok" },
  });
  expect(
    await auth.oauth.callback({ provider: "github", code: "gh-code", state: "st", codeVerifier: "ver", nonce: "no" }),
  ).toEqual({ status: "mfaRequired", challenge: { id: "m1", mfaToken: "mfa-tok" } });
  expect(storage.get(NAMESPACE)).toBeNull();
  expect(posted).toEqual([]);
  expect(auth.getState()).toEqual({ status: "signedOut" });
});

test("signUp.password and recovery.start: botToken goes in the body only when given, and its errors have codes", async () => {
  const { auth, sent } = setup({
    "/auth/password/sign-up": { status: 200, body: CHALLENGE },
    "/auth/password/recovery": { status: 200, body: CHALLENGE },
  });
  await auth.signUp.password({ email: "a@x.test", password: "pw-1" });
  await auth.signUp.password({ email: "a@x.test", password: "pw-1", botToken: undefined });
  await auth.signUp.password({ email: "a@x.test", password: "pw-1", botToken: "tok-1" });
  await auth.recovery.start({ email: "a@x.test" });
  await auth.recovery.start({ email: "a@x.test", botToken: "tok-2" });
  expect(sent.map((r) => [r.path, r.body])).toEqual([
    ["/auth/password/sign-up", { email: "a@x.test", password: "pw-1" }],
    ["/auth/password/sign-up", { email: "a@x.test", password: "pw-1" }],
    ["/auth/password/sign-up", { email: "a@x.test", password: "pw-1", botToken: "tok-1" }],
    ["/auth/password/recovery", { email: "a@x.test" }],
    ["/auth/password/recovery", { email: "a@x.test", botToken: "tok-2" }],
  ]);
  for (const [status, error, code] of [
    [400, "bot check required", "bot_check_required"],
    [403, "bot check failed", "bot_check_failed"],
    [503, "bot check unavailable", "bot_check_unavailable"],
  ] as const) {
    const failing = setup({ "/auth/password/recovery": { status, body: { error } } });
    const err = await failing.auth.recovery.start({ email: "a@x.test" }).catch((e: unknown) => e);
    expect(err).toBeInstanceOf(VitralAuthError);
    expect(err).toMatchObject({ code, status });
  }
});

test("oauth.start: path per provider, body {}, returns the four fields", async () => {
  const start = { authorizationUrl: "https://accounts.google.com/o/oauth2/v2/auth?x=1", state: "st", nonce: "no", codeVerifier: "ver" };
  const { auth, sent } = setup({ "/auth/oauth/google/start": { status: 200, body: { ...start, extra: 1 } } });
  expect(await auth.oauth.start({ provider: "google" })).toEqual(start);
  expect(sent[0]).toMatchObject({ method: "POST", path: "/auth/oauth/google/start", body: {} });
});

test("oauth.start: a response missing a field is an invalid response", async () => {
  const { auth } = setup({ "/auth/oauth/github/start": { status: 200, body: { authorizationUrl: "https://x", state: "s", nonce: "n" } } });
  const err = (await auth.oauth.start({ provider: "github" }).catch((e: unknown) => e)) as VitralAuthError;
  expect(err).toBeInstanceOf(VitralAuthError);
  expect(err.code).toBe("internal");
});

test("oauth.callback: path and body; with tokens it ends up signedIn", async () => {
  const s = setup({});
  const body = s.tokens("s-gh");
  s.auth.dispose();
  const { auth, sent, posted } = setup({ "/auth/oauth/github/callback": { status: 200, body } });
  const r = await auth.oauth.callback({ provider: "github", code: "gh-code", state: "st", codeVerifier: "ver", nonce: "no" });
  expect(r.status).toBe("signedIn");
  expect(sent[0]).toMatchObject({
    path: "/auth/oauth/github/callback",
    body: { code: "gh-code", state: "st", codeVerifier: "ver", nonce: "no" },
  });
  expect(posted.map((m) => m.kind)).toEqual(["signedIn"]);
});

test("oauth with claude: iss goes in the body only when given", async () => {
  const s = setup({});
  const body = s.tokens("s-cl");
  s.auth.dispose();
  const start = { authorizationUrl: "https://auth.claude.com/oauth/authorize?x=1", state: "st", nonce: "no", codeVerifier: "ver" };
  const { auth, sent } = setup({
    "/auth/oauth/claude/start": { status: 200, body: start },
    "/auth/oauth/claude/callback": { status: 200, body },
    "/auth/oauth/google/callback": { status: 200, body },
  });
  expect(await auth.oauth.start({ provider: "claude" })).toEqual(start);
  const fields = { code: "c", state: "st", codeVerifier: "ver", nonce: "no" };
  const iss = "https://identity.anthropic.com/users";
  expect((await auth.oauth.callback({ provider: "claude", ...fields, iss })).status).toBe("signedIn");
  await auth.oauth.callback({ provider: "google", ...fields });
  await auth.oauth.callback({ provider: "google", ...fields, iss: undefined });
  const calls = sent.filter((r) => r.path.startsWith("/auth/oauth/"));
  expect(calls.map((r) => [r.path, r.body])).toEqual([
    ["/auth/oauth/claude/start", {}],
    ["/auth/oauth/claude/callback", { ...fields, iss }],
    ["/auth/oauth/google/callback", fields],
    ["/auth/oauth/google/callback", fields],
  ]);
  for (const r of calls.slice(2)) expect(Object.keys(r.body as object)).not.toContain("iss");
});

test("oauth.callback: a wrong issuer is oauth_invalid", async () => {
  const { auth } = setup({ "/auth/oauth/claude/callback": { status: 400, body: { error: "invalid issuer" } } });
  const err = (await auth.oauth
    .callback({ provider: "claude", code: "c", state: "s", codeVerifier: "v", nonce: "n" })
    .catch((e: unknown) => e)) as VitralAuthError;
  expect(err.code).toBe("oauth_invalid");
});

test("a kind or provider outside the list never reaches the network", async () => {
  const { auth, sent } = setup({});
  const bad1 = await auth.email.start({ email: "a@x.test", kind: "../password/sign-in" as "magic" }).catch((e: unknown) => e);
  const bad2 = await auth.oauth.start({ provider: "gitlab" as "github" }).catch((e: unknown) => e);
  expect((bad1 as VitralAuthError).code).toBe("bad_request");
  expect((bad2 as VitralAuthError).code).toBe("bad_request");
  expect(sent).toEqual([]);
});

test("OAuth errors with their code; text that echoes codeVerifier, nonce, or state is redacted", async () => {
  const echo = (req: AuthRequest): AuthResponse => ({ status: 400, body: { error: `received ${JSON.stringify(req.body)}` } });
  const { auth } = setup({
    "/auth/oauth/google/callback": echo,
    "/auth/oauth/github/callback": { status: 400, body: { error: "invalid state" } },
    "/auth/oauth/github/start": { status: 400, body: { error: "oauth is not configured" } },
    "/auth/email/magic/complete": { status: 400, body: { error: "invalid code" } },
  });
  const leak = (await auth.oauth
    .callback({ provider: "google", code: "provider-code", state: "secret-state", codeVerifier: "secret-verifier", nonce: "secret-nonce" })
    .catch((e: unknown) => e)) as VitralAuthError;
  for (const secret of ["provider-code", "secret-state", "secret-verifier", "secret-nonce"]) {
    expect(leak.message).not.toContain(secret);
    expect(leak.serverMessage ?? "").not.toContain(secret);
  }
  const state = (await auth.oauth
    .callback({ provider: "github", code: "c", state: "s", codeVerifier: "v", nonce: "n" })
    .catch((e: unknown) => e)) as VitralAuthError;
  expect(state.code).toBe("oauth_invalid");
  const off = (await auth.oauth.start({ provider: "github" }).catch((e: unknown) => e)) as VitralAuthError;
  expect(off.code).toBe("method_unavailable");
  const code = (await auth.email
    .complete({ id: "c", browserSecret: "b", code: "00000000", kind: "magic" })
    .catch((e: unknown) => e)) as VitralAuthError;
  expect(code.code).toBe("invalid_code");
});
