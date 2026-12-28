// The proxy's route handler: forwards a fixed list of `/auth/*` routes to the engine, keeps the
// refresh token in an httpOnly cookie, and never returns it to the browser. Standard
// `Request`/`Response`/`Headers` only: it does not import `next`. Never logs bodies, cookies, or tokens.
import { decodeAccessToken, looksLikeJwt } from "../jwt";
import type { ResolvedConfig } from "./config";
import {
  MAX_ACCESS_COOKIE_BYTES,
  REFRESH_MAX_AGE,
  clearCookie,
  isCookieSafeRefresh,
  isSid,
  parseRefreshCookie,
  readCookies,
  refreshCookieValue,
  serializeCookie,
  type RefreshCookie,
} from "./cookies";
import { isIpLiteral } from "./ip";
import { PROXY_ROUTES, type ProxyRoute } from "./routes";

const MAX_BODY_BYTES = 16 * 1024;
const MAX_UPSTREAM_BYTES = 64 * 1024;
/** An access token with less than this left is not usable as a bearer to close a session. */
const BEARER_MARGIN_SEC = 10;
/** Signing out the previous session after a new sign-in is best-effort with this cap. */
const OLD_SESSION_SIGNOUT_MS = 2000;
/** The engine reads no more than this of a `User-Agent`. */
const MAX_USER_AGENT_CHARS = 512;
const BEARER_RE = /^Bearer ([A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]*)$/;

type Upstream = { status: number; body: unknown; retryAfter?: string };

type Ctx = {
  req: Request;
  route: ProxyRoute;
  path: string;
  refreshRaw?: string;
  refresh: RefreshCookie | null;
  access?: string;
  /** Well-formed bearer from the `Authorization` header. */
  bearer?: string;
  clientIp?: string;
  /** The browser's `User-Agent`, cleaned. The engine keeps only a browser and OS summary of it. */
  userAgent?: string;
  setCookies: string[];
};

class Reply {
  constructor(
    readonly status: number,
    readonly body: unknown,
    readonly retryAfter?: string,
  ) {}
}

function errorReply(status: number, message: string): Reply {
  return new Reply(status, { error: message });
}

const NOT_FOUND = () => errorReply(404, "route not found");
const BAD_METHOD = () => errorReply(405, "method not allowed");
const FORBIDDEN = () => errorReply(403, "origin not allowed");
const BAD_JSON = (status = 400) => errorReply(status, "invalid json");
const TOO_LARGE = () => errorReply(413, "the body exceeds the limit");
const INTERNAL = () => errorReply(502, "internal error");

function toResponse(reply: Reply, setCookies: string[]): Response {
  const headers = new Headers({
    "content-type": "application/json; charset=utf-8",
    "cache-control": "no-store",
    "x-content-type-options": "nosniff",
  });
  if (reply.retryAfter !== undefined && /^\d{1,9}$/.test(reply.retryAfter.trim())) {
    headers.set("retry-after", reply.retryAfter.trim());
  }
  for (const cookie of setCookies) headers.append("set-cookie", cookie);
  return new Response(JSON.stringify(reply.body), { status: reply.status, headers });
}

function isObject(value: unknown): value is Record<string, unknown> {
  return !!value && typeof value === "object" && !Array.isArray(value);
}

async function readCapped(stream: ReadableStream<Uint8Array> | null, cap: number): Promise<Uint8Array | "tooLarge" | "error"> {
  if (!stream) return new Uint8Array(0);
  const reader = stream.getReader();
  const chunks: Uint8Array[] = [];
  let size = 0;
  try {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      if (!value) continue;
      size += value.byteLength;
      if (size > cap) {
        void reader.cancel().catch(() => undefined);
        return "tooLarge";
      }
      chunks.push(value);
    }
  } catch {
    return "error";
  }
  const out = new Uint8Array(size);
  let at = 0;
  for (const chunk of chunks) {
    out.set(chunk, at);
    at += chunk.byteLength;
  }
  return out;
}

function parseJson(bytes: Uint8Array): unknown {
  try {
    return JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(bytes));
  } catch {
    return undefined;
  }
}

/** Printable ASCII only and at most `MAX_USER_AGENT_CHARS`. Undefined when nothing is left. */
function cleanUserAgent(raw: string | null): string | undefined {
  if (raw === null) return undefined;
  const text = raw.replace(/[^\x20-\x7e]/g, "").trim().slice(0, MAX_USER_AGENT_CHARS).trim();
  return text === "" ? undefined : text;
}

type Claims = { sub: string; sid: string; exp: number; iat?: number };

