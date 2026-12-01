import type { AuthCapabilities, Provider } from "./capabilities";
import { authError, type AuthError, type AuthErrorCode } from "./errors";

export type { Provider } from "./capabilities";

export type AuthResult<T> = { ok: true; value: T } | { ok: false; error: AuthError };

/**
 * Opaque. What it holds is the adapter's business (Vitral: the challenge id
 * and `mfaToken`, kept outside the object; Better Auth: nothing, the state is
 * in its cookie). `JSON.stringify` gives `"[pending]"`.
 */
export interface MfaChallenge {
  readonly methods: readonly ("totp" | "backup_code")[];
  readonly handle: unknown;
}

export type SignInOutcome = { status: "signedIn" } | { status: "mfaRequired"; challenge: MfaChallenge };

/** Something the user finishes from an email. "code": type it here (Vitral). "link": open it (Better Auth). */
export type Pending = { readonly kind: "code"; readonly handle: unknown } | { readonly kind: "link" };
export type PendingCode = Extract<Pending, { kind: "code" }>;

export type SignUpOutcome = SignInOutcome | { status: "verificationRequired"; pending: Pending };

export type ResetPasswordInput = ({ pending: PendingCode; code: string } | { token: string }) & { newPassword: string };

export type CompleteEmailSignInInput = { pending: PendingCode; code: string } | { link: Readonly<Record<string, string>> };

/**
 * What the forms call. Flat on purpose: an app overrides one method with
 * `{ ...createBetterAuthAdapter(c), signInWithPassword: mine }`.
 *
 * Every method resolves to an `AuthResult` and never rejects. Every method
 * exists; one the backend cannot do returns `method_unavailable`, and the
 * forms hide that path by reading `capabilities`.
 *
 * Not the same type as `AuthClient` in `client/auth`: that one is the
 * Vitral client the Vitral adapter wraps.
 */
export interface AuthClient {
  readonly name: string;
  readonly capabilities: AuthCapabilities;
  signInWithPassword(i: { email: string; password: string }): Promise<AuthResult<SignInOutcome>>;
  signUpWithPassword(i: { email: string; password: string; name?: string }): Promise<AuthResult<SignUpOutcome>>;
  verifyEmail(i: { pending: PendingCode; code: string }): Promise<AuthResult<SignInOutcome>>;
  resendVerification(i: { email: string }): Promise<AuthResult<void>>;
  requestPasswordReset(i: { email: string }): Promise<AuthResult<Pending>>;
  resetPassword(i: ResetPasswordInput): Promise<AuthResult<void>>;
  sendEmailSignIn(i: { email: string; kind: "magic" | "otp" }): Promise<AuthResult<Pending>>;
  completeEmailSignIn(i: CompleteEmailSignInInput): Promise<AuthResult<SignInOutcome>>;
  verifyMfa(i: { challenge: MfaChallenge; method: "totp" | "backup_code"; code: string }): Promise<AuthResult<{ status: "signedIn" }>>;
  startOAuth(i: { provider: Provider }): Promise<AuthResult<{ redirectTo: string }>>;
  completeOAuth(i: { provider: Provider; params: Readonly<Record<string, string>> }): Promise<AuthResult<SignInOutcome>>;
  signOut(): Promise<AuthResult<void>>;
}

export function ok<T>(value: T): AuthResult<T> {
  return { ok: true, value };
}

export function fail<T = never>(code: AuthErrorCode, extra?: { retryAfterSeconds?: number; detail?: string }): AuthResult<T> {
  return { ok: false, error: authError(code, extra) };
}

const PENDING_TEXT = "[pending]";
const INSPECT = Symbol.for("nodejs.util.inspect.custom");

/**
 * A handle that holds nothing: adapters key their secrets on it (a `WeakMap`).
 * It prints and serialises as `"[pending]"`.
 */
export function opaqueHandle(): object {
  const handle = Object.create(null) as Record<PropertyKey, unknown>;
  Object.defineProperty(handle, "toJSON", { value: () => PENDING_TEXT });
  Object.defineProperty(handle, "toString", { value: () => PENDING_TEXT });
  Object.defineProperty(handle, INSPECT, { value: () => PENDING_TEXT });
  return Object.freeze(handle);
}

function sealed<T extends object>(fields: T): T {
  const out = { ...fields };
  Object.defineProperty(out, "toJSON", { value: () => PENDING_TEXT });
  Object.defineProperty(out, INSPECT, { value: () => PENDING_TEXT });
  return Object.freeze(out);
}

export function mfaChallenge(methods: readonly ("totp" | "backup_code")[], handle: unknown): MfaChallenge {
  return sealed({ methods: Object.freeze([...methods]), handle });
}

export function pendingCode(handle: unknown): PendingCode {
  return sealed({ kind: "code" as const, handle });
}

export function pendingLink(): Pending {
  return sealed({ kind: "link" as const });
}
