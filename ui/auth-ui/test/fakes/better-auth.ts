// An in-memory `BetterAuthClientLike`: `requireEmailVerification`, 2FA users (state in a fake
// cookie), magic link, email OTP, password reset by link, social, and error injection.
// Error codes are Better Auth 1.x's. Not a test file.
import type { BAError, BAResult, BetterAuthClientLike } from "../../src/adapters/better-auth";

export const BA_TOTP = "654321";
export const BA_BACKUP_CODES = ["ba-backup-1", "ba-backup-2"];
export const BA_OTP_LENGTH = 6;

type User = { email: string; password: string; name: string; verified: boolean; mfa: boolean; banned: boolean; usedBackup: Set<string> };
type Mail = { email: string; kind: "verify" | "magic" | "reset" | "otp"; token: string };
export type BAInjected = BAError & Record<string, unknown>;

export interface FakeBetterAuthOptions {
  /** Drop optional methods, to check capabilities. */
  without?: ("magicLink" | "social" | "emailOtp" | "sendVerificationEmail" | "requestPasswordReset" | "resetPassword" | "twoFactor")[];
  /** Expose `forgetPassword` (the older name) instead of `requestPasswordReset`. */
  legacyReset?: boolean;
}

export function fakeBetterAuth(o: FakeBetterAuthOptions = {}) {
  const users = new Map<string, User>();
  const mails: Mail[] = [];
  const injected: BAInjected[] = [];
  const calls: string[] = [];
  const throwNext: boolean[] = [];
  let twoFactorCookie: string | null = null;
  let session: string | null = null;
  let seq = 0;

  const okRes = <T>(data: T): BAResult<T> => ({ data, error: null });
  const errRes = <T>(status: number, code: string, extra: Record<string, unknown> = {}): BAResult<T> => ({
    data: null,
    error: { status, code, message: code.toLowerCase().replaceAll("_", " "), ...extra },
  });

  async function step<T>(name: string, fn: () => BAResult<T>): Promise<BAResult<T>> {
    calls.push(name);
    await Promise.resolve();
    if (throwNext.shift()) throw new TypeError("Failed to fetch");
    const fault = injected.shift();
    if (fault) return { data: null, error: fault };
    return fn();
  }

  function mail(email: string, kind: Mail["kind"]): string {
    const token = kind === "otp" ? String(100_000 + ++seq * 37).slice(0, BA_OTP_LENGTH) : `tok_${kind}_${++seq}`;
    mails.push({ email, kind, token });
    return token;
  }

  function signInUser(user: User): BAResult<{ twoFactorRedirect?: boolean }> {
    if (user.banned) return errRes(403, "BANNED_USER");
    if (user.mfa) {
      twoFactorCookie = user.email;
      return okRes({ twoFactorRedirect: true });
    }
    session = user.email;
    return okRes({});
  }

  const without = new Set(o.without ?? []);

  const client: BetterAuthClientLike = {
    signIn: {
      email: (i) =>
        step("signIn.email", () => {
          const user = users.get(i.email.toLowerCase());
          if (!user || user.password !== i.password) return errRes(401, "INVALID_EMAIL_OR_PASSWORD");
          if (!user.verified) return errRes(403, "EMAIL_NOT_VERIFIED");
          return signInUser(user);
        }),
    },
    signUp: {
      email: (i) =>
        step("signUp.email", () => {
          const email = i.email.toLowerCase();
          if (!email.includes("@")) return errRes(400, "INVALID_EMAIL");
          if (i.password.length < 8) return errRes(400, "PASSWORD_TOO_SHORT");
          if (users.has(email)) return errRes(422, "USER_ALREADY_EXISTS_USE_ANOTHER_EMAIL");
          users.set(email, { email, password: i.password, name: i.name, verified: false, mfa: false, banned: false, usedBackup: new Set() });
          mail(email, "verify");
          return okRes({ token: null });
        }),
    },
    signOut: () =>
      step("signOut", () => {
        session = null;
        return okRes({ success: true });
      }),
  };
  if (!without.has("magicLink")) {
    client.signIn.magicLink = (i) =>
      step("signIn.magicLink", () => {
        if (users.has(i.email.toLowerCase())) mail(i.email.toLowerCase(), "magic");
        return okRes({ status: true });
      });
  }
  if (!without.has("social")) {
    client.signIn.social = (i) => step("signIn.social", () => okRes({ url: `https://${i.provider}.example/authorize?ba=1`, redirect: false }));
  }
  if (!without.has("emailOtp")) {
    client.signIn.emailOtp = (i) =>
      step("signIn.emailOtp", () => {
        const email = i.email.toLowerCase();
        const last = mails.filter((m) => m.email === email && m.kind === "otp").at(-1);
        if (!last || last.token !== i.otp) return errRes(400, "INVALID_OTP");
        last.token = "used";
        const user = users.get(email);
        if (!user) return errRes(400, "INVALID_OTP");
        return signInUser(user);
      });
    client.emailOtp = {
      sendVerificationOtp: (i) =>
        step("emailOtp.sendVerificationOtp", () => {
          if (users.has(i.email.toLowerCase())) mail(i.email.toLowerCase(), "otp");
          return okRes({ success: true });
        }),
    };
  }
  if (!without.has("sendVerificationEmail")) {
    client.sendVerificationEmail = (i) =>
      step("sendVerificationEmail", () => {
        const user = users.get(i.email.toLowerCase());
        if (user && !user.verified) mail(user.email, "verify");
        return okRes({ status: true });
      });
  }
  const requestReset = (i: { email: string }) =>
    step(o.legacyReset ? "forgetPassword" : "requestPasswordReset", () => {
      if (users.has(i.email.toLowerCase())) mail(i.email.toLowerCase(), "reset");
      return okRes({ status: true });
    });
  if (!without.has("requestPasswordReset")) {
    if (o.legacyReset) client.forgetPassword = requestReset;
    else client.requestPasswordReset = requestReset;
  }
  if (!without.has("resetPassword")) {
    client.resetPassword = (i) =>
      step("resetPassword", () => {
        const found = mails.find((m) => m.kind === "reset" && m.token === i.token);
        if (!found) return errRes(400, "INVALID_TOKEN");
        if (i.newPassword.length < 8) return errRes(400, "PASSWORD_TOO_SHORT");
        found.token = "used";
        users.get(found.email)!.password = i.newPassword;
        return okRes({ status: true });
      });
  }
  if (!without.has("twoFactor")) {
    client.twoFactor = {
      verifyTotp: (i) =>
        step("twoFactor.verifyTotp", () => {
          if (!twoFactorCookie) return errRes(401, "INVALID_TWO_FACTOR_COOKIE");
          if (i.code !== BA_TOTP) return errRes(401, "INVALID_CODE");
          session = twoFactorCookie;
          twoFactorCookie = null;
          return okRes({ token: "t" });
        }),
      verifyBackupCode: (i) =>
        step("twoFactor.verifyBackupCode", () => {
          if (!twoFactorCookie) return errRes(401, "INVALID_TWO_FACTOR_COOKIE");
          const user = users.get(twoFactorCookie)!;
          if (!BA_BACKUP_CODES.includes(i.code) || user.usedBackup.has(i.code)) return errRes(401, "INVALID_BACKUP_CODE");
          user.usedBackup.add(i.code);
          session = twoFactorCookie;
          twoFactorCookie = null;
          return okRes({ token: "t" });
        }),
    };
  }

  return {
    client,
    calls,
    mails,
    get session() {
      return session;
    },
    seedUser(u: { email: string; password: string; mfa?: boolean; banned?: boolean; verified?: boolean }) {
      users.set(u.email.toLowerCase(), {
        email: u.email.toLowerCase(),
        password: u.password,
        name: "Seed",
        verified: u.verified ?? true,
        mfa: !!u.mfa,
        banned: !!u.banned,
        usedBackup: new Set(),
      });
    },
    /** The user clicks the last link (or reads the last OTP) mailed to that address. */
    lastMail(email: string, kind?: Mail["kind"]): Mail | null {
      return mails.filter((m) => m.email === email.toLowerCase() && (!kind || m.kind === kind)).at(-1) ?? null;
    },
    /** What the Better Auth server does when the verification link is opened. */
    clickVerify(email: string): boolean {
      const m = mails.filter((x) => x.email === email.toLowerCase() && x.kind === "verify").at(-1);
      const user = users.get(email.toLowerCase());
      if (!m || !user) return false;
      user.verified = true;
      return true;
    },
    inject(error: BAInjected) {
      injected.push(error);
    },
    throwNext() {
      throwNext.push(true);
    },
  };
}

export type FakeBetterAuth = ReturnType<typeof fakeBetterAuth>;
