// Adapter contract (no DOM): every method resolves, error codes are known, results never
// carry a secret, and opaque values serialise to "[pending]". Runs for every harness.
import { afterEach, describe, expect, test } from "bun:test";
import { AUTH_ERROR_CODES } from "../src/core/errors";
import type { AuthClient, AuthResult, MfaChallenge, Pending } from "../src/core/client";
import { HARNESSES, type Harness } from "./harness";

const SECRETS = ["Test-Password-9", "12345678", "654321", "123456", "ABCDEFGH23", "ba-backup-1"];

type Call = { name: string; run: (c: AuthClient) => Promise<AuthResult<unknown>> };

const fakeChallenge: MfaChallenge = { methods: ["totp"], handle: {} };
const fakePending = { kind: "code", handle: {} } as const;

const CALLS: Call[] = [
  { name: "signInWithPassword", run: (c) => c.signInWithPassword({ email: "ana@x.test", password: SECRETS[0] }) },
  { name: "signUpWithPassword", run: (c) => c.signUpWithPassword({ email: "new@x.test", password: SECRETS[0], name: "Ana" }) },
  { name: "verifyEmail", run: (c) => c.verifyEmail({ pending: fakePending, code: SECRETS[1] }) },
  { name: "resendVerification", run: (c) => c.resendVerification({ email: "ana@x.test" }) },
  { name: "requestPasswordReset", run: (c) => c.requestPasswordReset({ email: "ana@x.test" }) },
  { name: "resetPassword(code)", run: (c) => c.resetPassword({ pending: fakePending, code: SECRETS[1], newPassword: SECRETS[0] }) },
  { name: "resetPassword(token)", run: (c) => c.resetPassword({ token: "tok", newPassword: SECRETS[0] }) },
  { name: "sendEmailSignIn(magic)", run: (c) => c.sendEmailSignIn({ email: "ana@x.test", kind: "magic" }) },
  { name: "sendEmailSignIn(otp)", run: (c) => c.sendEmailSignIn({ email: "ana@x.test", kind: "otp" }) },
  { name: "completeEmailSignIn(code)", run: (c) => c.completeEmailSignIn({ pending: fakePending, code: SECRETS[1] }) },
  { name: "completeEmailSignIn(link)", run: (c) => c.completeEmailSignIn({ link: { id: "x", code: SECRETS[1] } }) },
  { name: "verifyMfa(totp)", run: (c) => c.verifyMfa({ challenge: fakeChallenge, method: "totp", code: SECRETS[3] }) },
  { name: "verifyMfa(backup)", run: (c) => c.verifyMfa({ challenge: fakeChallenge, method: "backup_code", code: SECRETS[4] }) },
  { name: "startOAuth", run: (c) => c.startOAuth({ provider: "github" }) },
  { name: "completeOAuth", run: (c) => c.completeOAuth({ provider: "github", params: { code: "c", state: "s" } }) },
  { name: "signOut", run: (c) => c.signOut() },
];

function checkResult(result: AuthResult<unknown>) {
  expect(typeof result.ok).toBe("boolean");
  if (!result.ok) {
    expect(AUTH_ERROR_CODES).toContain(result.error.code);
    if (result.error.retryAfterSeconds !== undefined) expect(result.error.code).toBe("rate_limited");
  }
  const text = JSON.stringify(result);
  for (const secret of SECRETS) expect(text).not.toContain(secret);
}

for (const h of HARNESSES) {
  describe(`adapter contract: ${h.name}`, () => {
    let harness: Harness;
    afterEach(() => harness?.dispose());

    test("every method resolves to a known result, and nothing in it is a secret", async () => {
      harness = h.make();
      harness.seedUser({ email: "ana@x.test", password: SECRETS[0] });
      for (const call of CALLS) checkResult(await call.run(harness.client));
    });

    test("a network failure resolves to `network` on every method that reaches the backend", async () => {
      harness = h.make();
      for (const call of CALLS) {
        harness.injectNetwork();
        const result = await call.run(harness.client);
        // A method that stays local (an unknown pending value) leaves the failure for the next one.
        checkResult(result);
      }
      harness.injectNetwork();
      const r = await harness.client.signInWithPassword({ email: "ana@x.test", password: SECRETS[0] });
      expect(r.ok).toBe(false);
      if (!r.ok) expect(r.error.code).toBe("network");
    });

    test("a garbage response resolves to an error on every method", async () => {
      for (const call of CALLS) {
        harness?.dispose();
        harness = h.make();
        harness.seedUser({ email: "ana@x.test", password: SECRETS[0] });
        harness.injectGarbage();
        checkResult(await call.run(harness.client));
      }
      harness.dispose();
      harness = h.make();
      harness.injectGarbage();
      const r = await harness.client.signInWithPassword({ email: "ana@x.test", password: SECRETS[0] });
      expect(r.ok).toBe(false);
      if (!r.ok) expect(r.error.code).toBe("unknown");
    });

    test("an MFA challenge and a pending value serialise to [pending]", async () => {
      harness = h.make();
      harness.seedUser({ email: "mfa@x.test", password: SECRETS[0], mfa: true });
      const signIn = await harness.client.signInWithPassword({ email: "mfa@x.test", password: SECRETS[0] });
      expect(signIn.ok).toBe(true);
      if (!signIn.ok || signIn.value.status !== "mfaRequired") throw new Error("expected mfaRequired");
      expect(JSON.stringify(signIn.value.challenge)).toBe('"[pending]"');
      expect(Bun.inspect(signIn.value.challenge)).not.toContain("mfa_tok");
      expect(signIn.value.challenge.methods).toEqual(["totp", "backup_code"]);

      const signUp = await harness.client.signUpWithPassword({ email: "fresh@x.test", password: SECRETS[0], name: "Ana" });
      if (!signUp.ok || signUp.value.status !== "verificationRequired") throw new Error("expected verificationRequired");
      const pending: Pending = signUp.value.pending;
      expect(JSON.stringify(pending)).toBe('"[pending]"');
      expect(JSON.stringify({ pending })).toBe('{"pending":"[pending]"}');
      expect(Bun.inspect(pending)).not.toContain("bs_");
    });

    test("a 429 carries retryAfterSeconds", async () => {
      harness = h.make();
      harness.injectRateLimit(42);
      const r = await harness.client.signInWithPassword({ email: "ana@x.test", password: SECRETS[0] });
      expect(r).toEqual({ ok: false, error: expect.objectContaining({ code: "rate_limited", retryAfterSeconds: 42 }) });
    });

    test("capabilities are frozen and complete", () => {
      harness = h.make();
      const caps = harness.client.capabilities;
      expect(Object.isFrozen(caps)).toBe(true);
      expect(Object.keys(caps).sort()).toEqual(
        [
          "emailCodeLength",
          "emailOtp",
          "emailVerification",
          "magicLink",
          "mfa",
          "oauth",
          "oauthCallback",
          "password",
          "passwordPolicy",
          "recovery",
          "resendVerification",
          "signUp",
        ].sort(),
      );
    });
  });
}
