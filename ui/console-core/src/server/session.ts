/**
 * Operator session: an AES-256-GCM sealed cookie.
 *
 * The cookie carries the admin token encrypted under a key derived (HKDF)
 * from the console session secret. It is `HttpOnly`, `SameSite=Strict`,
 * `Path=/`, and `Secure` outside development, so page JavaScript never
 * reads it and the token never appears in plaintext outside this process.
 * The browser cannot decrypt it; only the console server can.
 *
 * Expiry is absolute (no sliding). Sign-out clears the cookie and remembers
 * the session id in memory until it expires, so a copy of the cookie stops
 * working in this process. Changing the session secret ends every session.
 *
 * Only Web Crypto is used, so this runs on Bun, Node 20+, and edge runtimes.
 */

const VERSION = "v1";
const AAD = new TextEncoder().encode("vitral-console-session");
const HKDF_SALT = new TextEncoder().encode("vitral-console");
const HKDF_INFO = new TextEncoder().encode("session-cookie-v1");

export const SESSION_COOKIE = "vitral_console_session";
/** With `Secure`, the `__Host-` prefix also pins the cookie to this host and `Path=/`. */
export const SECURE_SESSION_COOKIE = "__Host-vitral_console_session";
export const MIN_SESSION_SECRET_LENGTH = 32;

export interface SessionPayload {
  /** Random id, used for sign-out. */
  sid: string;
  /** Engine admin token. Never leaves the server in plaintext. */
  token: string;
  /** Issued at, epoch seconds. */
  iat: number;
  /** Expires at, epoch seconds. */
  exp: number;
}

export interface SessionStoreOptions {
  secret: string;
  ttlSeconds: number;
  secure: boolean;
  now?: () => number;
}

export interface SessionStore {
  readonly cookieName: string;
  readonly ttlSeconds: number;
  /** Seal a new session. Returns the payload and the `Set-Cookie` value. */
  create(token: string): Promise<{ session: SessionPayload; setCookie: string }>;
  /** The live session in this request's cookies, or `null`. */
  read(request: Request): Promise<SessionPayload | null>;
  /** End a session in this process. */
  revoke(session: SessionPayload): void;
  /** `Set-Cookie` value that deletes the session cookie. */
  clearCookie(): string;
}

export function createSessionStore(options: SessionStoreOptions): SessionStore {
  if (options.secret.length < MIN_SESSION_SECRET_LENGTH) {
    throw new Error(`the session secret must be at least ${MIN_SESSION_SECRET_LENGTH} characters`);
  }
  const now = options.now ?? (() => Date.now());
  const cookieName = options.secure ? SECURE_SESSION_COOKIE : SESSION_COOKIE;
  const keyPromise = deriveKey(options.secret);
  const revoked = new Map<string, number>();

  function nowSeconds(): number {
    return Math.floor(now() / 1000);
  }

  function pruneRevoked(at: number): void {
    for (const [sid, exp] of revoked) if (exp <= at) revoked.delete(sid);
  }

  function cookie(value: string, maxAge: number): string {
    const parts = [`${cookieName}=${value}`, "Path=/", `Max-Age=${maxAge}`, "HttpOnly", "SameSite=Strict"];
    if (options.secure) parts.push("Secure");
    return parts.join("; ");
  }

  return {
    cookieName,
    ttlSeconds: options.ttlSeconds,
    async create(token) {
      const iat = nowSeconds();
      const session: SessionPayload = { sid: randomId(), token, iat, exp: iat + options.ttlSeconds };
      const sealed = await seal(await keyPromise, session);
      return { session, setCookie: cookie(sealed, options.ttlSeconds) };
    },
    async read(request) {
      const raw = readCookie(request.headers.get("cookie"), cookieName);
      if (raw === null) return null;
      const session = await unseal(await keyPromise, raw);
      if (session === null) return null;
      const at = nowSeconds();
      if (session.exp <= at || session.iat > at + 60) return null;
      pruneRevoked(at);
      if (revoked.has(session.sid)) return null;
      return session;
    },
    revoke(session) {
      revoked.set(session.sid, session.exp);
    },
    clearCookie() {
      return cookie("", 0);
    },
  };
}

/** Value of one cookie, or `null`. A repeated name keeps the first value. */
export function readCookie(header: string | null, name: string): string | null {
  if (!header) return null;
  for (const part of header.split(";")) {
    const index = part.indexOf("=");
    if (index < 0) continue;
    if (part.slice(0, index).trim() === name) return part.slice(index + 1).trim();
  }
  return null;
}

async function deriveKey(secret: string): Promise<CryptoKey> {
  const material = await crypto.subtle.importKey("raw", new TextEncoder().encode(secret), "HKDF", false, ["deriveKey"]);
  return crypto.subtle.deriveKey(
    { name: "HKDF", hash: "SHA-256", salt: HKDF_SALT, info: HKDF_INFO },
    material,
    { name: "AES-GCM", length: 256 },
    false,
    ["encrypt", "decrypt"],
  );
}

async function seal(key: CryptoKey, session: SessionPayload): Promise<string> {
  const iv = crypto.getRandomValues(new Uint8Array(12));
  const plaintext = new TextEncoder().encode(JSON.stringify(session));
  const ciphertext = new Uint8Array(await crypto.subtle.encrypt({ name: "AES-GCM", iv, additionalData: AAD }, key, plaintext));
  return `${VERSION}.${toBase64Url(iv)}.${toBase64Url(ciphertext)}`;
}

async function unseal(key: CryptoKey, value: string): Promise<SessionPayload | null> {
  const parts = value.split(".");
  if (parts.length !== 3 || parts[0] !== VERSION) return null;
  const iv = fromBase64Url(parts[1] ?? "");
  const ciphertext = fromBase64Url(parts[2] ?? "");
  if (!iv || iv.length !== 12 || !ciphertext || ciphertext.length < 17) return null;
  try {
    const plaintext = await crypto.subtle.decrypt({ name: "AES-GCM", iv, additionalData: AAD }, key, ciphertext);
    return parsePayload(JSON.parse(new TextDecoder().decode(plaintext)));
  } catch {
    return null;
  }
}

function parsePayload(value: unknown): SessionPayload | null {
  if (typeof value !== "object" || value === null) return null;
  const record = value as Record<string, unknown>;
  const { sid, token, iat, exp } = record;
  if (typeof sid !== "string" || typeof token !== "string") return null;
  if (typeof iat !== "number" || typeof exp !== "number") return null;
  if (!Number.isSafeInteger(iat) || !Number.isSafeInteger(exp)) return null;
  return { sid, token, iat, exp };
}

function randomId(): string {
  return toBase64Url(crypto.getRandomValues(new Uint8Array(18)));
}

function toBase64Url(bytes: Uint8Array): string {
  let binary = "";
  for (const byte of bytes) binary += String.fromCharCode(byte);
  return btoa(binary).replaceAll("+", "-").replaceAll("/", "_").replace(/=+$/, "");
}

function fromBase64Url(text: string): Uint8Array<ArrayBuffer> | null {
  if (!/^[A-Za-z0-9_-]*$/.test(text)) return null;
  try {
    const binary = atob(text.replaceAll("-", "+").replaceAll("_", "/"));
    const bytes = new Uint8Array(binary.length);
    for (let i = 0; i < binary.length; i += 1) bytes[i] = binary.charCodeAt(i);
    return bytes;
  } catch {
    return null;
  }
}
