/**
 * The console server: a backend-for-frontend in front of the engine.
 *
 * - `POST /api/session` takes the admin token once, checks it against the
 *   engine from this server, and answers with a sealed `HttpOnly` cookie.
 *   The token is not in the response body and is never sent back.
 * - `GET /api/session` says whether the cookie is a live session.
 * - `DELETE /api/session` signs out.
 * - `/api/engine/<engine path>` forwards an allowlisted engine route with
 *   `Authorization: Bearer <token from the session>`. The one exception is
 *   `GET /metrics`: it still needs a session, but the engine gets the
 *   console's own `VITRAL_METRICS_TOKEN` instead (see `metricsToken`).
 * - Every other `GET` is the page: `/login` is public, the rest redirect to
 *   `/login` without a session.
 *
 * Handlers use only `Request`/`Response` and Web Crypto. `src/host/main.ts`
 * binds them to `Bun.serve`; another runtime can mount `fetch` the same way.
 */

import { DEFAULT_MAX_BODY_BYTES, isStreamCall, matchEngineRoute, OSS_ENGINE_ROUTES, type EngineRoute } from "./engine-routes";
import { clientAddress, NO_TRUSTED_PROXIES, type TrustedProxies } from "./client-address";
import { checkAdminToken, createEngineClient, usableMetricsToken, type EngineClient, type EngineFetch } from "./engine";
import {
  AttemptLimiter,
  CONTENT_SECURITY_POLICY,
  errorJson,
  isSameOriginApiRequest,
  json,
  readBody,
  withSecurityHeaders,
} from "./http";
import { emptyAssets, isAssetName, renderPage, themeFrom, type AssetSource } from "./page";
import { createSessionStore, type SessionPayload, type SessionStore } from "./session";
import { ENGINE_PROXY_PREFIX, SESSION_PATH } from "../protocol";

export { ENGINE_PROXY_PREFIX };
export const MIN_ADMIN_TOKEN_LENGTH = 16;
const MAX_ADMIN_TOKEN_LENGTH = 1024;
const LOGIN_BODY_LIMIT = 8 * 1024;
const DEFAULT_SESSION_TTL_SECONDS = 8 * 60 * 60;

export interface ConsoleServerOptions {
  /** Engine base URL (`VITRAL_URL`). */
  engineUrl: string;
  /** Secret for sealing the session cookie, 32+ characters. */
  sessionSecret: string;
  /** Mark cookies `Secure` (and use the `__Host-` name). Turn off only for plain-HTTP development. */
  secureCookies: boolean;
  sessionTtlSeconds?: number;
  /** Engine routes the proxy allows. Default: `OSS_ENGINE_ROUTES` (data browser, logs, env vars, keys, SQL readers, and metrics). */
  engineRoutes?: readonly EngineRoute[];
  assets?: AssetSource;
  /** Replaces `fetch` for engine calls (tests). */
  engineFetch?: EngineFetch;
  /** Engine call timeout; for a log follow, only the wait for headers. Default 30 s. */
  engineTimeoutMs?: number;
  now?: () => number;
  /** Failed sign-ins allowed per client address and window. Default 10 per 5 minutes. */
  loginAttempts?: { max: number; windowMs: number };
  /**
   * Proxies allowed to name the client in a forwarded header. Default: none,
   * so the TCP peer is the limiter key and a forwarded header is ignored.
   */
  trustedProxies?: TrustedProxies;
  /**
   * `VITRAL_METRICS_TOKEN` (16+ characters, the engine's value), sent only on
   * routes marked `credential: "metrics"`. Unset or unusable: those routes
   * answer 503 `metrics_not_configured` and never reach the engine. It is
   * never logged, put in a cookie, or sent to the browser.
   */
  metricsToken?: string | null;
}

export interface RequestInfo {
  /**
   * The TCP peer address, from the server socket (never from a header).
   * The sign-in limiter keys on it, or on the forwarded client when the peer
   * is a trusted proxy. Missing means one shared bucket.
   */
  clientAddress?: string;
  /**
   * Called before a long-lived stream (a log follow) is returned. A host
   * with an idle timeout lifts it for this request here: the engine can stay
   * quiet for longer than that while it waits for new lines.
   */
  onStream?: () => void;
}

export interface ConsoleServer {
  fetch(request: Request, info?: RequestInfo): Promise<Response>;
  readonly engine: EngineClient;
  readonly sessions: SessionStore;
}

