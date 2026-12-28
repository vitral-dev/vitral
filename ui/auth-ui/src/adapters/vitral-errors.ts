// Auth-client errors → UI error codes, for the sign-in adapter and the account adapter.
import { fail, type AuthResult } from "../core/client";
import type { AuthErrorCode } from "../core/errors";
import { VitralAuthError, type VitralAuthErrorCode } from "../vitral/auth-client";

/** Where a call happened. `NOT_LOGGED_IN` means "disabled" after a credential, "signed out" on a bearer route. */
export type Route = "first" | "bearer";

const C1_TO_UI: Readonly<Partial<Record<VitralAuthErrorCode, AuthErrorCode>>> = Object.freeze({
  invalid_credentials: "invalid_credentials",
  invalid_password: "invalid_credentials",
  invalid_code: "invalid_code",
  invalid_email: "invalid_email",
  password_too_short: "password_too_short",
  password_too_long: "password_too_long",
  rate_limited: "rate_limited",
  email_taken: "email_taken",
  too_many_sessions: "session_limit",
  too_many_refresh: "session_limit",
  invalid_refresh: "not_signed_in",
  session_inactive: "not_signed_in",
  invalid_token: "not_signed_in",
  missing_token: "not_signed_in",
  session_not_found: "not_signed_in",
  native_off: "method_unavailable",
  method_unavailable: "method_unavailable",
  misconfigured: "misconfigured",
  origin_not_allowed: "misconfigured",
  email_not_verified: "provider_email_unverified",
  account_linked: "account_conflict",
  oauth_invalid: "oauth_failed",
  provider_unavailable: "oauth_failed",
  expired: "expired",
  network: "network",
  timeout: "network",
});

/** What only a signed-in user gets, or what means something else there. */
const BEARER_TO_UI: Readonly<Partial<Record<VitralAuthErrorCode, AuthErrorCode>>> = Object.freeze({
  invalid_password: "invalid_password",
  factor_active: "factor_active",
  reauth_required: "reauth_required",
  too_many_passkeys: "too_many_passkeys",
});

/** Auth-client error → UI error. `detail` is the auth-client code, or the (already redacted) server text when unmapped. */
export function fromVitralError(error: unknown, route: Route = "first"): AuthResult<never> {
  if (!(error instanceof VitralAuthError)) return fail("unknown", { detail: "unexpected" });
  if (error.code === "not_logged_in") {
    return fail(route === "first" ? "account_disabled" : "not_signed_in", { detail: error.code });
  }
  const mapped = (route === "bearer" ? BEARER_TO_UI[error.code] : undefined) ?? C1_TO_UI[error.code];
  if (mapped === "rate_limited") return fail("rate_limited", { retryAfterSeconds: error.retryAfterSeconds, detail: error.code });
  if (mapped) return fail(mapped, { detail: error.code });
  return fail("unknown", { detail: error.code === "rejected" && error.serverMessage ? error.serverMessage : error.code });
}

/** Runs an auth-client call: a throw becomes a failed result, so an adapter never rejects. */
export async function attempt<T>(route: Route, fn: () => Promise<AuthResult<T>>): Promise<AuthResult<T>> {
  try {
    return await fn();
  } catch (error) {
    return fromVitralError(error, route);
  }
}

