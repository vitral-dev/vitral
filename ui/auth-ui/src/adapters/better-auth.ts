// `@vitral-dev/auth-ui/better-auth`: the forms over a Better Auth client. Structural: this
// package does not import `better-auth`. The app's `tsc` checks that its `authClient` fits
// `BetterAuthClientLike`; that is where drift in Better Auth's names shows up.
import { PROVIDERS, type AuthCapabilities, type Provider } from "../core/capabilities";
import {
  fail,
  mfaChallenge,
  ok,
  opaqueHandle,
  pendingCode,
  pendingLink,
  type AuthClient,
  type AuthResult,
  type SignInOutcome,
  type SignUpOutcome,
} from "../core/client";
import type { AuthErrorCode } from "../core/errors";

export interface BAError {
  code?: string;
  message?: string;
  status: number;
  statusText?: string;
}

export type BAResult<T> = { data: T | null; error: (BAError & Record<string, unknown>) | null };

export interface BetterAuthClientLike {
  signIn: {
    email(i: { email: string; password: string; callbackURL?: string }): Promise<BAResult<{ twoFactorRedirect?: boolean }>>;
    magicLink?(i: { email: string; callbackURL?: string }): Promise<BAResult<unknown>>;
    social?(i: { provider: string; callbackURL?: string; disableRedirect?: boolean }): Promise<BAResult<{ url?: string }>>;
    emailOtp?(i: { email: string; otp: string }): Promise<BAResult<{ twoFactorRedirect?: boolean }>>;
  };
  signUp: {
    email(i: { email: string; password: string; name: string; callbackURL?: string }): Promise<BAResult<{ token?: string | null }>>;
  };
  sendVerificationEmail?(i: { email: string; callbackURL?: string }): Promise<BAResult<unknown>>;
  requestPasswordReset?(i: { email: string; redirectTo?: string }): Promise<BAResult<unknown>>;
  /** The older name of `requestPasswordReset`. */
  forgetPassword?(i: { email: string; redirectTo?: string }): Promise<BAResult<unknown>>;
  resetPassword?(i: { newPassword: string; token: string }): Promise<BAResult<unknown>>;
  emailOtp?: { sendVerificationOtp(i: { email: string; type: "sign-in" }): Promise<BAResult<unknown>> };
  twoFactor?: {
    verifyTotp(i: { code: string }): Promise<BAResult<unknown>>;
    verifyBackupCode(i: { code: string }): Promise<BAResult<unknown>>;
  };
  signOut(): Promise<BAResult<unknown>>;
}

export interface BetterAuthAdapterOptions {
  /** Where Better Auth sends the user after a verification or magic link. */
  callbackURL?: string;
  /** The app page that reads `?token=` and renders `<PasswordResetForm token>`. */
  resetRedirectTo?: string;
  /** Social providers the server has configured. Default none. */
  providers?: readonly Provider[];
  /** Better Auth's `minPasswordLength`. Default 8. */
  minPasswordLength?: number;
  /** The email OTP plugin's `otpLength`. Default 6. */
  otpLength?: number;
}

/** Better Auth `error.code` → UI code. Anything else is `unknown` with the code as `detail`. */
export const BETTER_AUTH_ERRORS: Readonly<Record<string, AuthErrorCode>> = Object.freeze({
  INVALID_EMAIL_OR_PASSWORD: "invalid_credentials",
  INVALID_PASSWORD: "invalid_credentials",
  CREDENTIAL_ACCOUNT_NOT_FOUND: "invalid_credentials",
  EMAIL_NOT_VERIFIED: "email_not_verified",
  RATE_LIMITED: "rate_limited",
  TOO_MANY_ATTEMPTS_REQUEST_NEW_CODE: "rate_limited",
  BANNED_USER: "account_disabled",
  INVALID_EMAIL: "invalid_email",
  PASSWORD_TOO_SHORT: "password_too_short",
  PASSWORD_TOO_LONG: "password_too_long",
  USER_ALREADY_EXISTS: "email_taken",
  USER_ALREADY_EXISTS_USE_ANOTHER_EMAIL: "email_taken",
  INVALID_CODE: "invalid_code",
  INVALID_BACKUP_CODE: "invalid_code",
  INVALID_OTP: "invalid_code",
  INVALID_TOKEN: "invalid_code",
  OTP_HAS_EXPIRED: "expired",
  EXPIRED_TOKEN: "expired",
  INVALID_TWO_FACTOR_COOKIE: "expired",
});

