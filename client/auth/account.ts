// Types and answer checks for the account, TOTP and passkey routes. No requests here: `auth.ts` sends them.

/** `GET /auth/account`. No profile fields: the engine stores none. */
export type AccountInfo = {
  userId: string;
  /** The verified address, or null when the user has none. */
  email: string | null;
  emailVerified: boolean;
  hasPassword: boolean;
  /** An active factor. A pending enrollment does not count. */
  totpEnabled: boolean;
  passkeyCount: number;
  /** Linked OAuth providers, sorted. */
  providers: string[];
};

/** Show it once, on screen. Never store it, log it or put it in a URL. */
export type TotpEnrollment = { secret: string; otpauthUri: string };

/** Single-use codes. The engine returns them only here. */
export type BackupCodes = { backupCodes: string[] };

export type FactorInput = { code: string } | { backupCode: string };

/**
 * The start of a passkey ceremony. `publicKey` is what the engine sent, as JSON: its binary fields are
 * base64url strings, so convert them to buffers before `navigator.credentials`.
 */
export type PasskeyCeremony = { id: string; publicKey: Record<string, unknown> };

export type PasskeyInfo = {
  id: string;
  name: string;
  transports: string[];
  createdAt: string;
  /** base64url. */
  credentialId: string;
};

/** `credential` is the browser's answer as JSON, with its binary fields in base64url. */
export type PasskeyCompletion = { id: string; credential: object };

export interface TotpActions {
  /** Starts an enrollment. Needs a sign-in or step-up from the last 10 minutes (`reauth_required`). */
  enroll(): Promise<TotpEnrollment>;
  /** Turns the factor on. Needs a recent sign-in, like `enroll`. */
  completeEnrollment(i: { code: string }): Promise<BackupCodes>;
  /** Proves the second factor again: this session counts as recent for 10 minutes, or until its next refresh. */
  stepUp(i: FactorInput): Promise<void>;
  /** Replaces the backup codes. The old ones stop working. */
  regenerateBackupCodes(i: { code: string }): Promise<BackupCodes>;
  remove(i: FactorInput): Promise<void>;
}

export interface PasskeyActions {
  /** Needs a sign-in or step-up from the last 10 minutes (`reauth_required`). */
  registerStart(): Promise<PasskeyCeremony>;
  registerComplete(i: PasskeyCompletion & { name?: string }): Promise<{ id: string; name: string }>;
  stepUpStart(): Promise<PasskeyCeremony>;
  /** The same effect as `totp.stepUp`. */
  stepUpComplete(i: PasskeyCompletion): Promise<void>;
  list(): Promise<PasskeyInfo[]>;
  rename(i: { id: string; name: string }): Promise<{ id: string; name: string }>;
  /** Needs a sign-in or step-up from the last 10 minutes (`reauth_required`). */
  remove(i: { id: string }): Promise<void>;
}

type Fields = Record<string, unknown>;

function fields(body: unknown): Fields | null {
  return body && typeof body === "object" && !Array.isArray(body) ? (body as Fields) : null;
}

function isStrings(value: unknown): value is string[] {
  return Array.isArray(value) && value.every((item) => typeof item === "string");
}

// Each `read*` returns null when the answer does not have the shape of the contract.

export function readAccount(body: unknown): AccountInfo | null {
  const v = fields(body);
  if (
    !v ||
    typeof v.userId !== "string" ||
    !(v.email === null || typeof v.email === "string") ||
    typeof v.emailVerified !== "boolean" ||
    typeof v.hasPassword !== "boolean" ||
    typeof v.totpEnabled !== "boolean" ||
    typeof v.passkeyCount !== "number" ||
    !isStrings(v.providers)
  ) {
    return null;
  }
  return {
    userId: v.userId,
    email: v.email,
    emailVerified: v.emailVerified,
    hasPassword: v.hasPassword,
    totpEnabled: v.totpEnabled,
    passkeyCount: v.passkeyCount,
    providers: v.providers,
  };
}

export function readEnrollment(body: unknown): TotpEnrollment | null {
  const v = fields(body);
  if (typeof v?.secret !== "string" || typeof v.otpauthUri !== "string") return null;
  return { secret: v.secret, otpauthUri: v.otpauthUri };
}

export function readBackupCodes(body: unknown): BackupCodes | null {
  const v = fields(body);
  return isStrings(v?.backupCodes) ? { backupCodes: v.backupCodes } : null;
}

export function readCeremony(body: unknown): PasskeyCeremony | null {
  const v = fields(body);
  const publicKey = fields(v?.publicKey);
  return typeof v?.id === "string" && publicKey ? { id: v.id, publicKey } : null;
}

export function readNamedPasskey(body: unknown): { id: string; name: string } | null {
  const v = fields(body);
  return typeof v?.id === "string" && typeof v.name === "string" ? { id: v.id, name: v.name } : null;
}

export function readPasskeys(body: unknown): PasskeyInfo[] | null {
  const rows = fields(body)?.passkeys;
  if (!Array.isArray(rows)) return null;
  const out: PasskeyInfo[] = [];
  for (const row of rows) {
    const v = fields(row);
    if (
      typeof v?.id !== "string" ||
      typeof v.name !== "string" ||
      typeof v.createdAt !== "string" ||
      typeof v.credentialId !== "string" ||
      !isStrings(v.transports)
    ) {
      return null;
    }
    out.push({ id: v.id, name: v.name, transports: v.transports, createdAt: v.createdAt, credentialId: v.credentialId });
  }
  return out;
}

/** Only the field the caller chose goes out, whatever else the object has. */
export function factorBody(i: FactorInput): Record<string, string> {
  return "code" in i ? { code: i.code } : { backupCode: i.backupCode };
}