function claimsOf(token: unknown): Claims | null {
  if (!looksLikeJwt(token)) return null;
  const c = decodeAccessToken(token);
  if (!c?.sub || c.sub.length > 256 || !isSid(c.sid) || c.exp === undefined) return null;
  const out: Claims = { sub: c.sub, sid: c.sid, exp: c.exp };
  if (c.iat !== undefined) out.iat = c.iat;
  return out;
}

export interface ProxyHandler {
  handle(req: Request): Promise<Response>;
}

export function createProxy(cfg: ResolvedConfig): ProxyHandler {
  const { names, secure } = cfg;
  let warnedNoIp = false;
  const nowSec = () => Math.floor(cfg.now() / 1000);

  const clearBoth = (ctx: Ctx) => {
    ctx.setCookies = [clearCookie(names.refresh, secure), clearCookie(names.access, secure)];
  };

  /** Access cookie: `Max-Age` = its remaining lifetime. One that is too large or expired is not set. */
  const accessCookie = (token: string, claims: Claims): string => {
    const left = claims.exp - nowSec();
    if (left <= 0 || token.length > MAX_ACCESS_COOKIE_BYTES) return clearCookie(names.access, secure);
    return serializeCookie(names.access, token, left, secure);
  };

  /** The access token from the cookie, if it belongs to the refresh cookie's session and has more than `minLeft` s left. */
  const cookieAccess = (ctx: Ctx, minLeft: number): { token: string; claims: Claims } | null => {
    if (!ctx.access || !ctx.refresh) return null;
    const claims = claimsOf(ctx.access);
    if (!claims || claims.sid !== ctx.refresh.sid) return null;
    if (claims.exp - nowSec() <= minLeft) return null;
    return { token: ctx.access, claims };
  };

  async function upstream(
    method: "GET" | "POST",
    path: string,
    o: { body?: unknown; bearer?: string; clientIp?: string; userAgent?: string; timeoutMs: number },
  ): Promise<Upstream | null> {
    const headers = new Headers({ accept: "application/json" });
    if (method === "POST") headers.set("content-type", "application/json");
    if (o.bearer) headers.set("authorization", `Bearer ${o.bearer}`);
    if (o.clientIp) headers.set(cfg.clientIpHeader, o.clientIp);
    if (o.userAgent) headers.set("user-agent", o.userAgent);
    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), o.timeoutMs);
    try {
      const res = await cfg.fetch(`${cfg.engine}${path}`, {
        method,
        headers,
        body: method === "POST" ? JSON.stringify(o.body ?? {}) : undefined,
        redirect: "manual",
        cache: "no-store",
        signal: controller.signal,
      });
      if (res.status < 200 || (res.status >= 300 && res.status < 400) || res.status > 599) {
        void res.body?.cancel().catch(() => undefined);
        return null;
      }
      const bytes = await readCapped(res.body, MAX_UPSTREAM_BYTES);
      if (typeof bytes === "string") return null;
      const body = parseJson(bytes);
      if (body === undefined) return null;
      const out: Upstream = { status: res.status, body };
      const retryAfter = res.headers.get("retry-after");
      if (retryAfter !== null) out.retryAfter = retryAfter;
      return out;
    } catch {
      return null;
    } finally {
      clearTimeout(timer);
    }
  }

  const forward = (ctx: Ctx, path: string, o: { body?: unknown; bearer?: string; timeoutMs?: number }) =>
    upstream(ctx.route.method, path, {
      body: o.body,
      bearer: o.bearer,
      clientIp: ctx.clientIp,
      userAgent: ctx.userAgent,
      timeoutMs: o.timeoutMs ?? cfg.timeoutMs,
    }).then((res) => {
      if (res?.status === 429 && cfg.clientIp === "none" && !warnedNoIp) {
        warnedNoIp = true;
        console.warn('vitral auth proxy: 429 from the engine with clientIp "none"; all users share the same per-IP bucket');
      }
      return res;
    });

  /**
   * Applies to every forwarded response: strips `refreshToken`, sets the cookies, and adds
   * `expiresIn`. A refresh token that does not fit in a cookie is a 502 and nothing is set.
   */
  async function rewrite(ctx: Ctx, res: Upstream): Promise<Reply> {
    const body = res.body;
    if (!isObject(body)) return new Reply(res.status, body, res.retryAfter);
    const hasRefresh = Object.prototype.hasOwnProperty.call(body, "refreshToken");
    const refreshToken = body.refreshToken;
    delete body.refreshToken;
    if (res.status < 200 || res.status >= 300) return new Reply(res.status, body, res.retryAfter);
    const claims = claimsOf(body.accessToken);
    if (!claims) {
      if (hasRefresh) return INTERNAL();
      return new Reply(res.status, body);
    }
    const token = body.accessToken as string;
    if (hasRefresh) {
      if (!isCookieSafeRefresh(refreshToken)) return INTERNAL();
      const old = ctx.refresh;
      if (old && old.sid !== claims.sid) {
        // A new sign-in over another session's cookie: the previous session is closed (cap of 100).
        const prev = cookieAccess(ctx, BEARER_MARGIN_SEC);
        if (prev) await signOutOld(ctx, prev.token);
      }
      ctx.setCookies = [
        serializeCookie(names.refresh, refreshCookieValue(claims.sid, refreshToken), REFRESH_MAX_AGE, secure),
        accessCookie(token, claims),
      ];
    } else if (ctx.refresh && ctx.refresh.sid === claims.sid) {
      // Step-up (TOTP or passkey): only the access token, and only if it belongs to the cookie's session.
      ctx.setCookies = [accessCookie(token, claims)];
    }
    body.expiresIn = Math.max(0, claims.exp - nowSec());
    return new Reply(res.status, body);
  }

  async function signOutOld(ctx: Ctx, bearer: string): Promise<void> {
    let timer: ReturnType<typeof setTimeout> | undefined;
    const cap = new Promise<void>((resolve) => {
      timer = setTimeout(resolve, OLD_SESSION_SIGNOUT_MS);
    });
    const call = upstream("POST", "/auth/sign-out", {
      body: {},
      bearer,
      clientIp: ctx.clientIp,
      userAgent: ctx.userAgent,
      timeoutMs: OLD_SESSION_SIGNOUT_MS,
    }).then(
      () => undefined,
      () => undefined,
    );
    await Promise.race([call, cap]);
    clearTimeout(timer);
  }

  /** Origin present and exact, `Sec-Fetch-Site` same-origin if present, JSON, ≤ 16 KiB, an object. */
  async function gatePost(req: Request): Promise<Record<string, unknown> | Reply> {
    const origin = req.headers.get("origin");
    if (origin === null || !cfg.appOrigins.has(origin)) return FORBIDDEN();
    const site = req.headers.get("sec-fetch-site");
    if (site !== null && site !== "same-origin") return FORBIDDEN();
    const type = req.headers.get("content-type");
    const media = type === null ? "" : type.split(";")[0].trim().toLowerCase();
    if (media !== "application/json") return BAD_JSON(415);
    const length = req.headers.get("content-length");
    if (length !== null && !(Number(length) <= MAX_BODY_BYTES)) return TOO_LARGE();
    const bytes = await readCapped(req.body, MAX_BODY_BYTES);
    if (bytes === "tooLarge") return TOO_LARGE();
    if (bytes === "error") return BAD_JSON();
    const value = parseJson(bytes);
    if (!isObject(value)) return BAD_JSON();
    return value;
  }

  async function refreshRoute(ctx: Ctx, body: Record<string, unknown>): Promise<Reply> {
    if (ctx.refreshRaw === undefined) return errorReply(401, "NOT_LOGGED_IN");
    if (!ctx.refresh) {
      clearBoth(ctx);
      return errorReply(401, "NOT_LOGGED_IN");
    }
    if (body.reuse === true && ctx.access) {
      const claims = claimsOf(ctx.access);
      if (claims && claims.sid === ctx.refresh.sid && claims.iat !== undefined && claims.exp > claims.iat) {
        const left = claims.exp - nowSec();
        if (left > (claims.exp - claims.iat) / 2) return new Reply(200, { accessToken: ctx.access, expiresIn: left });
      }
    }
    const res = await forward(ctx, "/auth/token/refresh", {
      body: { refreshToken: ctx.refresh.refreshToken },
      timeoutMs: cfg.refreshTimeoutMs,
    });
    if (!res) return INTERNAL();
    if (res.status === 401) {
      const reply = await rewrite(ctx, res);
      clearBoth(ctx);
      return reply;
    }
    if (res.status >= 200 && res.status < 300) {
      // A 2xx without the token pair is a 502 and the cookies are kept.
      if (!isObject(res.body) || !claimsOf(res.body.accessToken) || !isCookieSafeRefresh(res.body.refreshToken)) {
        return INTERNAL();
      }
      const reply = await rewrite(ctx, res);
      if (!isObject(reply.body) || reply.status < 200 || reply.status >= 300) return reply;
      return new Reply(reply.status, { accessToken: reply.body.accessToken, expiresIn: reply.body.expiresIn });
    }
    return rewrite(ctx, res);
  }

  async function signOutRoute(ctx: Ctx): Promise<Reply> {
    const headerSid = ctx.bearer ? claimsOf(ctx.bearer)?.sid : undefined;
    // With an `Authorization` header from another session (the auth client closing the previous one after a
    // new sign-in), the cookies belong to the new session: leave them alone.
    const keepCookies = ctx.bearer !== undefined && ctx.refresh !== null && headerSid !== ctx.refresh.sid;
    let bearer = ctx.bearer;
    let failure: Reply | null = null;
    if (!bearer) {
      const fromCookie = cookieAccess(ctx, BEARER_MARGIN_SEC);
      if (fromCookie) bearer = fromCookie.token;
      else if (ctx.refresh) {
        // Rotating here is fine: the session is ending.
        const res = await forward(ctx, "/auth/token/refresh", {
          body: { refreshToken: ctx.refresh.refreshToken },
          timeoutMs: cfg.refreshTimeoutMs,
        });
        if (res && res.status >= 200 && res.status < 300 && isObject(res.body) && claimsOf(res.body.accessToken)) {
          bearer = res.body.accessToken as string;
        } else if (res && res.status === 401) {
          delete (res.body as Record<string, unknown> | null)?.refreshToken;
          failure = new Reply(401, isObject(res.body) ? res.body : { error: "NOT_LOGGED_IN" });
        } else {
          failure = INTERNAL();
        }
      }
    }
    if (!keepCookies) clearBoth(ctx);
    if (failure) return failure;
    if (!bearer) return new Reply(200, { ok: true });
    const res = await forward(ctx, "/auth/sign-out", { body: {}, bearer });
    if (!res) return INTERNAL();
    if (isObject(res.body)) delete res.body.refreshToken;
    return new Reply(res.status, res.body, res.retryAfter);
  }

  async function plainRoute(ctx: Ctx, body: Record<string, unknown> | undefined): Promise<Reply> {
    const res = await forward(ctx, ctx.path, { body, bearer: ctx.bearer });
    if (!res) return INTERNAL();
    const reply = await rewrite(ctx, res);
    if (
      ctx.path === "/auth/sessions/revoke" &&
      reply.status >= 200 &&
      reply.status < 300 &&
      ctx.refresh &&
      body?.sessionId === ctx.refresh.sid
    ) {
      clearBoth(ctx);
    }
    return reply;
  }

  function routeOf(req: Request): { path: string; route: ProxyRoute } | Reply {
    let pathname: string;
    try {
      pathname = new URL(req.url).pathname;
    } catch {
      return NOT_FOUND();
    }
    if (/%2f|%5c/i.test(pathname) || pathname.includes("//") || pathname.includes("\\")) return NOT_FOUND();
    if (!pathname.startsWith(`${cfg.basePath}/`)) return NOT_FOUND();
    let rest = pathname.slice(cfg.basePath.length);
    if (rest.length > 1 && rest.endsWith("/")) rest = rest.slice(0, -1);
    if (rest.split("/").some((seg) => seg === "." || seg === "..")) return NOT_FOUND();
    const route = PROXY_ROUTES.get(rest);
    if (!route) return NOT_FOUND();
    if (req.method !== route.method) return BAD_METHOD();
    return { path: rest, route };
  }

  function clientIpOf(req: Request): string | undefined {
    if (cfg.clientIp === "none") return undefined;
    try {
      const value = cfg.clientIp(req);
      return isIpLiteral(value) ? value : undefined;
    } catch {
      return undefined;
    }
  }

  async function handle(req: Request): Promise<Response> {
    const found = routeOf(req);
    if (found instanceof Reply) return toResponse(found, []);
    const { path, route } = found;
    let body: Record<string, unknown> | undefined;
    if (route.method === "POST") {
      const gated = await gatePost(req);
      if (gated instanceof Reply) return toResponse(gated, []);
      body = gated;
    } else {
      const origin = req.headers.get("origin");
      if (origin !== null && !cfg.appOrigins.has(origin)) return toResponse(FORBIDDEN(), []);
      const site = req.headers.get("sec-fetch-site");
      if (site !== null && site !== "same-origin") return toResponse(FORBIDDEN(), []);
    }
    const auth = req.headers.get("authorization");
    const m = auth === null ? null : BEARER_RE.exec(auth);
    const bearer = m && looksLikeJwt(m[1]) ? m[1] : undefined;
    if (route.method === "GET" && !bearer) return toResponse(errorReply(401, "token is required"), []);
    const cookies = readCookies(req, names);
    const ctx: Ctx = {
      req,
      route,
      path,
      refreshRaw: cookies.refresh,
      refresh: cookies.refresh === undefined ? null : parseRefreshCookie(cookies.refresh),
      access: cookies.access,
      bearer,
      clientIp: clientIpOf(req),
      userAgent: cleanUserAgent(req.headers.get("user-agent")),
      setCookies: [],
    };
    let reply: Reply;
    try {
      if (route.kind === "refresh") reply = await refreshRoute(ctx, body ?? {});
      else if (route.kind === "signout") reply = await signOutRoute(ctx);
      else reply = await plainRoute(ctx, body);
    } catch {
      reply = INTERNAL();
    }
    return toResponse(reply, ctx.setCookies);
  }

  return { handle };
}
