// Every row of the Better Auth → UI code table, `twoFactorRedirect`, the `forgetPassword`
// fallback, and capabilities derived from which methods exist.
import { expect, test } from "bun:test";
import { BETTER_AUTH_ERRORS, betterAuthCapabilities, createBetterAuthAdapter, fromBetterAuthError } from "../src/adapters/better-auth";
import { BA_TOTP, fakeBetterAuth } from "./fakes/better-auth";

const PASSWORD = "Test-Password-9";

const ROWS: [string, number, string][] = [
  ["INVALID_EMAIL_OR_PASSWORD", 401, "invalid_credentials"],
  ["INVALID_PASSWORD", 400, "invalid_credentials"],
  ["CREDENTIAL_ACCOUNT_NOT_FOUND", 400, "invalid_credentials"],
  ["EMAIL_NOT_VERIFIED", 403, "email_not_verified"],
  ["RATE_LIMITED", 429, "rate_limited"],
  ["BANNED_USER", 403, "account_disabled"],
  ["INVALID_EMAIL", 400, "invalid_email"],
  ["PASSWORD_TOO_SHORT", 400, "password_too_short"],
  ["PASSWORD_TOO_LONG", 400, "password_too_long"],
  ["USER_ALREADY_EXISTS", 422, "email_taken"],
  ["USER_ALREADY_EXISTS_USE_ANOTHER_EMAIL", 422, "email_taken"],
  ["INVALID_CODE", 401, "invalid_code"],
  ["INVALID_BACKUP_CODE", 401, "invalid_code"],
  ["INVALID_OTP", 400, "invalid_code"],
  ["INVALID_TOKEN", 400, "invalid_code"],
  ["OTP_HAS_EXPIRED", 400, "expired"],
  ["EXPIRED_TOKEN", 400, "expired"],
  ["INVALID_TWO_FACTOR_COOKIE", 401, "expired"],
  ["TOO_MANY_ATTEMPTS_REQUEST_NEW_CODE", 403, "rate_limited"],
  ["FAILED_TO_CREATE_SESSION", 500, "unknown"],
  ["SOMETHING_NEW", 400, "unknown"],
];

for (const [code, status, expected] of ROWS) {
  test(`${code} (${status}) → ${expected}`, async () => {
    const fake = fakeBetterAuth();
    const client = createBetterAuthAdapter(fake.client);
    fake.inject({ status, code, message: `echo ${PASSWORD}` });
    const r = await client.signInWithPassword({ email: "a@x.test", password: PASSWORD });
    expect(r.ok).toBe(false);
    if (r.ok) return;
    expect(r.error.code).toBe(expected as never);
    expect(r.error.detail).toBe(code);
    // `message` can echo input: never copied.
    expect(JSON.stringify(r)).not.toContain(PASSWORD);
  });
}

test("every code in the table is covered above", () => {
  expect(Object.keys(BETTER_AUTH_ERRORS).sort()).toEqual(ROWS.map((r) => r[0]).filter((c) => c in BETTER_AUTH_ERRORS).sort());
});

test("429 without a code is rate_limited; retryAfter is read; 404 is method_unavailable; a throw is network", async () => {
  expect(fromBetterAuthError({ status: 429 })).toEqual({ ok: false, error: { code: "rate_limited", detail: "429" } });
  expect(fromBetterAuthError({ status: 429, code: "RATE_LIMITED", retryAfter: "12" })).toEqual({
    ok: false,
    error: { code: "rate_limited", retryAfterSeconds: 12, detail: "RATE_LIMITED" },
  });
  expect(fromBetterAuthError({ status: 404 })).toEqual({ ok: false, error: { code: "method_unavailable", detail: "404" } });
  expect(fromBetterAuthError(null)).toEqual({ ok: false, error: { code: "unknown", detail: "empty error" } });
  const fake = fakeBetterAuth();
  fake.throwNext();
  expect(await createBetterAuthAdapter(fake.client).signOut()).toEqual({ ok: false, error: { code: "network", detail: "fetch failed" } });
});

