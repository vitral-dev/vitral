export type Provider = "google" | "github" | "claude";

export const PROVIDERS: readonly Provider[] = Object.freeze(["google", "github", "claude"] as const);

/**
 * What a backend can do. Forms read this, never the adapter name: a path the
 * backend does not have is hidden, not shown and then failed.
 */
export interface AuthCapabilities {
  password: boolean;
  signUp: { name: "required" | "optional" | "hidden" };
  /** "code": the user types it here (Vitral). "link": the user opens it (Better Auth). */
  emailVerification: "code" | "link";
  resendVerification: boolean;
  recovery: "code" | "link" | false;
  /** "app": the app hosts `<MagicLinkCallback>`. "server": the backend handles the link. */
  magicLink: "app" | "server" | false;
  emailOtp: boolean;
  /** Digits of a code sent by email (verification, recovery, email OTP). */
  emailCodeLength: number;
  oauth: readonly Provider[];
  /** "app": the app hosts `<OAuthCallback>`. "server": the backend handles the callback. */
  oauthCallback: "app" | "server";
  mfa: { totp: boolean; backupCode: boolean };
  passwordPolicy: { minLength: number };
}

/** Length of an authenticator (TOTP) code. RFC 6238 with 6 digits, for both backends. */
export const TOTP_CODE_LENGTH = 6;