export function createConsoleServer(options: ConsoleServerOptions): ConsoleServer {
  const now = options.now ?? (() => Date.now());
  const engine = createEngineClient({ baseUrl: options.engineUrl, fetch: options.engineFetch, timeoutMs: options.engineTimeoutMs });
  const sessions = createSessionStore({
    secret: options.sessionSecret,
    ttlSeconds: options.sessionTtlSeconds ?? DEFAULT_SESSION_TTL_SECONDS,
    secure: options.secureCookies,
    now,
  });
  const routes = options.engineRoutes ?? OSS_ENGINE_ROUTES;
  const assets = options.assets ?? emptyAssets;
  const limits = options.loginAttempts ?? { max: 10, windowMs: 5 * 60 * 1000 };
  const limiter = new AttemptLimiter(limits.max, limits.windowMs, now);
  const trustedProxies = options.trustedProxies ?? NO_TRUSTED_PROXIES;
  const metricsToken = usableMetricsToken(options.metricsToken);

  async function handle(request: Request, info: RequestInfo): Promise<Response> {
    const url = new URL(request.url);
    const path = url.pathname;

    if (path === "/healthz") return new Response("ok", { headers: { "cache-control": "no-store" } });

    if (path === "/api" || path.startsWith("/api/")) {
      if (!isSameOriginApiRequest(request)) return errorJson(403, "forbidden", "Cross-site request refused.");
      if (path === SESSION_PATH) return sessionRoute(request, info);
      if (path.startsWith(`${ENGINE_PROXY_PREFIX}/`)) return proxyRoute(request, url, info);
      return errorJson(404, "not_found", "Not found.");
    }

    if (request.method !== "GET" && request.method !== "HEAD") {
      return new Response("Method not allowed", { status: 405, headers: { allow: "GET, HEAD" } });
    }

    if (path.startsWith("/assets/")) return assetRoute(path.slice("/assets/".length));
    if (path === "/favicon.svg") return (await assets.favicon()) ?? new Response("Not found", { status: 404 });

    const session = await sessions.read(request);
    if (path === "/login") {
      if (session) return redirect("/");
      return page(request);
    }
    if (!session) return redirect(loginUrl(path, url.search));
    return page(request);
  }

  async function sessionRoute(request: Request, info: RequestInfo): Promise<Response> {
    if (request.method === "POST") return signIn(request, info);
    if (request.method === "GET") {
      const session = await sessions.read(request);
      if (!session) return errorJson(401, "unauthorized", "Not signed in.");
      return json(200, { authenticated: true, expiresAt: new Date(session.exp * 1000).toISOString() });
    }
    if (request.method === "DELETE") {
      const session = await sessions.read(request);
      if (session) sessions.revoke(session);
      return json(200, { authenticated: false }, { headers: { "set-cookie": sessions.clearCookie() } });
    }
    return errorJson(405, "method_not_allowed", "Method not allowed.", { headers: { allow: "GET, POST, DELETE" } });
  }

  async function signIn(request: Request, info: RequestInfo): Promise<Response> {
    const key = clientAddress(info.clientAddress, trustedProxies, request.headers) ?? "unknown";
    const wait = limiter.retryAfter(key);
    if (wait > 0) {
      return errorJson(429, "rate_limited", "Too many failed sign-ins. Try again later.", {
        headers: { "retry-after": String(wait) },
      });
    }
    const body = await readBody(request, LOGIN_BODY_LIMIT);
    if (body === null) return errorJson(400, "invalid_request", "Request body is too large.");
    const token = parseToken(body);
    if (token === null) {
      limiter.fail(key);
      return errorJson(400, "invalid_token", `The admin token is at least ${MIN_ADMIN_TOKEN_LENGTH} characters.`);
    }
    if (/^(vak|vtk)_/.test(token)) {
      return errorJson(400, "wrong_credential", "Sign in with VITRAL_ADMIN_TOKEN, not an API or data-browser key.");
    }
    const check = await checkAdminToken(engine, token);
    if (!check.ok) {
      switch (check.reason) {
        case "invalid_token":
          limiter.fail(key);
          return errorJson(401, "invalid_token", "The engine did not accept this admin token.");
        case "admin_disabled":
          return errorJson(502, "admin_disabled", "The engine has no admin token configured (VITRAL_ADMIN_TOKEN).");
        case "engine_unreachable":
          return errorJson(502, "engine_unreachable", "The console cannot reach the engine at VITRAL_URL.");
        case "engine_error":
          return errorJson(502, "engine_error", "The engine returned an unexpected response.");
      }
    }
    limiter.reset(key);
    const { session, setCookie } = await sessions.create(token);
    return json(
      200,
      { authenticated: true, expiresAt: new Date(session.exp * 1000).toISOString() },
      { headers: { "set-cookie": setCookie } },
    );
  }

  async function proxyRoute(request: Request, url: URL, info: RequestInfo): Promise<Response> {
    const session = await sessions.read(request);
    if (!session) return engineError(401, "unauthorized", "Not signed in.");
    const rawPath = url.pathname.slice(ENGINE_PROXY_PREFIX.length);
    const match = matchEngineRoute(routes, request.method, rawPath);
    if (match.kind === "not_found") return engineError(404, "not_found", "Not found.");
    if (match.kind === "method_not_allowed") {
      return engineError(405, "method_not_allowed", "Method not allowed.", { allow: match.allow.join(", ") });
    }
    const { route, enginePath } = match;
    const usesMetricsToken = route.credential === "metrics";
    let token = session.token;
    if (usesMetricsToken) {
      if (metricsToken === null) return engineError(503, "metrics_not_configured", METRICS_NOT_CONFIGURED);
      token = metricsToken;
    }

    let body: ArrayBuffer | undefined;
    if (route.method === "POST" || route.method === "PUT") {
      const read = await readBody(request, route.maxBodyBytes ?? DEFAULT_MAX_BODY_BYTES);
      if (read === null) return engineError(400, "invalid_request", "Request body is too large.");
      body = read;
    }
    const query = new URLSearchParams();
    for (const name of route.query ?? []) {
      const value = url.searchParams.get(name);
      if (value !== null) query.set(name, value);
    }

    // A stream (log follow) ends when the browser goes away: its signal aborts the engine request.
    const stream = isStreamCall(route, query);
    let upstream: Response;
    try {
      upstream = await engine.call({
        method: route.method,
        path: enginePath,
        token,
        query,
        body,
        stream,
        signal: stream ? request.signal : undefined,
      });
    } catch {
      return engineError(502, "internal", "The console cannot reach the engine.");
    }
    if (usesMetricsToken && (upstream.status === 401 || upstream.status === 404)) {
      // About the metrics token, not the session: the operator stays signed in.
      await upstream.body?.cancel().catch(() => undefined);
      if (upstream.status === 404) return engineError(404, "metrics_disabled", METRICS_DISABLED_ON_ENGINE);
      return engineError(502, "metrics_token_rejected", METRICS_TOKEN_REJECTED);
    }
    if (upstream.status === 401) {
      // The admin token changed on the engine: this session is over.
      await upstream.body?.cancel().catch(() => undefined);
      return endSession(session);
    }
    if (stream && upstream.ok) info.onStream?.();
    return relay(upstream, stream);
  }

  function endSession(session: SessionPayload): Response {
    sessions.revoke(session);
    return engineError(401, "unauthorized", "The session ended. Sign in again.", { "set-cookie": sessions.clearCookie() });
  }

  async function assetRoute(name: string): Promise<Response> {
    if (!isAssetName(name)) return new Response("Not found", { status: 404 });
    return (await assets.asset(name)) ?? new Response("Not found", { status: 404 });
  }

  function page(request: Request): Response {
    return new Response(request.method === "HEAD" ? null : renderPage(themeFrom(request)), {
      headers: {
        "content-type": "text/html; charset=utf-8",
        "cache-control": "no-store",
        "content-security-policy": CONTENT_SECURITY_POLICY,
      },
    });
  }

  return {
    engine,
    sessions,
    async fetch(request, info = {}) {
      let response: Response;
      try {
        response = await handle(request, info);
      } catch {
        // Never echo a cause: it could carry a header or a body.
        response = errorJson(500, "internal", "Internal error.");
      }
      return withSecurityHeaders(response);
    },
  };
}

