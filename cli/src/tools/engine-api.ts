// The only way a tool talks to the engine. It knows the routes the tools may call and the
// credential each one takes, so a tool cannot:
//   - send the admin token to `/api` or the server key to `/admin` (the credential comes from the
//     route, not from the caller);
//   - reach a route that writes data or reveals values (`/admin/data/.../writes`, `/reveal`), reset
//     the metrics (`POST /metrics`), run an action, or deploy;
//   - create or revoke a server key (`POST /admin/keys`, `DELETE /admin/keys/{nameOrId}`) unless the
//     API was built with key management on (`VITRAL_ALLOW_KEY_MANAGEMENT`); data-browser keys
//     (`/admin/admin-keys`) are never reachable;
//   - send anything while the safety policy blocks the engine.
// Requests carry the same headers as `deploy` (`requestHeaders`: bearer, JSON, a CLI User-Agent;
// nothing a browser would add).
import {
  type HttpResponse,
  nodeStreamTransport,
  nodeTransport,
  requestHeaders,
  StreamCutError,
  type StreamTransport,
  type Transport,
} from "../http.ts";
import { MissingCredentialError, SafetyError, ToolError } from "./errors.ts";
import { scrubMessage } from "./secrets.ts";

export type Method = "GET" | "POST" | "PUT" | "DELETE";
export type Auth = "admin" | "metrics" | "key" | "none";

export interface Credentials {
  /** `VITRAL_ADMIN_TOKEN` */
  admin?: string;
  /** `VITRAL_METRICS_TOKEN` */
  metrics?: string;
  /** `VITRAL_KEY`: a server key (`vtk_…`), the only credential `/api/query` and `/api/mutation` take. */
  key?: string;
}

interface Route {
  method: Method;
  path: RegExp;
  auth: Auth;
}

/** Every request a tool can make. Read-only except the env routes and `/api/mutation`. */
export const ROUTES: readonly Route[] = [
  { method: "GET", path: /^\/health$/, auth: "none" },
  { method: "GET", path: /^\/admin\/functions$/, auth: "admin" },
  { method: "GET", path: /^\/admin\/components$/, auth: "admin" },
  { method: "GET", path: /^\/admin\/data\/tables$/, auth: "admin" },
  // The data browser's page and count: read-only transactions, bound parameters (databrowse.rs).
  { method: "POST", path: /^\/admin\/data\/tables\/[^/]+\/rows$/, auth: "admin" },
  { method: "POST", path: /^\/admin\/data\/tables\/[^/]+\/count$/, auth: "admin" },
  { method: "GET", path: /^\/admin\/env$/, auth: "admin" },
  { method: "GET", path: /^\/admin\/env\/[A-Za-z0-9_]+$/, auth: "admin" },
  { method: "PUT", path: /^\/admin\/env\/[A-Za-z0-9_]+$/, auth: "admin" },
  { method: "DELETE", path: /^\/admin\/env\/[A-Za-z0-9_]+$/, auth: "admin" },
  { method: "GET", path: /^\/admin\/logs$/, auth: "admin" },
  { method: "GET", path: /^\/admin\/keys$/, auth: "admin" },
  { method: "GET", path: /^\/metrics$/, auth: "metrics" },
  { method: "POST", path: /^\/api\/(query|mutation)$/, auth: "key" },
];

/**
 * The routes that issue and revoke server keys. They are not in `ROUTES`: an `EngineApi` has them
 * only when it is built with key management on. The name or id is 1-64 of `A-Za-z0-9_.-` and is
 * never `.` or `..`; a key itself (`vtk_` plus 64 hex characters) is too long to match.
 */
export const KEY_MANAGEMENT_ROUTES: readonly Route[] = [
  { method: "POST", path: /^\/admin\/keys$/, auth: "admin" },
  { method: "DELETE", path: /^\/admin\/keys\/(?!\.{1,2}$)[A-Za-z0-9_.-]{1,64}$/, auth: "admin" },
];

export interface ApiRequest {
  method: Method;
  /** The path, with parts already percent-encoded. */
  route: string;
  query?: Record<string, string | number | undefined>;
  body?: unknown;
  /** Statuses to return instead of throwing (`status` looks at 401 and 404 itself). */
  accept?: readonly number[];
}

export interface ApiResponse {
  status: number;
  /** The answer parsed as JSON, or `undefined` when it is not JSON. */
  json: unknown;
  text: string;
}

export const REQUEST_TIMEOUT_MS = 30_000;
export const MAX_RESPONSE_BYTES = 16 * 1024 * 1024;
/** The longest single line of a stream. The stream as a whole has no cap and no timeout. */
export const MAX_STREAM_LINE_BYTES = 4 * 1024 * 1024;

