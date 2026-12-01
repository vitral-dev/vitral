// Local verification of a native access token (ES256) against the engine's JWKS. WebCrypto only.

export interface JwksOptions {
  /** `{engineUrl}/auth/.well-known/jwks.json`. */
  url: string;
  fetch: typeof fetch;
  now: () => number;
  /** Defaults to 600 000 ms (the engine keeps publishing the previous key for another 1260 s). */
  ttlMs?: number;
  /** Defaults to 3000 ms. */
  timeoutMs?: number;
  /** An unknown `kid` re-fetches the JWKS at most once per this interval. Defaults to 30 000 ms. */
  unknownKidRefetchMs?: number;
}

export interface JwksCache {
  /** The key for that `kid`, or null (unknown, or the JWKS could not be read). Never throws. */
  key(kid: string): Promise<CryptoKey | null>;
}

const MAX_JWKS_BYTES = 64 * 1024;
const FAILURE_PAUSE_MS = 5000;

let subtlePromise: Promise<SubtleCrypto> | null = null;

/** `globalThis.crypto.subtle` (Bun, Node ≥ 19, Edge); on Node 18, `node:crypto`. */
export function getSubtle(): Promise<SubtleCrypto> {
  const subtle = (globalThis as { crypto?: { subtle?: SubtleCrypto } }).crypto?.subtle;
  if (subtle) return Promise.resolve(subtle);
  subtlePromise ??= import("node:crypto").then((m) => (m as unknown as { webcrypto: { subtle: SubtleCrypto } }).webcrypto.subtle);
  return subtlePromise;
}

function usableJwk(jwk: unknown): jwk is { kid: string; kty: "EC"; crv: "P-256"; x: string; y: string } {
  if (!jwk || typeof jwk !== "object" || Array.isArray(jwk)) return false;
  const k = jwk as Record<string, unknown>;
  if (typeof k.kid !== "string" || k.kid === "") return false;
  if (k.kty !== "EC" || k.crv !== "P-256") return false;
  if (k.alg !== undefined && k.alg !== "ES256") return false;
  if (k.use !== undefined && k.use !== "sig") return false;
  if (k.key_ops !== undefined && !(Array.isArray(k.key_ops) && k.key_ops.includes("verify"))) return false;
  if (k.d !== undefined) return false;
  return typeof k.x === "string" && typeof k.y === "string";
}

export function jwksCache(o: JwksOptions): JwksCache {
  const ttlMs = o.ttlMs ?? 600_000;
  const timeoutMs = o.timeoutMs ?? 3000;
  const refetchMs = o.unknownKidRefetchMs ?? 30_000;
  let keys = new Map<string, CryptoKey>();
  let fetchedAt: number | null = null;
  let lastUnknownFetch = -Infinity;
  let inflight: Promise<boolean> | null = null;

  async function load(): Promise<boolean> {
    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), timeoutMs);
    try {
      const res = await o.fetch(o.url, {
        method: "GET",
        headers: { accept: "application/json" },
        cache: "no-store",
        redirect: "manual",
        signal: controller.signal,
      });
      if (res.status !== 200) return false;
      const text = await res.text();
      if (text.length > MAX_JWKS_BYTES) return false;
      const body = JSON.parse(text) as { keys?: unknown };
      if (!body || !Array.isArray(body.keys)) return false;
      const subtle = await getSubtle();
      const next = new Map<string, CryptoKey>();
      for (const jwk of body.keys) {
        if (!usableJwk(jwk)) continue;
        try {
          const key = await subtle.importKey(
            "jwk",
            { kty: "EC", crv: "P-256", x: jwk.x, y: jwk.y, ext: true },
            { name: "ECDSA", namedCurve: "P-256" },
            false,
            ["verify"],
          );
          next.set(jwk.kid, key);
        } catch {
          // A key that fails to import is ignored.
        }
      }
      keys = next;
      fetchedAt = o.now();
      return true;
    } catch {
      return false;
    } finally {
      clearTimeout(timer);
    }
  }

  function refresh(): Promise<boolean> {
    if (inflight) return inflight;
    const p = load();
    inflight = p;
    void p.finally(() => {
      if (inflight === p) inflight = null;
    });
    return p;
  }

  // After a failure, wait 5 s before fetching again: an engine outage does not cost a timeout per render.
  let failedAt = -Infinity;
  const refreshOrSkip = async (): Promise<boolean> => {
    if (o.now() - failedAt < FAILURE_PAUSE_MS) return false;
    const ok = await refresh();
    if (!ok) failedAt = o.now();
    return ok;
  };

  return {
    async key(kid) {
      const fresh = fetchedAt !== null && o.now() - fetchedAt < ttlMs;
      if (!fresh) {
        if (!(await refreshOrSkip())) return null;
        return keys.get(kid) ?? null;
      }
      const known = keys.get(kid);
      if (known) return known;
      const now = o.now();
      if (now - lastUnknownFetch < refetchMs) return null;
      lastUnknownFetch = now;
      if (!(await refreshOrSkip())) return null;
      return keys.get(kid) ?? null;
    },
  };
}