const METRICS_NOT_CONFIGURED =
  "Metrics are not configured on this console. Set VITRAL_METRICS_TOKEN (16+ characters) on the console, with the same value as the engine.";
const METRICS_DISABLED_ON_ENGINE =
  "The engine has no metrics endpoint (it answered 404). Set VITRAL_METRICS_TOKEN (16+ characters) on the engine, with the same value as the console.";
const METRICS_TOKEN_REJECTED =
  "The engine rejected the console's metrics token (it answered 401). Set the same VITRAL_METRICS_TOKEN on the engine and the console.";

/**
 * Only the headers the pages read come back from the engine. The body is
 * passed on as a stream, never buffered, so a log follow reaches the browser
 * line by line (an engine `{"error":…}` line included).
 */
function relay(upstream: Response, stream = false): Response {
  const headers = new Headers({ "cache-control": "no-store" });
  for (const name of ["content-type", "retry-after"]) {
    const value = upstream.headers.get(name);
    if (value !== null) headers.set(name, value);
  }
  // Asks a buffering reverse proxy (nginx and the like) to pass each line on as it comes.
  if (stream) headers.set("x-accel-buffering", "no");
  return new Response(upstream.body, { status: upstream.status, headers });
}

/** Errors on the proxy use the engine's `{ error: { code, message } }` shape so the data browser can read `code`. */
function engineError(status: number, code: string, message: string, headers?: Record<string, string>): Response {
  return errorJson(status, code, message, { headers });
}

function parseToken(body: ArrayBuffer): string | null {
  let value: unknown;
  try {
    value = JSON.parse(new TextDecoder().decode(body));
  } catch {
    return null;
  }
  if (typeof value !== "object" || value === null) return null;
  const token = (value as { token?: unknown }).token;
  if (typeof token !== "string") return null;
  const trimmed = token.trim();
  if (trimmed.length < MIN_ADMIN_TOKEN_LENGTH || trimmed.length > MAX_ADMIN_TOKEN_LENGTH) return null;
  // It travels in an HTTP header: visible ASCII only.
  if (!/^[\x21-\x7e]+$/.test(trimmed)) return null;
  return trimmed;
}

function redirect(location: string): Response {
  return new Response(null, { status: 302, headers: { location, "cache-control": "no-store" } });
}

function loginUrl(path: string, search: string): string {
  if (path === "/") return "/login";
  return `/login?next=${encodeURIComponent(`${path}${search}`)}`;
}
