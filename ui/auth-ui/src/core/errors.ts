/**
 * Error codes every adapter maps to. The forms only know these codes; the
 * catalogs (`messages/*.json`) have `errors.<code>` for each one.
 *
 * `mfa_required` is not here on purpose: a second factor is an `ok` outcome
 * (the first factor matched), not an error.
 */
export const AUTH_ERROR_CODES = Object.freeze([
  "invalid_credentials",
  "invalid_email",
  "password_too_short",
  "password_too_long",
  "email_not_verified",
  "provider_email_unverified",
  "email_taken",
  "account_conflict",
  "invalid_code",
  "invalid_password",
  "password_mismatch",
  "invalid_name",
  "reauth_required",
  "factor_active",
  "too_many_passkeys",
  "passkey_cancelled",
  "passkey_unsupported",
  "passkey_exists",
  "passkey_failed",
  "expired",
  "wrong_browser",
  "oauth_failed",
  "rate_limited",
  "account_disabled",
  "session_limit",
  "not_signed_in",
  "method_unavailable",
  "misconfigured",
  "network",
  "unknown",
] as const);

export type AuthErrorCode = (typeof AUTH_ERROR_CODES)[number];

export interface AuthError {
  code: AuthErrorCode;
  /** Only for `rate_limited`, when the backend said how long to wait. */
  retryAfterSeconds?: number;
  /**
   * For developers (logs, `onError`). Never rendered by default and never
   * contains request values (passwords, codes, secrets).
   */
  detail?: string;
}

export function isAuthErrorCode(value: unknown): value is AuthErrorCode {
  return typeof value === "string" && (AUTH_ERROR_CODES as readonly string[]).includes(value);
}

export function authError(code: AuthErrorCode, extra: { retryAfterSeconds?: number; detail?: string } = {}): AuthError {
  const out: AuthError = { code };
  if (code === "rate_limited" && typeof extra.retryAfterSeconds === "number" && Number.isFinite(extra.retryAfterSeconds) && extra.retryAfterSeconds >= 0) {
    out.retryAfterSeconds = Math.ceil(extra.retryAfterSeconds);
  }
  if (typeof extra.detail === "string" && extra.detail !== "") out.detail = extra.detail;
  return out;
}

export type ErrorField = "email" | "password" | "code" | "currentPassword" | "confirmPassword" | "name";

/** Error codes that belong to one input. The form marks that input `aria-invalid`. */
export const FIELD_OF_ERROR: Readonly<Partial<Record<AuthErrorCode, ErrorField>>> = Object.freeze({
  invalid_email: "email",
  password_too_short: "password",
  password_too_long: "password",
  invalid_code: "code",
  invalid_password: "currentPassword",
  password_mismatch: "confirmPassword",
  invalid_name: "name",
});
