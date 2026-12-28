import type { AuthResult } from "./client";
import type { Provider } from "./capabilities";

/** What the account screens show. A backend without one of these answers its neutral value. */
export interface AccountSummary {
  userId: string;
  email: string | null;
  emailVerified: boolean;
  hasPassword: boolean;
  totpEnabled: boolean;
  passkeyCount: number;
  /** Linked sign-in providers. A name outside `Provider` is shown as it comes. */
  providers: readonly (Provider | (string & {}))[];
}

/** One open session. Dates are ISO strings. */
export interface AccountSession {
  id: string;
  /** Browser and OS (`Chrome on macOS`), or null when the backend does not know. */
  device: string | null;
  createdAt: string;
  lastSeenAt: string;
  /** The session that asks. */
  current: boolean;
}

export interface AccountPasskey {
  id: string;
  name: string;
  createdAt: string;
}

/** Shown once and dropped. Never in storage, in a URL or in an error. */
export interface TotpSetup {
  secret: string;
  otpauthUri: string;
}

export type FactorMethod = "totp" | "backup_code";

/** What this deployment has on. A screen whose capability is off renders nothing. */
export interface AccountCapabilities {
  password: boolean;
  totp: boolean;
  passkeys: boolean;
  passwordPolicy: { minLength: number };
}

/**
 * What the account and security screens call, apart from `AuthClient` so that a sign-in adapter does
 * not have to implement it. Flat for the same reason: an app overrides one method with
 * `{ ...createVitralAccountAdapter({ auth }), listSessions: mine }`.
 *
 * Every method resolves to an `AuthResult` and never rejects. One that needs a recent sign-in answers
 * `reauth_required`: the screens then offer `stepUp*` and repeat the call once.
 */
export interface AccountClient {
  readonly name: string;
  readonly capabilities: AccountCapabilities;
  /** Whether this browser can create and use passkeys. Synchronous and without a prompt. */
  canUsePasskeys(): boolean;
  getAccount(): Promise<AuthResult<AccountSummary>>;
  changePassword(i: { currentPassword: string; newPassword: string }): Promise<AuthResult<void>>;
  listSessions(): Promise<AuthResult<readonly AccountSession[]>>;
  /** `signedOut`: it was this session, so the app has to navigate. */
  revokeSession(i: { id: string }): Promise<AuthResult<{ signedOut: boolean }>>;
  revokeOtherSessions(): Promise<AuthResult<{ revoked: number }>>;
  startTotp(): Promise<AuthResult<TotpSetup>>;
  confirmTotp(i: { code: string }): Promise<AuthResult<{ backupCodes: readonly string[] }>>;
  regenerateBackupCodes(i: { code: string }): Promise<AuthResult<{ backupCodes: readonly string[] }>>;
  removeTotp(i: { method: FactorMethod; code: string }): Promise<AuthResult<void>>;
  listPasskeys(): Promise<AuthResult<readonly AccountPasskey[]>>;
  /** The whole ceremony, with the browser's prompt. A closed prompt is `passkey_cancelled`. */
  addPasskey(i: { name?: string }): Promise<AuthResult<{ id: string; name: string }>>;
  renamePasskey(i: { id: string; name: string }): Promise<AuthResult<void>>;
  removePasskey(i: { id: string }): Promise<AuthResult<void>>;
  /** Proves the user again, for the same session. */
  stepUpWithCode(i: { method: FactorMethod; code: string }): Promise<AuthResult<void>>;
  stepUpWithPasskey(): Promise<AuthResult<void>>;
}

/** Longest passkey name, in characters. */
export const PASSKEY_NAME_MAX = 64;
