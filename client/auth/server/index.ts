// `@vitral-dev/auth/server`: the HttpOnly cookie proxy and the SSR session reader, for Next.js or any
// other server with standard `Request`/`Response`. It imports neither `next` nor anything browser-only.
import { resolveOptions, type VitralAuthServerOptions } from "./config";
import type { CookieNames, CookieSource } from "./cookies";
import { jwksCache } from "./jwks";
import { createProxy } from "./proxy";
import { createSessionReader, type SessionOptions, type SessionStatus, type VitralSession } from "./session";

export interface VitralAuthServer {
  /** Route handler: `export const { GET, POST } = vitralAuth;` in `app/api/auth/[...path]/route.ts`. */
  GET(req: Request): Promise<Response>;
  POST(req: Request): Promise<Response>;
  /** `signedIn`, `stale` (a refresh cookie exists, the browser will restore), or `signedOut`. Never refreshes. */
  getSessionStatus(c: CookieSource, o?: SessionOptions): Promise<SessionStatus>;
  getSession(c: CookieSource, o?: SessionOptions): Promise<VitralSession | null>;
  /** Throws `VitralSessionRequired` (status 401) when there is no session. */
  requireSession(c: CookieSource, o?: SessionOptions): Promise<VitralSession>;
  cookieNames: CookieNames;
}

/**
 * The app's side of proxy mode: mount `GET` and `POST` on every path under `basePath`, and use
 * `createVitralProxyAuth` with the same `basePath` in the browser. Throws if an option is not valid.
 */
export function createVitralAuthServer(o: VitralAuthServerOptions): VitralAuthServer {
  const cfg = resolveOptions(o);
  const proxy = createProxy(cfg);
  const jwks = jwksCache({
    url: `${cfg.engine}/auth/.well-known/jwks.json`,
    fetch: cfg.fetch,
    now: cfg.now,
    ttlMs: cfg.jwksTtlMs,
  });
  const sessions = createSessionReader(cfg, jwks);
  const handle = (req: Request) => proxy.handle(req);
  return {
    GET: handle,
    POST: handle,
    getSessionStatus: sessions.getSessionStatus,
    getSession: sessions.getSession,
    requireSession: sessions.requireSession,
    cookieNames: { ...cfg.names },
  };
}

export type { VitralAuthServerOptions } from "./config";
export { type CookieNames, type CookieSource } from "./cookies";
export { VitralSessionRequired, type SessionOptions, type SessionStatus, type VitralSession } from "./session";
export { PROXY_ROUTES, EXCLUDED_ROUTES, type ProxyRoute, type RouteKind } from "./routes";