function retryAfterOf(error: Record<string, unknown>): number | undefined {
  for (const key of ["retryAfter", "retryAfterSeconds"]) {
    const value = error[key];
    if (typeof value === "number" && Number.isFinite(value) && value >= 0) return value;
    if (typeof value === "string" && /^\d{1,9}$/.test(value.trim())) return Number(value.trim());
  }
  return undefined;
}

/** A Better Auth error object → UI error. Never copies `message` (it can echo input). */
export function fromBetterAuthError(error: (BAError & Record<string, unknown>) | null | undefined): AuthResult<never> {
  if (!error || typeof error !== "object") return fail("unknown", { detail: "empty error" });
  const code = typeof error.code === "string" ? error.code : "";
  const mapped = Object.prototype.hasOwnProperty.call(BETTER_AUTH_ERRORS, code) ? BETTER_AUTH_ERRORS[code] : undefined;
  if (mapped === "rate_limited" || (!mapped && error.status === 429)) {
    return fail("rate_limited", { retryAfterSeconds: retryAfterOf(error), detail: code || "429" });
  }
  if (mapped) return fail(mapped, { detail: code });
  if (error.status === 404) return fail("method_unavailable", { detail: code || "404" });
  if (typeof error.status === "number" && error.status === 0) return fail("network", { detail: code || "status 0" });
  return fail("unknown", { detail: code || `status ${String(error.status)}` });
}

/** Calls one Better Auth method; a throw (fetch failed) is `network`. */
async function call<T, R>(fn: () => Promise<BAResult<T>>, onData: (data: T | null) => AuthResult<R>): Promise<AuthResult<R>> {
  let result: BAResult<T>;
  try {
    result = await fn();
  } catch {
    return fail("network", { detail: "fetch failed" });
  }
  if (!result || typeof result !== "object") return fail("unknown", { detail: "bad result" });
  if (result.error) return fromBetterAuthError(result.error);
  try {
    return onData(result.data ?? null);
  } catch {
    return fail("unknown", { detail: "bad data" });
  }
}

const MFA_METHODS = Object.freeze(["totp", "backup_code"] as const);
const otpEmails = new WeakMap<object, string>();

function signInOutcome(data: { twoFactorRedirect?: boolean } | null): AuthResult<SignInOutcome> {
  // The two-factor state is in Better Auth's cookie: the handle carries nothing.
  if (data && data.twoFactorRedirect === true) return ok({ status: "mfaRequired", challenge: mfaChallenge(MFA_METHODS, null) });
  return ok({ status: "signedIn" });
}

function unavailable<T>(detail: string): Promise<AuthResult<T>> {
  return Promise.resolve(fail("method_unavailable", { detail }));
}

export function betterAuthCapabilities(client: BetterAuthClientLike, o: BetterAuthAdapterOptions = {}): AuthCapabilities {
  const reset = (client.requestPasswordReset ?? client.forgetPassword) && client.resetPassword;
  const providers = client.signIn.social ? PROVIDERS.filter((p) => (o.providers ?? []).includes(p)) : [];
  return Object.freeze({
    password: true,
    signUp: Object.freeze({ name: "required" as const }),
    emailVerification: "link" as const,
    resendVerification: typeof client.sendVerificationEmail === "function",
    recovery: reset ? ("link" as const) : (false as const),
    magicLink: typeof client.signIn.magicLink === "function" ? ("server" as const) : (false as const),
    emailOtp: typeof client.emailOtp?.sendVerificationOtp === "function" && typeof client.signIn.emailOtp === "function",
    emailCodeLength: o.otpLength ?? 6,
    oauth: Object.freeze(providers),
    oauthCallback: "server" as const,
    mfa: Object.freeze({ totp: !!client.twoFactor, backupCode: !!client.twoFactor }),
    passwordPolicy: Object.freeze({ minLength: o.minPasswordLength ?? 8 }),
  });
}

