export type VitralAuthErrorCode =
  | "invalid_credentials"
  | "invalid_password"
  | "invalid_code"
  | "invalid_email"
  | "password_too_short"
  | "password_too_long"
  | "rate_limited"
  | "email_taken"
  | "password_save_failed"
  | "too_many_sessions"
  | "too_many_refresh"
  | "invalid_refresh"
  | "session_inactive"
  | "not_logged_in"
  | "invalid_token"
  | "missing_token"
  | "session_not_found"
  | "origin_not_allowed"
  | "native_off"
  | "method_unavailable"
  | "misconfigured"
  | "bad_request"
  | "internal"
  | "email_not_verified"
  | "account_linked"
  | "oauth_invalid"
  | "provider_unavailable"
  | "expired"
  | "factor_active"
  | "reauth_required"
  | "too_many_passkeys"
  | "bot_check_required"
  | "bot_check_failed"
  | "bot_check_unavailable"
  | "network"
  | "timeout"
  | "rejected";

/**
 * Exact engine text → code. If the engine changes a text, `errors.test.ts` catches it:
 * every key must still appear in `src/auth_*.rs`.
 */
export const ENGINE_ERRORS: Readonly<Record<string, VitralAuthErrorCode>> = Object.freeze({
  "incorrect email or password": "invalid_credentials",
  "incorrect password": "invalid_password",
  "invalid code": "invalid_code",
  "invalid email": "invalid_email",
  "password too short": "password_too_short",
  "password too long": "password_too_long",
  "too many attempts": "rate_limited",
  "this email is already registered": "email_taken",
  "could not store the password": "password_save_failed",
  "too many sessions": "too_many_sessions",
  "too many outstanding refresh tokens": "too_many_refresh",
  "invalid refresh": "invalid_refresh",
  "session inactive": "session_inactive",
  NOT_LOGGED_IN: "not_logged_in",
  "invalid token": "invalid_token",
  "token is required": "missing_token",
  "session not found": "session_not_found",
  "origin not allowed": "origin_not_allowed",
  "native auth is off": "native_off",
  "method unavailable": "method_unavailable",
  "createUser is required": "misconfigured",
  "sendEmail is required": "misconfigured",
  "createUser must be an internalMutation": "misconfigured",
  "sendEmail must be an internalAction": "misconfigured",
  "sendEmail does not accept the arguments": "misconfigured",
  "oauth is not configured": "method_unavailable",
  "passkey is not configured": "method_unavailable",
  // OAuth (`src/auth_oauth.rs`).
  "email not verified": "email_not_verified",
  "this account is already linked": "account_linked",
  "could not link the account": "account_linked",
  "invalid state": "oauth_invalid",
  "invalid pkce": "oauth_invalid",
  "invalid nonce": "oauth_invalid",
  "invalid issuer": "oauth_invalid",
  "provider unavailable": "provider_unavailable",
  "request expired": "expired",
  // TOTP and passkeys (`src/auth_totp.rs`, `src/auth_passkey.rs`).
  "a factor is already active": "factor_active",
  "reauthentication required": "reauth_required",
  "too many passkeys": "too_many_passkeys",
  // Bot protection on sign-up and recovery (`src/auth_bot.rs`).
  "bot check required": "bot_check_required",
  "bot check failed": "bot_check_failed",
  "bot check unavailable": "bot_check_unavailable",
  "invalid json": "bad_request",
  "invalid data": "bad_request",
  "the body exceeds the limit": "bad_request",
  "internal error": "internal",
});

/** Fixed texts for errors that do not come from the engine. */
export const NETWORK_MESSAGE = "could not connect to the server";
export const TIMEOUT_MESSAGE = "the server did not respond in time";
export const BAD_RESPONSE_MESSAGE = "invalid response from the server";
const REDACTED_MESSAGE = "response rejected";

export class VitralAuthError extends Error {
  readonly code: VitralAuthErrorCode;
  /** HTTP status. 0 if there was no response (`network`, `timeout`). */
  readonly status: number;
  readonly retryAfterSeconds?: number;
  /** The server text when it is not in `ENGINE_ERRORS` (e.g. a `throw` from `createUser`). */
  readonly serverMessage?: string;

  constructor(
    code: VitralAuthErrorCode,
    message: string,
    opts: { status?: number; retryAfterSeconds?: number; serverMessage?: string } = {},
  ) {
    super(message);
    this.name = "VitralAuthError";
    this.code = code;
    this.status = opts.status ?? 0;
    if (opts.retryAfterSeconds !== undefined) this.retryAfterSeconds = opts.retryAfterSeconds;
    if (opts.serverMessage !== undefined) this.serverMessage = opts.serverMessage;
  }
}

/** `Retry-After` in seconds (numeric form only, which is what the engine sends). */
export function parseRetryAfter(value: string | null | undefined): number | undefined {
  if (value == null) return undefined;
  const trimmed = value.trim();
  if (!/^\d{1,9}$/.test(trimmed)) return undefined;
  return Number(trimmed);
}

/**
 * Error for a non-2xx response. `secrets` are the values sent in the request
 * (password, code, token, `browserSecret`): if the server text contains any of them,
 * it is replaced with a fixed text. The message never includes the request body.
 */
export function errorFromResponse(
  status: number,
  body: unknown,
  retryAfter?: number,
  secrets: readonly string[] = [],
): VitralAuthError {
  const raw =
    body && typeof body === "object" && !Array.isArray(body) && typeof (body as { error?: unknown }).error === "string"
      ? ((body as { error: string }).error)
      : null;
  const mapped = raw !== null && Object.prototype.hasOwnProperty.call(ENGINE_ERRORS, raw) ? ENGINE_ERRORS[raw] : undefined;
  const leaks = raw !== null && secrets.some((secret) => secret.length >= 4 && raw.includes(secret));
  const text = raw === null ? null : leaks ? REDACTED_MESSAGE : raw;
  const extra: { status: number; retryAfterSeconds?: number; serverMessage?: string } = { status };
  if (status === 429 && retryAfter !== undefined) extra.retryAfterSeconds = retryAfter;
  if (mapped) return new VitralAuthError(mapped, text as string, extra);
  if (status === 429) return new VitralAuthError("rate_limited", text ?? "too many attempts", extra);
  if (status >= 500) return new VitralAuthError("internal", "internal error", extra);
  if (text !== null) extra.serverMessage = text;
  return new VitralAuthError("rejected", text ?? `HTTP ${status}`, extra);
}

/** A rejected response that forces the local session to be cleared. */
export function isTerminalRefresh(code: VitralAuthErrorCode): boolean {
  return code === "not_logged_in" || code === "session_inactive";
}