function base64UrlBytes(part: string): Uint8Array<ArrayBuffer> | null {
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

function jsonObject(part: string): Record<string, unknown> | null {
  const bytes = base64UrlBytes(part);
  if (!bytes) return null;
  try {
    const value = JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(bytes)) as unknown;
    return value && typeof value === "object" && !Array.isArray(value) ? (value as Record<string, unknown>) : null;
  } catch {
    return null;
  }
}

export interface VerifyOptions {
  audience: string;
  issuer?: string;
  /** Seconds. */
  nowSec: number;
  leewaySec: number;
}

const SID_RE = /^[A-Za-z0-9_-]{1,128}$/;

/**
 * The token's claims if the ES256 signature verifies with a JWKS key and the claims are valid;
 * otherwise null. Does not throw.
 */
export async function verifyAccessToken(
  token: string,
  jwks: JwksCache,
  o: VerifyOptions,
): Promise<Record<string, unknown> | null> {
  if (typeof token !== "string" || token.length > 16_384) return null;
  const parts = token.split(".");
  if (parts.length !== 3) return null;
  const header = jsonObject(parts[0]);
  if (!header || header.alg !== "ES256" || typeof header.kid !== "string" || header.kid === "" || "crit" in header) {
    return null;
  }
  const claims = jsonObject(parts[1]);
  const signature = base64UrlBytes(parts[2]);
  if (!claims || !signature || signature.length !== 64) return null;
  const key = await jwks.key(header.kid);
  if (!key) return null;
  let ok = false;
  try {
    const subtle = await getSubtle();
    ok = await subtle.verify(
      { name: "ECDSA", hash: "SHA-256" },
      key,
      signature,
      new TextEncoder().encode(`${parts[0]}.${parts[1]}`),
    );
  } catch {
    return null;
  }
  if (!ok) return null;
  const aud = claims.aud;
  const audOk = aud === o.audience || (Array.isArray(aud) && aud.includes(o.audience));
  if (!audOk) return null;
  if (typeof claims.iss !== "string" || claims.iss === "") return null;
  if (o.issuer !== undefined && claims.iss !== o.issuer) return null;
  const { exp, nbf, iat, sub, sid } = claims;
  if (typeof exp !== "number" || !Number.isFinite(exp) || !(exp > o.nowSec - o.leewaySec)) return null;
  // The engine does not set `nbf` today; if present, it gets the same leeway as `exp`.
  if (nbf !== undefined && (typeof nbf !== "number" || !Number.isFinite(nbf) || nbf > o.nowSec + o.leewaySec)) return null;
  if (typeof iat !== "number" || !Number.isFinite(iat) || iat > o.nowSec + 60) return null;
  if (typeof sub !== "string" || sub.length === 0 || sub.length > 256) return null;
  if (typeof sid !== "string" || !SID_RE.test(sid)) return null;
  return claims;
}
