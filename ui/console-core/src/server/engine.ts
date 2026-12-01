/**
 * Server-to-engine calls.
 *
 * Every request to the engine is built here from scratch. Nothing from the
 * browser request is copied: no `Origin`, no `Sec-Fetch-*`, no `Cookie`, no
 * `User-Agent`. The engine refuses browser-looking requests on `/admin/*`
 * (`http_api::is_browser`), and that stays correct: the browser never talks
 * to `/admin/*`, only this server does.
 */

export type EngineFetch = (request: Request) => Promise<Response>;

/** Default timeout of an ordinary engine call, and of the response headers of a stream. */
export const DEFAULT_ENGINE_TIMEOUT_MS = 30_000;

export interface EngineClientOptions {
  /** Engine base URL, e.g. `http://127.0.0.1:8787`. */
  baseUrl: string;
  fetch?: EngineFetch;
  /**
   * Per-request timeout. Default 30 s. An ordinary call must finish within
   * it; a stream only has to deliver its response headers within it.
   */
  timeoutMs?: number;
  /** `X-Vitral-Actor` on engine requests (informational audit label). */
  actor?: string;
}

export interface EngineCall {
  method: string;
  /** Engine path, starting with `/`. Already percent-encoded. */
  path: string;
  token: string;
  query?: URLSearchParams;
  body?: ArrayBuffer;
  /**
   * A long-lived response (the NDJSON log follow). The timeout covers only
   * the wait for the response headers; the body then stays open until
   * `signal` aborts or the engine closes it.
   */
  stream?: boolean;
  /** Aborts a stream, for example the browser request's signal. Ignored on ordinary calls. */
  signal?: AbortSignal;
}

export interface EngineClient {
  readonly baseUrl: string;
  call(call: EngineCall): Promise<Response>;
}

export function createEngineClient(options: EngineClientOptions): EngineClient {
  const base = normalizeBaseUrl(options.baseUrl);
  const doFetch: EngineFetch = options.fetch ?? ((request) => fetch(request));
  const timeoutMs = options.timeoutMs ?? DEFAULT_ENGINE_TIMEOUT_MS;
  const actor = options.actor ?? "console";

  function build(call: EngineCall, accept: string, signal: AbortSignal): Request {
    const query = call.query && [...call.query.keys()].length > 0 ? `?${call.query.toString()}` : "";
    const headers = new Headers({
      accept,
      authorization: `Bearer ${call.token}`,
      "x-vitral-actor": actor,
    });
    if (call.body !== undefined) headers.set("content-type", "application/json");
    return new Request(`${base}${call.path}${query}`, {
      method: call.method,
      headers,
      body: call.body,
      redirect: "manual",
      signal,
    });
  }

  async function stream(call: EngineCall): Promise<Response> {
    const controller = new AbortController();
    const outer = call.signal;
    const follow = () => controller.abort(outer?.reason);
    if (outer?.aborted) follow();
    else outer?.addEventListener("abort", follow, { once: true });
    // Only the wait for the headers is timed: a quiet follow can send nothing for minutes.
    const timer = setTimeout(() => controller.abort(new DOMException("engine did not answer", "TimeoutError")), timeoutMs);
    try {
      return await doFetch(build(call, "application/x-ndjson, application/json", controller.signal));
    } catch (error) {
      outer?.removeEventListener("abort", follow);
      throw error;
    } finally {
      clearTimeout(timer);
    }
  }

  return {
    baseUrl: base,
    call(call) {
      if (call.stream) return stream(call);
      return doFetch(build(call, "application/json", AbortSignal.timeout(timeoutMs)));
    },
  };
}

/** Strip a trailing slash. Only `http:` and `https:` are accepted. */
export function normalizeBaseUrl(value: string): string {
  let url: URL;
  try {
    url = new URL(value);
  } catch {
    throw new Error(`VITRAL_URL is not a valid URL`);
  }
  if (url.protocol !== "http:" && url.protocol !== "https:") throw new Error("VITRAL_URL must be http or https");
  if (url.search || url.hash || url.username || url.password) {
    throw new Error("VITRAL_URL must not carry credentials, a query, or a fragment");
  }
  return `${url.origin}${url.pathname}`.replace(/\/+$/, "");
}

/** The engine serves `/metrics` only with a `VITRAL_METRICS_TOKEN` this long or longer. */
export const MIN_METRICS_TOKEN_LENGTH = 16;
const MAX_METRICS_TOKEN_LENGTH = 1024;

/**
 * The metrics token as the console can send it, or `null` when it is
 * unset, too short for the engine, or not one visible-ASCII word (it travels
 * in an HTTP header). Never logged and never echoed in an error.
 */
export function usableMetricsToken(value: string | null | undefined): string | null {
  if (typeof value !== "string") return null;
  if (value.length < MIN_METRICS_TOKEN_LENGTH || value.length > MAX_METRICS_TOKEN_LENGTH) return null;
  if (!/^[\x21-\x7e]+$/.test(value)) return null;
  return value;
}

export type TokenCheck =
  | { ok: true }
  | { ok: false; reason: "invalid_token" | "admin_disabled" | "engine_unreachable" | "engine_error" };

/**
 * Ask the engine whether `token` is accepted on `GET /admin/data/tables`.
 * 200 accepts it. 401 is a wrong token. 404 means the engine has no
 * `VITRAL_ADMIN_TOKEN` (the admin routes are not mounted).
 */
export async function checkAdminToken(engine: EngineClient, token: string): Promise<TokenCheck> {
  let response: Response;
  try {
    response = await engine.call({ method: "GET", path: "/admin/data/tables", token });
  } catch {
    return { ok: false, reason: "engine_unreachable" };
  }
  // The body is not needed; release it.
  await response.body?.cancel().catch(() => undefined);
  if (response.status === 200) return { ok: true };
  if (response.status === 401) return { ok: false, reason: "invalid_token" };
  if (response.status === 404) return { ok: false, reason: "admin_disabled" };
  return { ok: false, reason: "engine_error" };
}