test("twoFactorRedirect → mfaRequired with an empty handle; verifyTotp and verifyBackupCode", async () => {
  const fake = fakeBetterAuth();
  fake.seedUser({ email: "mfa@x.test", password: PASSWORD, mfa: true });
  const client = createBetterAuthAdapter(fake.client);
  const r = await client.signInWithPassword({ email: "mfa@x.test", password: PASSWORD });
  if (!r.ok || r.value.status !== "mfaRequired") throw new Error("expected mfaRequired");
  expect(r.value.challenge.handle).toBeNull();
  expect(r.value.challenge.methods).toEqual(["totp", "backup_code"]);
  expect(await client.verifyMfa({ challenge: r.value.challenge, method: "totp", code: "000000" })).toEqual({
    ok: false,
    error: { code: "invalid_code", detail: "INVALID_CODE" },
  });
  expect(await client.verifyMfa({ challenge: r.value.challenge, method: "backup_code", code: "ba-backup-1" })).toEqual({
    ok: true,
    value: { status: "signedIn" },
  });
  expect(fake.calls.slice(-2)).toEqual(["twoFactor.verifyTotp", "twoFactor.verifyBackupCode"]);
  expect(fake.session).toBe("mfa@x.test");
  await client.signInWithPassword({ email: "mfa@x.test", password: PASSWORD });
  expect((await client.verifyMfa({ challenge: r.value.challenge, method: "totp", code: BA_TOTP })).ok).toBe(true);
});

test("sign-up without a token is verificationRequired by link; callbackURL and name are passed", async () => {
  const fake = fakeBetterAuth();
  const seen: unknown[] = [];
  const signUp = fake.client.signUp.email;
  fake.client.signUp.email = (i) => {
    seen.push(i);
    return signUp(i);
  };
  const client = createBetterAuthAdapter(fake.client, { callbackURL: "https://app.test/welcome" });
  const r = await client.signUpWithPassword({ email: "n@x.test", password: PASSWORD, name: "Ana" });
  expect(r).toEqual({ ok: true, value: { status: "verificationRequired", pending: expect.objectContaining({ kind: "link" }) } });
  expect(seen).toEqual([{ email: "n@x.test", password: PASSWORD, name: "Ana", callbackURL: "https://app.test/welcome" }]);
  fake.client.signUp.email = async () => ({ data: { token: "tok" }, error: null });
  expect(await client.signUpWithPassword({ email: "m@x.test", password: PASSWORD, name: "B" })).toEqual({ ok: true, value: { status: "signedIn" } });
  expect(await client.verifyEmail({ pending: { kind: "code", handle: null }, code: "1" })).toEqual({
    ok: false,
    error: { code: "method_unavailable", detail: "verification by link" },
  });
});

test("password reset: requestPasswordReset, else forgetPassword; resetPassword with the token", async () => {
  for (const legacy of [false, true]) {
    const fake = fakeBetterAuth({ legacyReset: legacy });
    fake.seedUser({ email: "ana@x.test", password: PASSWORD });
    const client = createBetterAuthAdapter(fake.client, { resetRedirectTo: "https://app.test/reset" });
    expect(client.capabilities.recovery).toBe("link");
    const r = await client.requestPasswordReset({ email: "ana@x.test" });
    expect(r).toEqual({ ok: true, value: expect.objectContaining({ kind: "link" }) });
    expect(fake.calls.at(-1)).toBe(legacy ? "forgetPassword" : "requestPasswordReset");
    const token = fake.lastMail("ana@x.test", "reset")!.token;
    expect(await client.resetPassword({ token, newPassword: `${PASSWORD}-2` })).toEqual({ ok: true, value: undefined });
    expect(await client.resetPassword({ token, newPassword: `${PASSWORD}-3` })).toEqual({
      ok: false,
      error: { code: "invalid_code", detail: "INVALID_TOKEN" },
    });
    expect((await client.resetPassword({ pending: { kind: "code", handle: null }, code: "1", newPassword: "x" })).ok).toBe(false);
  }
});