/** A `GET` whose answer stays open and is read line by line (`logs --follow`). */
export interface StreamApiRequest {
  route: string;
  query?: Record<string, string | number | undefined>;
  /** Called for each line, as it arrives. If it throws, the stream is closed and `stream` rethrows. */
  onLine: (line: string) => void;
  /** Aborting closes the stream; `stream` then returns normally. */
  signal: AbortSignal;
}

export class EngineApi {
  constructor(
    readonly baseUrl: string,
    private readonly credentials: Credentials,
    private readonly transport: Transport = nodeTransport,
    /** `null`: allowed. A string: the reason every request is refused. */
    private readonly blocked: string | null = null,
    private readonly streamTransport: StreamTransport = nodeStreamTransport,
    /** Also allow `POST /admin/keys` and `DELETE /admin/keys/{nameOrId}`. Off unless the policy says so. */
    private readonly allowKeyManagement: boolean = false,
  ) {}

  private routes(): readonly Route[] {
    return this.allowKeyManagement ? [...ROUTES, ...KEY_MANAGEMENT_ROUTES] : ROUTES;
  }

  /** The same engine, with every request refused for `reason`. */
  blockedFor(reason: string): EngineApi {
    return new EngineApi(this.baseUrl, this.credentials, this.transport, reason, this.streamTransport, this.allowKeyManagement);
  }

  private secrets(): string[] {
    return [this.credentials.admin, this.credentials.metrics, this.credentials.key].filter(
      (secret): secret is string => secret !== undefined,
    );
  }

  async request(req: ApiRequest): Promise<ApiResponse> {
    const route = this.routes().find((r) => r.method === req.method && r.path.test(req.route));
    // A tool asking for a route that is not listed is a bug in the tool, never a user mistake.
    if (route === undefined) throw new Error(`engine route not allowed: ${req.method} ${req.route}`);
    if (this.blocked !== null) throw new SafetyError(this.blocked);
    const token = this.tokenFor(route.auth);
    const body = req.body === undefined ? "" : JSON.stringify(req.body);
    const query = new URLSearchParams();
    for (const [name, value] of Object.entries(req.query ?? {})) {
      if (value !== undefined) query.set(name, String(value));
    }
    const suffix = query.size === 0 ? "" : `?${query.toString()}`;
    const headers = requestHeaders(token ?? "", body);
    if (token === undefined) delete headers.authorization;
    let res: HttpResponse;
    try {
      res = await this.transport({
        url: `${this.baseUrl}${req.route}${suffix}`,
        method: req.method,
        headers,
        body,
        timeoutMs: REQUEST_TIMEOUT_MS,
        maxResponseBytes: MAX_RESPONSE_BYTES,
      });
    } catch (err) {
      const reason = err instanceof Error ? err.message : String(err);
      throw new ToolError(
        scrubMessage(`cannot reach the engine at ${this.baseUrl}: ${reason}`, this.secrets()),
        0,
        "unreachable",
      );
    }
    let json: unknown;
    try {
      json = JSON.parse(res.text);
    } catch {
      json = undefined;
    }
    if (res.status < 200 || res.status > 299) {
      if (req.accept?.includes(res.status) === true) return { status: res.status, json, text: res.text };
      throw this.failure(route.auth, res.status, json, res.text, req.route);
    }
    return { status: res.status, json, text: res.text };
  }

