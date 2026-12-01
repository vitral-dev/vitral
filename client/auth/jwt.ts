/**
 * Claims of an access token, read without verifying the signature. They are only hints for
 * the UI and for scheduling the refresh: the server does the authorizing.
 */
export interface AccessClaims {
  iss?: string;
  sub?: string;
  sid?: string;
  iat?: number;
  exp?: number;
  amr?: string[];
  auth_time?: number;
}

function base64UrlBytes(part: string): Uint8Array | null {
  if (!/^[A-Za-z0-9_-]*$/.test(part)) return null;
  const b64 = part.replace(/-/g, "+").replace(/_/g, "/").padEnd(Math.ceil(part.length / 4) * 4, "=");
  try {
    const text = atob(b64);
    const bytes = new Uint8Array(text.length);
    for (let i = 0; i < text.length; i += 1) bytes[i] = text.charCodeAt(i);
    return bytes;
  } catch {
    return null;
  }
}

/** Three dot-separated parts, the first two non-empty. Does not look at the signature. */
export function looksLikeJwt(token: unknown): token is string {
  if (typeof token !== "string" || token.length > 16_384) return false;
  const parts = token.split(".");
  return parts.length === 3 && parts[0].length > 0 && parts[1].length > 0;
}

/** The JWT payload, or null if it cannot be read. Fields of the wrong type are dropped. */
export function decodeAccessToken(token: string): AccessClaims | null {
  if (!looksLikeJwt(token)) return null;
  const bytes = base64UrlBytes(token.split(".")[1]);
  if (!bytes) return null;
  let payload: unknown;
  try {
    payload = JSON.parse(new TextDecoder().decode(bytes));
  } catch {
    return null;
  }
  if (!payload || typeof payload !== "object" || Array.isArray(payload)) return null;
  const raw = payload as Record<string, unknown>;
  const out: AccessClaims = {};
  if (typeof raw.iss === "string") out.iss = raw.iss;
  if (typeof raw.sub === "string") out.sub = raw.sub;
  if (typeof raw.sid === "string") out.sid = raw.sid;
  if (typeof raw.iat === "number" && Number.isFinite(raw.iat)) out.iat = raw.iat;
  if (typeof raw.exp === "number" && Number.isFinite(raw.exp)) out.exp = raw.exp;
  if (Array.isArray(raw.amr) && raw.amr.every((item) => typeof item === "string")) out.amr = raw.amr as string[];
  if (typeof raw.auth_time === "number" && Number.isFinite(raw.auth_time)) out.auth_time = raw.auth_time;
  return out;
}

/** Token lifetime in ms (`exp − iat`). Without `iat`, the engine's 300 s. */
export function accessTtlMs(claims: AccessClaims | null): number {
  if (claims?.exp !== undefined && claims.iat !== undefined && claims.exp > claims.iat) {
    return (claims.exp - claims.iat) * 1000;
  }
  return 300_000;
}

/**
 * Expiry in local clock time: `receivedAt + (exp − iat)·1000 − 5000`. This way, skew between the
 * server clock and the browser clock does not matter. Without `iat`, `exp·1000 − 5000`.
 */
export function localExpiresAt(claims: AccessClaims, receivedAt: number): number | null {
  if (claims.exp === undefined) return null;
  if (claims.iat !== undefined) return receivedAt + (claims.exp - claims.iat) * 1000 - 5000;
  return claims.exp * 1000 - 5000;
}