test("email OTP: code pending, then signIn.emailOtp; magic link is a link", async () => {
  const fake = fakeBetterAuth();
  fake.seedUser({ email: "ana@x.test", password: PASSWORD });
  const client = createBetterAuthAdapter(fake.client);
  const sent = await client.sendEmailSignIn({ email: "ana@x.test", kind: "otp" });
  if (!sent.ok || sent.value.kind !== "code") throw new Error("otp");
  expect(JSON.stringify(sent.value)).toBe('"[pending]"');
  const otp = fake.lastMail("ana@x.test", "otp")!.token;
  expect(await client.completeEmailSignIn({ pending: sent.value, code: otp })).toEqual({ ok: true, value: { status: "signedIn" } });
  expect(await client.sendEmailSignIn({ email: "ana@x.test", kind: "magic" })).toEqual({ ok: true, value: expect.objectContaining({ kind: "link" }) });
  expect(await client.completeEmailSignIn({ link: { token: "x" } })).toEqual({
    ok: false,
    error: { code: "method_unavailable", detail: "magic link handled by the server" },
  });
});

test("social: disableRedirect, url returned; only configured providers; completeOAuth is the server's", async () => {
  const fake = fakeBetterAuth();
  const seen: unknown[] = [];
  const social = fake.client.signIn.social!;
  fake.client.signIn.social = (i) => {
    seen.push(i);
    return social(i);
  };
  const client = createBetterAuthAdapter(fake.client, { providers: ["github"] });
  expect(client.capabilities.oauth).toEqual(["github"]);
  expect(await client.startOAuth({ provider: "github" })).toEqual({ ok: true, value: { redirectTo: "https://github.example/authorize?ba=1" } });
  expect(seen).toEqual([{ provider: "github", disableRedirect: true }]);
  expect((await client.startOAuth({ provider: "google" })).ok).toBe(false);
  expect((await client.completeOAuth({ provider: "github", params: {} })).ok).toBe(false);
});

test("capabilities come from which methods exist", () => {
  const full = betterAuthCapabilities(fakeBetterAuth().client, { providers: ["google", "github"] });
  expect(full).toEqual({
    password: true,
    signUp: { name: "required" },
    emailVerification: "link",
    resendVerification: true,
    recovery: "link",
    magicLink: "server",
    emailOtp: true,
    emailCodeLength: 6,
    oauth: ["google", "github"],
    oauthCallback: "server",
    mfa: { totp: true, backupCode: true },
    passwordPolicy: { minLength: 8 },
  });
  const bare = betterAuthCapabilities(
    fakeBetterAuth({ without: ["magicLink", "social", "emailOtp", "sendVerificationEmail", "requestPasswordReset", "twoFactor"] }).client,
    { providers: ["google"], minPasswordLength: 12 },
  );
  expect(bare).toMatchObject({
    resendVerification: false,
    recovery: false,
    magicLink: false,
    emailOtp: false,
    oauth: [],
    mfa: { totp: false, backupCode: false },
    passwordPolicy: { minLength: 12 },
  });
});

test("a missing optional method is method_unavailable, not a throw", async () => {
  const client = createBetterAuthAdapter(
    fakeBetterAuth({ without: ["magicLink", "social", "emailOtp", "sendVerificationEmail", "requestPasswordReset", "resetPassword", "twoFactor"] }).client,
  );
  const results = await Promise.all([
    client.resendVerification({ email: "a@x.test" }),
    client.requestPasswordReset({ email: "a@x.test" }),
    client.resetPassword({ token: "t", newPassword: PASSWORD }),
    client.sendEmailSignIn({ email: "a@x.test", kind: "magic" }),
    client.sendEmailSignIn({ email: "a@x.test", kind: "otp" }),
    client.verifyMfa({ challenge: { methods: ["totp"], handle: null }, method: "totp", code: "123456" }),
    client.startOAuth({ provider: "google" }),
  ]);
  for (const r of results) expect(r).toEqual({ ok: false, error: expect.objectContaining({ code: "method_unavailable" }) });
});
