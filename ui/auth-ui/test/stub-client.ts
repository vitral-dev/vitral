// A controllable `AuthClient` for per-form tests. Not a test file.
import type { AuthCapabilities } from "../src/core/capabilities";
import { fail, mfaChallenge, ok, opaqueHandle, pendingCode, pendingLink, type AuthClient, type AuthResult } from "../src/core/client";

export const STUB_CAPS: AuthCapabilities = Object.freeze({
  password: true,
  signUp: { name: "optional" },
  emailVerification: "code",
  resendVerification: true,
  recovery: "code",
  magicLink: "app",
  emailOtp: true,
  emailCodeLength: 8,
  oauth: ["google", "github", "claude"],
  oauthCallback: "app",
  mfa: { totp: true, backupCode: true },
  passwordPolicy: { minLength: 10 },
});

type Method = Exclude<keyof AuthClient, "name" | "capabilities">;

export function stubClient(o: { caps?: Partial<AuthCapabilities>; impl?: Partial<AuthClient> } = {}) {
  const calls: { method: Method; input: unknown }[] = [];
  const gates: (() => void)[] = [];
  let hold = false;
  const record =
    <I, T>(method: Method, fallback: (i: I) => AuthResult<T>) =>
    async (i: I): Promise<AuthResult<T>> => {
      calls.push({ method, input: i });
      if (hold) await new Promise<void>((resolve) => gates.push(resolve));
      const custom = o.impl?.[method] as ((i: I) => Promise<AuthResult<T>>) | undefined;
      return custom ? custom(i) : fallback(i);
    };
  const client: AuthClient = {
    name: "stub",
    capabilities: { ...STUB_CAPS, ...(o.caps ?? {}) },
    signInWithPassword: record("signInWithPassword", () => ok({ status: "signedIn" as const })),
    signUpWithPassword: record("signUpWithPassword", () => ok({ status: "verificationRequired" as const, pending: pendingCode(opaqueHandle()) })),
    verifyEmail: record("verifyEmail", () => ok({ status: "signedIn" as const })),
    resendVerification: record("resendVerification", () => ok(undefined)),
    requestPasswordReset: record("requestPasswordReset", () => ok(pendingLink())),
    resetPassword: record("resetPassword", () => ok(undefined)),
    sendEmailSignIn: record("sendEmailSignIn", () => ok(pendingLink())),
    completeEmailSignIn: record("completeEmailSignIn", () => ok({ status: "signedIn" as const })),
    verifyMfa: record("verifyMfa", () => ok({ status: "signedIn" as const })),
    startOAuth: record("startOAuth", () => ok({ redirectTo: "https://provider.example/auth" })),
    completeOAuth: record("completeOAuth", () => ok({ status: "signedIn" as const })),
    signOut: record("signOut", () => ok(undefined)),
  };
  return {
    client,
    calls,
    /** Calls wait until `release()`. */
    hold() {
      hold = true;
    },
    release() {
      hold = false;
      for (const g of gates.splice(0)) g();
    },
  };
}

export const challenge = () => mfaChallenge(["totp", "backup_code"], null);
export { fail, ok, pendingCode, pendingLink, opaqueHandle };
