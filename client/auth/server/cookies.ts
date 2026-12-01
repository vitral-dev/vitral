/**
 * Where cookies are read from: a `Request` (its `cookie` header), a `Headers` object, the text of
 * the `Cookie` header, or an object with `get(name)` (Next's `cookies()` or `request.cookies`).
 */
export type CookieSource =
  | Request
  | Headers
  | string
  | { get(name: string): { value: string } | undefined };

export interface CookieNames {
  refresh: string;
  access: string;
}

/** 30 days: the maximum lifetime of an engine session. */
export const REFRESH_MAX_AGE = 2_592_000;
/** An access token longer than this is not put in a cookie (SSR reports `stale`). */
export const MAX_ACCESS_COOKIE_BYTES = 3800;

const SID_RE = /^[A-Za-z0-9_-]{1,128}$/;
const REFRESH_RE = /^[A-Za-z0-9_-]{1,512}$/;
const REFRESH_COOKIE_RE = /^v1\.([A-Za-z0-9_-]{1,128})\.([A-Za-z0-9_-]{1,512})$/;

export function cookieNames(secure: boolean): CookieNames {
  return secure
    ? { refresh: "__Host-vitral-refresh", access: "__Host-vitral-access" }
    : { refresh: "vitral-refresh", access: "vitral-access" };
}

export function isCookieSafeRefresh(token: unknown): token is string {
  return typeof token === "string" && REFRESH_RE.test(token);
}

export function isSid(value: unknown): value is string {
  return typeof value === "string" && SID_RE.test(value);
}

/** `v1.<sid>.<refreshToken>`. */
export function refreshCookieValue(sid: string, refreshToken: string): string {
  return `v1.${sid}.${refreshToken}`;
}

export type RefreshCookie = { sid: string; refreshToken: string };

/** null if the value does not have the form `v1.<sid>.<rt>`. */
export function parseRefreshCookie(value: string): RefreshCookie | null {
  const m = REFRESH_COOKIE_RE.exec(value);
  return m ? { sid: m[1], refreshToken: m[2] } : null;
}

/** `Cookie` header → name → value (the first one if repeated). */
export function parseCookieHeader(header: string | null | undefined): Map<string, string> {
  const out = new Map<string, string>();
  if (!header) return out;
  for (const part of header.split(";")) {
    const eq = part.indexOf("=");
    if (eq <= 0) continue;
    const name = part.slice(0, eq).trim();
    let value = part.slice(eq + 1).trim();
    if (value.length >= 2 && value.startsWith('"') && value.endsWith('"')) value = value.slice(1, -1);
    if (name && !out.has(name)) out.set(name, value);
  }
  return out;
}

function isHeadersLike(value: unknown): value is { get(name: string): string | null } {
  return !!value && typeof (value as { get?: unknown }).get === "function";
}

/** Both values (or undefined), whatever the shape of `source`. */
export function readCookies(source: CookieSource | null | undefined, names: CookieNames): { refresh?: string; access?: string } {
  let header: string | null | undefined;
  if (typeof Request !== "undefined" && source instanceof Request) header = source.headers.get("cookie");
  else if (typeof Headers !== "undefined" && source instanceof Headers) header = source.get("cookie");
  else if (typeof source === "string") header = source;
  else if (source && typeof source === "object" && "headers" in source && isHeadersLike((source as { headers?: unknown }).headers)) {
    // A Request from another realm.
    header = (source as { headers: { get(name: string): string | null } }).headers.get("cookie");
  } else if (source && typeof (source as { get?: unknown }).get === "function") {
    const jar = source as { get(name: string): { value?: unknown } | undefined };
    const pick = (name: string) => {
      try {
        const v = jar.get(name)?.value;
        return typeof v === "string" && v !== "" ? v : undefined;
      } catch {
        return undefined;
      }
    };
    return { refresh: pick(names.refresh), access: pick(names.access) };
  } else {
    return {};
  }
  const map = parseCookieHeader(header);
  const refresh = map.get(names.refresh);
  const access = map.get(names.access);
  return { refresh: refresh || undefined, access: access || undefined };
}

/** `Set-Cookie` with `HttpOnly; SameSite=Lax; Path=/` (and `Secure` except in development). */
export function serializeCookie(name: string, value: string, maxAge: number, secure: boolean): string {
  const parts = [`${name}=${value}`, `Max-Age=${Math.max(0, Math.floor(maxAge))}`, "Path=/", "HttpOnly", "SameSite=Lax"];
  if (secure) parts.push("Secure");
  return parts.join("; ");
}

export function clearCookie(name: string, secure: boolean): string {
  return serializeCookie(name, "", 0, secure);
}
