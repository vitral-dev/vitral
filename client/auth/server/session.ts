// `getSession()` for SSR: reads the access cookie and verifies it locally (ES256, JWKS). It never
// refreshes: the only thing that rotates tokens is the browser's refresh through the proxy.
import type { ResolvedConfig } from "./config";
import { parseRefreshCookie, readCookies, type CookieSource } from "./cookies";
import { verifyAccessToken, type JwksCache } from "./jwks";

export interface VitralSession {
  userId: string;
  sessionId: string;
  issuer: string;
  /** Access token expiry in ms, server clock. */
  expiresAt: number;
  amr?: string[];
  authTime?: number;
  claims: Record<string, unknown>;
  /** The access token from the cookie, for calling the engine from the server on the user's behalf. */
  accessToken: string;
}

export type SessionStatus =
  | { status: "signedIn"; session: VitralSession }
  /** There is a refresh cookie but the access token is missing or fails verification: the browser restores it. */
  | { status: "stale" }
  | { status: "signedOut" };

export interface SessionOptions {
  /** Also asks the engine (`GET /auth/sessions`) whether the session is still alive. One extra round trip. */
  live?: boolean;
}

export class VitralSessionRequired extends Error {
  readonly status = 401;
  constructor() {
    super("NOT_LOGGED_IN");
    this.name = "VitralSessionRequired";
  }
}

export interface SessionReader {
  getSessionStatus(c: CookieSource, o?: SessionOptions): Promise<SessionStatus>;
  getSession(c: CookieSource, o?: SessionOptions): Promise<VitralSession | null>;
  requireSession(c: CookieSource, o?: SessionOptions): Promise<VitralSession>;
}

const LIVE_TIMEOUT_MS = 3000;

export function createSessionReader(cfg: ResolvedConfig, jwks: JwksCache): SessionReader {
  /** true: alive; false: the engine answered 401; null: unknown (the local result stands). */
  async function live(token: string): Promise<boolean | null> {
    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), LIVE_TIMEOUT_MS);
    try {
      const res = await cfg.fetch(`${cfg.engine}/auth/sessions`, {
        method: "GET",
        headers: { accept: "application/json", authorization: `Bearer ${token}` },
        cache: "no-store",
        redirect: "manual",
        signal: controller.signal,
      });
      void res.body?.cancel().catch(() => undefined);
      if (res.status === 401) return false;
      return res.status >= 200 && res.status < 300 ? true : null;
    } catch {
      return null;
    } finally {
      clearTimeout(timer);
    }
  }

  async function getSessionStatus(c: CookieSource, o: SessionOptions = {}): Promise<SessionStatus> {
    const cookies = readCookies(c, cfg.names);
    if (cookies.refresh === undefined) return { status: "signedOut" };
    const refresh = parseRefreshCookie(cookies.refresh);
    // An unreadable cookie: the next refresh clears it and the browser signs out.
    if (!refresh) return { status: "signedOut" };
    if (!cookies.access) return { status: "stale" };
    let claims: Record<string, unknown> | null = null;
    try {
      claims = await verifyAccessToken(cookies.access, jwks, {
        audience: cfg.audience,
        issuer: cfg.issuer,
        nowSec: cfg.now() / 1000,
        leewaySec: cfg.leewaySec,
      });
    } catch {
      claims = null;
    }
    if (!claims || claims.sid !== refresh.sid) return { status: "stale" };
    if (o.live === true && (await live(cookies.access)) === false) return { status: "stale" };
    const session: VitralSession = {
      userId: claims.sub as string,
      sessionId: claims.sid as string,
      issuer: claims.iss as string,
      expiresAt: (claims.exp as number) * 1000,
      claims,
      accessToken: cookies.access,
    };
    if (Array.isArray(claims.amr) && claims.amr.every((item) => typeof item === "string")) session.amr = claims.amr as string[];
    if (typeof claims.auth_time === "number" && Number.isFinite(claims.auth_time)) session.authTime = claims.auth_time;
    return { status: "signedIn", session };
  }

  async function getSession(c: CookieSource, o?: SessionOptions): Promise<VitralSession | null> {
    const s = await getSessionStatus(c, o);
    return s.status === "signedIn" ? s.session : null;
  }

  async function requireSession(c: CookieSource, o?: SessionOptions): Promise<VitralSession> {
    const s = await getSession(c, o);
    if (!s) throw new VitralSessionRequired();
    return s;
  }

  return { getSessionStatus, getSession, requireSession };
}