export function createBetterAuthAdapter(client: BetterAuthClientLike, o: BetterAuthAdapterOptions = {}): AuthClient {
  const callbackURL = o.callbackURL;
  const withCallback = <T extends object>(i: T): T => (callbackURL === undefined ? i : { ...i, callbackURL });
  const capabilities = betterAuthCapabilities(client, o);

  return {
    name: "better-auth",
    capabilities,

    signInWithPassword: (i) => call(() => client.signIn.email(withCallback({ email: i.email, password: i.password })), signInOutcome),

    signUpWithPassword: (i) =>
      call(
        () => client.signUp.email(withCallback({ email: i.email, password: i.password, name: i.name ?? "" })),
        (data): AuthResult<SignUpOutcome> =>
          // No token: `requireEmailVerification`, the user opens the link.
          data && typeof data.token === "string" && data.token !== ""
            ? ok({ status: "signedIn" as const })
            : ok({ status: "verificationRequired" as const, pending: pendingLink() }),
      ),

    // The verification link is handled by the Better Auth server.
    verifyEmail: () => unavailable("verification by link"),

    resendVerification: (i) => {
      const send = client.sendVerificationEmail;
      if (!send) return unavailable("sendVerificationEmail");
      return call(() => send.call(client, withCallback({ email: i.email })), () => ok(undefined));
    },

    requestPasswordReset: (i) => {
      const request = client.requestPasswordReset ?? client.forgetPassword;
      if (!request) return unavailable("requestPasswordReset");
      const input = o.resetRedirectTo === undefined ? { email: i.email } : { email: i.email, redirectTo: o.resetRedirectTo };
      return call(() => request.call(client, input), () => ok(pendingLink()));
    },

    resetPassword: (i) => {
      const reset = client.resetPassword;
      if (!reset || !("token" in i)) return unavailable("resetPassword");
      return call(() => reset.call(client, { newPassword: i.newPassword, token: i.token }), () => ok(undefined));
    },

    sendEmailSignIn: (i) => {
      if (i.kind === "magic") {
        const magic = client.signIn.magicLink;
        if (!magic) return unavailable("magicLink");
        return call(() => magic.call(client.signIn, withCallback({ email: i.email })), () => ok(pendingLink()));
      }
      const send = client.emailOtp?.sendVerificationOtp;
      if (!send || !client.signIn.emailOtp) return unavailable("emailOtp");
      return call(
        () => send.call(client.emailOtp, { email: i.email, type: "sign-in" }),
        () => {
          const handle = opaqueHandle();
          otpEmails.set(handle, i.email);
          return ok(pendingCode(handle));
        },
      );
    },

    completeEmailSignIn: (i) => {
      if (!("pending" in i)) return unavailable("magic link handled by the server");
      const signIn = client.signIn.emailOtp;
      const handle = i.pending?.handle;
      const email = handle && typeof handle === "object" ? otpEmails.get(handle) : undefined;
      if (!signIn) return unavailable("emailOtp");
      if (email === undefined) return Promise.resolve(fail("expired", { detail: "unknown pending" }));
      return call(() => signIn.call(client.signIn, { email, otp: i.code }), signInOutcome);
    },

    verifyMfa: (i) => {
      const twoFactor = client.twoFactor;
      if (!twoFactor) return unavailable("twoFactor");
      const fn = i.method === "backup_code" ? twoFactor.verifyBackupCode : twoFactor.verifyTotp;
      return call(() => fn.call(twoFactor, { code: i.code }), () => ok({ status: "signedIn" as const }));
    },

    startOAuth: (i) => {
      const social = client.signIn.social;
      if (!social || !capabilities.oauth.includes(i.provider)) return unavailable("social");
      return call(
        () => social.call(client.signIn, withCallback({ provider: i.provider, disableRedirect: true })),
        (data) =>
          data && typeof data.url === "string" && data.url !== ""
            ? ok({ redirectTo: data.url })
            : fail("oauth_failed", { detail: "no url" }),
      );
    },

    // The provider redirects to the Better Auth server, not to the app.
    completeOAuth: () => unavailable("oauth callback handled by the server"),

    signOut: () => call(() => client.signOut(), () => ok(undefined)),
  };
}
