// Proxy mode: the browser talks to the app's route handler (`@vitral-dev/auth/server`),
// which keeps the refresh token in an httpOnly cookie. Nothing from `server/` is imported here.
import { VitralAuthClient, type VitralAuthOptions } from "./auth";
import { defaultEnv, type AuthEnv } from "./env";
import { pickLock, type LockManagerLike } from "./lock";
import { localStorageStorage, memoryStorage, storageKey, type TokenStorage } from "./storage";
import { deploymentOrigin, jsonTransport, type AuthTransport } from "./transport";

export interface ProxyTransportOptions {
  /** The same `basePath` as the server, e.g. `/api/auth`. */
  basePath: string;
  /** The app origin. Defaults to `globalThis.location.origin`. */
  origin?: string;
  fetch?: typeof fetch;
  /** Defaults to 6000 ms. */
  timeoutMs?: number;
  /** `/auth/token/refresh`. Defaults to 3000 ms (the proxy cuts its own off at 2500 ms). */
  refreshTimeoutMs?: number;
  setTimeout?: typeof setTimeout;
  clearTimeout?: typeof clearTimeout;
}

function checkBasePath(basePath: string): string {
  if (
    typeof basePath !== "string" ||
    !basePath.startsWith("/") ||
    basePath.length < 2 ||
    basePath.endsWith("/") ||
    basePath.includes("//") ||
    basePath.split("/").some((seg) => seg === "." || seg === "..")
  ) {
    throw new Error("basePath must start with / and must not end with /");
  }
  return basePath;
}

function appOrigin(origin: string | undefined): string {
  const raw = origin ?? (globalThis as { location?: { origin?: string } }).location?.origin;
  if (typeof raw !== "string" || raw === "" || raw === "null") {
    throw new Error("proxyTransport needs origin (there is no location)");
  }
  const parsed = new URL(raw);
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") throw new Error("origin must be http(s)://");
  return parsed.origin;
}

/**
 * Transport through the app's proxy: `${origin}${basePath}/auth/...`, with `credentials: "same-origin"`
 * so the httpOnly cookies are sent. `refreshTokenInJs: false`: the refresh is sent without a token.
 * Every POST carries a JSON body (`{}` if there is none).
 */
export function proxyTransport(o: ProxyTransportOptions): AuthTransport {
  const basePath = checkBasePath(o.basePath);
  // Without `origin`, `location` is read on the first `send`: creating the transport during SSR does not throw.
  const explicit = o.origin === undefined ? null : appOrigin(o.origin);
  return jsonTransport({
    base: explicit === null ? () => `${appOrigin(undefined)}${basePath}` : `${explicit}${basePath}`,
    fetch: o.fetch,
    timeoutMs: o.timeoutMs,
    refreshTimeoutMs: o.refreshTimeoutMs,
    setTimeout: o.setTimeout,
    clearTimeout: o.clearTimeout,
    credentials: "same-origin",
    refreshTokenInJs: false,
    alwaysPostBody: true,
  });
}

export type VitralProxyAuthOptions = Omit<VitralAuthOptions, "transport" | "storage"> & {
  basePath: string;
  origin?: string;
  /** Where the lease lives when there are no Web Locks. Defaults to localStorage (the lease holds no tokens). */
  leaseStorage?: TokenStorage | null;
  /**
   * Defaults to `typeof window !== "undefined"`. false (the server, during SSR of a `"use client"`
   * module): creating the client neither throws nor makes requests; it stays `loading`, with no
   * cross-tab channel. The real client is created in the browser.
   */
  browser?: boolean;
};

/**
 * Client in proxy mode, recommended for any app with a server.
 * The record lives in memory (`refreshToken: null`); the cross-tab lock
 * is Web Locks or, without them, a lease in localStorage; cross-tab notices use the same
 * `BroadcastChannel`. Browser-only: on the server it stays inert (see `browser`).
 */
export function createVitralProxyAuth(o: VitralProxyAuthOptions): VitralAuthClient {
  const { basePath, origin, leaseStorage, browser: browserOpt, ...rest } = o;
  const browser = browserOpt ?? typeof (globalThis as { window?: unknown }).window !== "undefined";
  if (!browser) {
    return new VitralAuthClient({
      ...rest,
      namespace: o.namespace ?? storageKey(deploymentOrigin(o.url)),
      storage: "memory",
      transport: proxyTransport({ basePath, origin, fetch: o.fetch }),
      locks: null,
      sync: false,
      restore: false,
    });
  }
  const env = { ...defaultEnv(), ...(o.env ?? {}) } as AuthEnv;
  const namespace = o.namespace ?? storageKey(deploymentOrigin(o.url));
  const locks =
    "locks" in o ? o.locks : (globalThis as { navigator?: { locks?: LockManagerLike } }).navigator?.locks;
  const lock =
    o.lock ??
    pickLock({ locks, storage: leaseStorage ?? localStorageStorage() ?? memoryStorage(), name: namespace, env });
  const transport = proxyTransport({
    basePath,
    origin,
    fetch: o.fetch,
    setTimeout: env.setTimeout,
    clearTimeout: env.clearTimeout,
  });
  return new VitralAuthClient({ ...rest, namespace, storage: "memory", transport, lock });
}