  /**
   * Opens a `GET` on an allowed route and hands each line of the answer to `onLine` until the
   * engine ends the stream or `signal` aborts. The same checks as `request` come first (route
   * allow-list, the safety gate, the credential). There is no timeout: a quiet stream is not a dead
   * one, and the engine may send nothing until the first line exists.
   */
  async stream(req: StreamApiRequest): Promise<void> {
    const route = this.routes().find((r) => r.method === "GET" && r.path.test(req.route));
    if (route === undefined) throw new Error(`engine route not allowed: GET ${req.route}`);
    if (this.blocked !== null) throw new SafetyError(this.blocked);
    const token = this.tokenFor(route.auth);
    const query = new URLSearchParams();
    for (const [name, value] of Object.entries(req.query ?? {})) {
      if (value !== undefined) query.set(name, String(value));
    }
    const suffix = query.size === 0 ? "" : `?${query.toString()}`;
    const headers: Record<string, string> = { ...requestHeaders(token ?? "", ""), accept: "application/x-ndjson" };
    if (token === undefined) delete headers.authorization;
    // An error thrown by `onLine` closes the stream, then comes out of here unchanged.
    const stop = new AbortController();
    const relay = () => stop.abort();
    if (req.signal.aborted) stop.abort();
    else req.signal.addEventListener("abort", relay, { once: true });
    let thrown: { error: unknown } | undefined;
    let res;
    try {
      res = await this.streamTransport({
        url: `${this.baseUrl}${req.route}${suffix}`,
        method: "GET",
        headers,
        body: "",
        signal: stop.signal,
        maxLineBytes: MAX_STREAM_LINE_BYTES,
        onLine: (line) => {
          if (thrown !== undefined) return;
          try {
            req.onLine(line);
          } catch (error) {
            thrown = { error };
            stop.abort();
          }
        },
      });
    } catch (err) {
      if (thrown !== undefined) throw thrown.error;
      const reason = err instanceof Error ? err.message : String(err);
      // The engine had answered: the stream was cut, which is not the same as an engine that is down.
      if (err instanceof StreamCutError) {
        throw new ToolError(
          scrubMessage(`the log stream from ${this.baseUrl} was cut: ${reason}`, this.secrets()),
          0,
          "stream_dropped",
        );
      }
      throw new ToolError(
        scrubMessage(`cannot reach the engine at ${this.baseUrl}: ${reason}`, this.secrets()),
        0,
        "unreachable",
      );
    } finally {
      req.signal.removeEventListener("abort", relay);
    }
    if (thrown !== undefined) throw thrown.error;
    if (!res.aborted && (res.status < 200 || res.status > 299)) {
      let json: unknown;
      try {
        json = JSON.parse(res.text);
      } catch {
        json = undefined;
      }
      throw this.failure(route.auth, res.status, json, res.text, req.route);
    }
  }

  /** Throws `MissingCredentialError` if the credential for `auth` was not given, before any request. */
  requires(auth: Auth): void {
    this.tokenFor(auth);
  }

  private tokenFor(auth: Auth): string | undefined {
    if (auth === "none") return undefined;
    const given = auth === "admin" ? this.credentials.admin : auth === "metrics" ? this.credentials.metrics : this.credentials.key;
    if (given !== undefined) return given;
    if (auth === "admin") {
      throw new MissingCredentialError("missing admin token: set VITRAL_ADMIN_TOKEN or pass --token (the engine's /admin routes need it)");
    }
    if (auth === "metrics") {
      throw new MissingCredentialError(
        "missing metrics token: set VITRAL_METRICS_TOKEN or pass --metrics-token. " +
          "It is the engine's VITRAL_METRICS_TOKEN, not the admin token; without it on the engine /metrics is off.",
      );
    }
    throw new MissingCredentialError(
      "missing server key: set VITRAL_KEY or pass --key. Calling a function goes through /api, " +
        "which takes a server key (vitral keys create <name>, in the engine's own CLI), never the admin token.",
    );
  }

  private failure(auth: Auth, status: number, json: unknown, text: string, route: string): ToolError {
    let code = "";
    let message = "";
    if (json !== null && typeof json === "object") {
      const body = json as Record<string, unknown>;
      const error = body.error;
      if (typeof error === "string") message = error;
      else if (error !== null && typeof error === "object") {
        const inner = error as Record<string, unknown>;
        if (typeof inner.message === "string") message = inner.message;
        if (typeof inner.code === "string") code = inner.code;
      }
      if (message === "" && typeof body.errorMessage === "string") message = body.errorMessage;
      if (message === "" && typeof body.message === "string") message = body.message;
      if (code === "" && typeof body.code === "string") code = body.code;
    } else {
      message = text.trim().slice(0, 500);
    }
    const hint = this.hint(auth, status, message, route);
    const full = [message, hint].filter((part) => part !== "" && part !== undefined).join("\n") || `HTTP ${status}`;
    return new ToolError(
      scrubMessage(`HTTP ${status}${code === "" ? "" : ` ${code}`}: ${full}`, this.secrets()),
      status,
      code,
      scrubMessage(message, this.secrets()),
    );
  }

  private hint(auth: Auth, status: number, message: string, route: string): string | undefined {
    if (status === 401) {
      if (auth === "metrics") return "the engine rejected the metrics token (check VITRAL_METRICS_TOKEN or --metrics-token)";
      if (auth === "key") return "the engine rejected the server key (check VITRAL_KEY or --key)";
      return "the engine rejected the admin token (check VITRAL_ADMIN_TOKEN or --token)";
    }
    // An unmounted route is a 404 with no body; a 404 with a message is the engine answering.
    if (status === 404 && message === "") {
      if (auth === "metrics") return "/metrics is off: the engine needs VITRAL_METRICS_TOKEN set (16+ characters)";
      if (auth === "admin") return `${route} not found: the engine needs VITRAL_ADMIN_TOKEN (16+ characters) set, and a version with this route`;
    }
    if (status === 403 && auth === "key") return "the engine refuses a server key on a request that looks like a browser's";
    return undefined;
  }
}
