import { cookieNames, type CookieNames } from "./cookies";

export interface VitralAuthServerOptions {
  /** The engine's http(s) origin, server to server (a private network is recommended). */
  engineUrl: string;
  /** `native.applicationID`. */
  audience: string;
  /** The `auth_issuer` UUID. If given, it is compared with `iss` (the signature already binds the token to this JWKS). */
  issuer?: string;
  /** Exact origins allowed to POST. They are normalized (lowercase, no default port, no path). */
  appOrigins: string[];
  /** As it appears in the pathname of `request.url` (includes Next's `basePath`). Starts with `/`, no trailing `/`. */
  basePath: string;
  /**
   * The client IP for the engine's rate limits, or `"none"`. Required on purpose: without it,
   * all users share the Next server's per-IP bucket.
   */
  clientIp: ((req: Request) => string | null | undefined) | "none";
  /** Defaults to `x-vitral-client-ip`. The engine reads it via `VITRAL_TRUSTED_PROXY_HEADER`. */
  clientIpHeader?: string;
  /** Defaults to true. false only with `http://localhost`, `127.0.0.1`, or `[::1]` origins. */
  secure?: boolean;
  fetch?: typeof fetch;
  /** ms. */
  now?: () => number;
  /** Defaults to 8000 ms. */
  timeoutMs?: number;
  /** `/auth/token/refresh`. Defaults to 2500 ms: the proxy answers 502 before the browser gives up (3 s). */
  refreshTimeoutMs?: number;
  /** Defaults to 600 000 ms. */
  jwksTtlMs?: number;
  /** Leeway on `exp`, in seconds. Defaults to 30. */
  leewaySec?: number;
}

export interface ResolvedConfig {
  engine: string;
  audience: string;
  issuer?: string;
  appOrigins: ReadonlySet<string>;
  basePath: string;
  clientIp: ((req: Request) => string | null | undefined) | "none";
  clientIpHeader: string;
  secure: boolean;
  fetch: typeof fetch;
  now: () => number;
  timeoutMs: number;
  refreshTimeoutMs: number;
  jwksTtlMs: number;
  leewaySec: number;
  names: CookieNames;
}

const LOCAL_HOSTS = new Set(["localhost", "127.0.0.1", "[::1]"]);

/** Headers the proxy sets toward the engine (or that `fetch` sets): `clientIpHeader` must not override them. */
const RESERVED_UPSTREAM_HEADERS = new Set([
  "accept",
  "accept-encoding",
  "authorization",
  "connection",
  "content-encoding",
  "content-length",
  "content-type",
  "cookie",
  "expect",
  "host",
  "keep-alive",
  "origin",
  "proxy-authorization",
  "te",
  "trailer",
  "transfer-encoding",
  "upgrade",
  "user-agent",
]);

export function normalizeOrigin(raw: string): string {
  let url: URL;
  try {
    url = new URL(raw);
  } catch {
    throw new Error("invalid appOrigins: origin");
  }
  if (url.protocol !== "http:" && url.protocol !== "https:") throw new Error("appOrigins: must be http(s)://");
  if (url.username || url.password || (url.pathname !== "/" && url.pathname !== "") || url.search || url.hash) {
    throw new Error("appOrigins: origin only, no path or query");
  }
  return url.origin;
}

function positive(value: number | undefined, fallback: number, name: string): number {
  if (value === undefined) return fallback;
  if (typeof value !== "number" || !Number.isFinite(value) || value <= 0) throw new Error(`${name} must be positive`);
  return value;
}

export function resolveOptions(o: VitralAuthServerOptions): ResolvedConfig {
  let engineUrl: URL;
  try {
    engineUrl = new URL(o.engineUrl);
  } catch {
    throw new Error("invalid engineUrl");
  }
  if (engineUrl.protocol !== "http:" && engineUrl.protocol !== "https:") throw new Error("engineUrl must be http(s)://");
  if (
    engineUrl.username ||
    engineUrl.password ||
    (engineUrl.pathname !== "/" && engineUrl.pathname !== "") ||
    engineUrl.search ||
    engineUrl.hash
  ) {
    throw new Error("engineUrl: origin only (http(s)://host[:port]), no path, query, or credentials");
  }
  if (typeof o.audience !== "string" || o.audience === "") throw new Error("audience is required");
  if (o.issuer !== undefined && (typeof o.issuer !== "string" || o.issuer === "")) throw new Error("empty issuer");
  if (!Array.isArray(o.appOrigins) || o.appOrigins.length === 0) throw new Error("appOrigins is required");
  const origins = new Set(o.appOrigins.map(normalizeOrigin));
  const basePath = o.basePath;
  if (
    typeof basePath !== "string" ||
    !basePath.startsWith("/") ||
    basePath.length < 2 ||
    basePath.endsWith("/") ||
    basePath.includes("//") ||
    /%|\\/.test(basePath) ||
    basePath.split("/").some((seg) => seg === "." || seg === "..")
  ) {
    throw new Error("basePath must start with / and must not end with /");
  }
  if (o.clientIp !== "none" && typeof o.clientIp !== "function") {
    throw new Error('clientIp is required: a function or "none"');
  }
  const clientIpHeader = (o.clientIpHeader ?? "x-vitral-client-ip").toLowerCase();
  if (!/^[a-z0-9-]{1,64}$/.test(clientIpHeader)) throw new Error("invalid clientIpHeader");
  if (RESERVED_UPSTREAM_HEADERS.has(clientIpHeader)) {
    throw new Error(`clientIpHeader cannot be ${clientIpHeader}: the proxy already sends it to the engine`);
  }
  const secure = o.secure !== false;
  if (!secure) {
    for (const origin of origins) {
      const url = new URL(origin);
      if (url.protocol !== "http:" || !LOCAL_HOSTS.has(url.hostname)) {
        throw new Error("secure: false is only allowed with http://localhost, http://127.0.0.1, or http://[::1] origins");
      }
    }
  }
  const out: ResolvedConfig = {
    engine: engineUrl.origin,
    audience: o.audience,
    appOrigins: origins,
    basePath,
    clientIp: o.clientIp,
    clientIpHeader,
    secure,
    fetch: o.fetch ?? globalThis.fetch.bind(globalThis),
    now: o.now ?? Date.now.bind(Date),
    timeoutMs: positive(o.timeoutMs, 8000, "timeoutMs"),
    refreshTimeoutMs: positive(o.refreshTimeoutMs, 2500, "refreshTimeoutMs"),
    jwksTtlMs: positive(o.jwksTtlMs, 600_000, "jwksTtlMs"),
    leewaySec: o.leewaySec === undefined ? 30 : Math.max(0, o.leewaySec),
    names: cookieNames(secure),
  };
  if (o.issuer !== undefined) out.issuer = o.issuer;
  return out;
}
