import { NETWORK_MESSAGE, TIMEOUT_MESSAGE, VitralAuthError, parseRetryAfter } from "./errors";

export type AuthPath = `/auth/${string}`;

export interface AuthRequest {
  method: "GET" | "POST";
  path: AuthPath;
  body?: unknown;
  /** Bearer for the native access token. */
  accessToken?: string;
  signal?: AbortSignal;
}

export interface AuthResponse {
  status: number;
  body: unknown;
  /** `Retry-After` in seconds, if present. */
  retryAfter?: number;
}

/**
 * How requests to `/auth/*` go out. The direct transport talks to the engine and the refresh
 * token lives in JS. A proxy keeps it in an httpOnly cookie: then `refreshTokenInJs` is
 * false, the refresh is sent as `{}`, and the response may not include `refreshToken`.
 */
export interface AuthTransport {
  readonly refreshTokenInJs: boolean;
  /** Throws a `network` or `timeout` `VitralAuthError` if there was no response. */
  send(req: AuthRequest): Promise<AuthResponse>;
}

/** HTTP origin of the deployment: `ws(s)://` becomes `http(s)://`; path, query, and hash are dropped. */
export function deploymentOrigin(url: string): string {
  const parsed = new URL(url);
  if (parsed.protocol === "ws:") parsed.protocol = "http:";
  else if (parsed.protocol === "wss:") parsed.protocol = "https:";
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
    throw new Error("the deployment URL must be http(s):// or ws(s)://");
  }
  return parsed.origin;
}

export interface DirectTransportOptions {
  url: string;
  fetch?: typeof fetch;
  /** Defaults to 6000 ms. Every route except `/auth/token/refresh`. */
  timeoutMs?: number;
  /**
   * `/auth/token/refresh`. Defaults to 3000 ms: an attempt that times out and its retry at +300 ms
   * are both sent within 3.3 s of the first, inside the engine's 5 s grace period.
   */
  refreshTimeoutMs?: number;
  setTimeout?: typeof setTimeout;
  clearTimeout?: typeof clearTimeout;
}

export function directTransport(o: DirectTransportOptions): AuthTransport {
  return jsonTransport({
    ...o,
    base: deploymentOrigin(o.url),
    credentials: "omit",
    refreshTokenInJs: true,
    alwaysPostBody: false,
  });
}

/** What `directTransport` and `proxyTransport` (`proxy.ts`) have in common. */
export interface JsonTransportOptions extends Omit<DirectTransportOptions, "url"> {
  /**
   * Origin plus prefix: the URL is `${base}${req.path}`. A function is called on the first `send`
   * (not when the transport is created) and its value is cached; if it throws, that `send` throws and the next one retries.
   */
  base: string | (() => string);
  credentials: RequestCredentials;
  refreshTokenInJs: boolean;
  /** A POST without `body` still sends `{}` (the proxy requires JSON on every POST). */
  alwaysPostBody: boolean;
}

export function jsonTransport(o: JsonTransportOptions): AuthTransport {
  const resolveBase = o.base;
  let base: string | null = typeof resolveBase === "string" ? resolveBase : null;
  const getBase = (): string => (base ??= (resolveBase as () => string)());
  const doFetch: typeof fetch = o.fetch ?? globalThis.fetch.bind(globalThis);
  const timeoutMs = o.timeoutMs ?? 6000;
  const refreshTimeoutMs = o.refreshTimeoutMs ?? 3000;
  const arm = o.setTimeout ?? globalThis.setTimeout.bind(globalThis);
  const disarm = o.clearTimeout ?? globalThis.clearTimeout.bind(globalThis);
  return {
    refreshTokenInJs: o.refreshTokenInJs,
    async send(req) {
      const url = `${getBase()}${req.path}`;
      const controller = new AbortController();
      let timedOut = false;
      const timer = arm(() => {
        timedOut = true;
        controller.abort();
      }, req.path === "/auth/token/refresh" ? refreshTimeoutMs : timeoutMs);
      const onAbort = () => controller.abort();
      if (req.signal) {
        if (req.signal.aborted) controller.abort();
        else req.signal.addEventListener("abort", onAbort, { once: true });
      }
      const sent = req.body === undefined && o.alwaysPostBody && req.method === "POST" ? {} : req.body;
      const headers: Record<string, string> = {};
      if (sent !== undefined) headers["content-type"] = "application/json";
      if (req.accessToken) headers.authorization = `Bearer ${req.accessToken}`;
      try {
        let response: Response;
        try {
          response = await doFetch(url, {
            method: req.method,
            headers,
            body: sent === undefined ? undefined : JSON.stringify(sent),
            credentials: o.credentials,
            cache: "no-store",
            redirect: "error",
            signal: controller.signal,
          });
        } catch {
          throw timedOut || controller.signal.aborted
            ? new VitralAuthError("timeout", TIMEOUT_MESSAGE)
            : new VitralAuthError("network", NETWORK_MESSAGE);
        }
        let text = "";
        try {
          text = await response.text();
        } catch {
          throw timedOut
            ? new VitralAuthError("timeout", TIMEOUT_MESSAGE)
            : new VitralAuthError("network", NETWORK_MESSAGE);
        }
        let body: unknown = null;
        if (text !== "") {
          try {
            body = JSON.parse(text);
          } catch {
            body = null;
          }
        }
        const out: AuthResponse = { status: response.status, body };
        const retryAfter = parseRetryAfter(response.headers.get("retry-after"));
        if (retryAfter !== undefined) out.retryAfter = retryAfter;
        return out;
      } finally {
        disarm(timer);
        req.signal?.removeEventListener("abort", onAbort);
      }
    },
  };
}
