/**
 * Engine routes the browser may reach through the console proxy.
 *
 * The proxy is an allowlist, not a pass-through: anything not listed here is
 * 404 at the console and never reaches the engine. `OSS_ENGINE_ROUTES` is
 * every route the open modules use and the default of `createConsoleServer`;
 * a later module adds its own routes to that list.
 *
 * Segments are matched on the raw, still percent-encoded path. A `:param`
 * matches one non-empty segment that is not `.` or `..` once decoded and has no NUL.
 */

export type EngineMethod = "GET" | "POST" | "PUT" | "DELETE";

export interface EngineRoute {
  method: EngineMethod;
  /** Engine path as segments, e.g. `["admin", "data", "tables", ":table", "rows"]`. */
  path: readonly string[];
  /** Query parameters forwarded to the engine. Others are dropped. */
  query?: readonly string[];
  /** Largest request body forwarded, in bytes. Default 64 KiB. */
  maxBodyBytes?: number;
  /**
   * The call is a long-lived stream when the forwarded query has `param` set
   * to one of `values`. A stream has no whole-call timeout, follows the
   * browser's disconnect, and its body is relayed as it arrives.
   */
  stream?: { param: string; values: readonly string[] };
  /**
   * Which engine credential the proxy sends. `"admin"` (the default) is the
   * admin token sealed in the operator's session. `"metrics"` is the console
   * process's own `VITRAL_METRICS_TOKEN`: the session is still required, but
   * its admin token is not sent. No other route ever gets the metrics token.
   */
  credential?: EngineCredential;
}

export type EngineCredential = "admin" | "metrics";

export const DEFAULT_MAX_BODY_BYTES = 64 * 1024;

/** `/admin/data/*`, as documented in `docs/operations/data-browser.md`. */
export const DATA_BROWSER_ROUTES: readonly EngineRoute[] = [
  { method: "GET", path: ["admin", "data", "tables"] },
  { method: "POST", path: ["admin", "data", "tables", ":table", "rows"] },
  { method: "GET", path: ["admin", "data", "tables", ":table", "rows", ":id"] },
  { method: "POST", path: ["admin", "data", "tables", ":table", "count"] },
  { method: "POST", path: ["admin", "data", "tables", ":table", "writes"], maxBodyBytes: 1024 * 1024 },
  { method: "POST", path: ["admin", "data", "tables", ":table", "reveal"] },
  { method: "GET", path: ["admin", "data", "audit"], query: ["table", "docId", "limit", "cursor"] },
];

/** `/admin/logs`, as documented in `docs/operations/logs.md`. `follow` uses the engine's own truthy set. */
export const LOGS_ROUTES: readonly EngineRoute[] = [
  {
    method: "GET",
    path: ["admin", "logs"],
    query: ["function", "tenant", "level", "since", "after", "limit", "follow"],
    stream: { param: "follow", values: ["1", "true", "yes"] },
  },
];

/**
 * `/admin/env`, as documented in `docs/operations/env.md`. Ordinary JSON
 * calls (no stream). A value is a secret: nothing here or in the relay logs
 * a request or response body.
 */
export const ENV_ROUTES: readonly EngineRoute[] = [
  { method: "GET", path: ["admin", "env"] },
  { method: "GET", path: ["admin", "env", ":name"] },
  // The engine reads a body of up to 1 MiB on this route; the value itself is capped at 8 KiB there.
  { method: "PUT", path: ["admin", "env", ":name"], maxBodyBytes: 1024 * 1024 },
  { method: "DELETE", path: ["admin", "env", ":name"] },
];

/**
 * `/admin/keys` (API keys, `vtk_`) and `/admin/admin-keys` (data-browser
 * keys, `vak_`), as documented in `docs/operations/admin.md`. Ordinary JSON
 * calls (no stream). A 201 body carries the plaintext key, shown that one
 * time only: nothing here or in the relay logs a request or response body.
 */
export const KEYS_ROUTES: readonly EngineRoute[] = [
  { method: "GET", path: ["admin", "keys"] },
  // The engine reads a body of up to 1 MiB on both create routes.
  { method: "POST", path: ["admin", "keys"], maxBodyBytes: 1024 * 1024 },
  { method: "DELETE", path: ["admin", "keys", ":nameOrId"] },
  { method: "GET", path: ["admin", "admin-keys"] },
  { method: "POST", path: ["admin", "admin-keys"], maxBodyBytes: 1024 * 1024 },
  { method: "DELETE", path: ["admin", "admin-keys", ":nameOrId"] },
];

/**
 * `/admin/sql-readers` (read-only Postgres logins for reporting tools), as
 * documented in `docs/operations/sql-read.md`. Ordinary JSON calls (no
 * stream). A 201 body carries the reader's password, shown that one time
 * only: nothing here or in the relay logs a request or response body.
 */
export const SQL_READER_ROUTES: readonly EngineRoute[] = [
  { method: "GET", path: ["admin", "sql-readers"] },
  // The engine reads a body of up to 1 MiB on both write routes.
  { method: "POST", path: ["admin", "sql-readers"], maxBodyBytes: 1024 * 1024 },
  { method: "PUT", path: ["admin", "sql-readers", ":name", "allowed-ips"], maxBodyBytes: 1024 * 1024 },
  { method: "DELETE", path: ["admin", "sql-readers", ":name"] },
];

/**
 * `GET /metrics`, as documented in `docs/operations/alerts.md` ("Status").
 * The engine does not accept the admin token here: it wants
 * `VITRAL_METRICS_TOKEN`, so the proxy sends the console's own copy of it.
 * Only `GET`: `POST /metrics` resets every process metric and is not
 * allowed through the console.
 */
export const METRICS_ROUTES: readonly EngineRoute[] = [{ method: "GET", path: ["metrics"], credential: "metrics" }];

/** Every engine route the open modules use. The default allowlist of the console server. */
export const OSS_ENGINE_ROUTES: readonly EngineRoute[] = [
  ...DATA_BROWSER_ROUTES,
  ...LOGS_ROUTES,
  ...ENV_ROUTES,
  ...KEYS_ROUTES,
  ...SQL_READER_ROUTES,
  ...METRICS_ROUTES,
];

/** The query forwarded to the engine: only the parameters `route.query` names, first value of each. */
export function routeQuery(route: EngineRoute, params: URLSearchParams): URLSearchParams {
  const query = new URLSearchParams();
  for (const name of route.query ?? []) {
    const value = params.get(name);
    if (value !== null) query.set(name, value);
  }
  return query;
}

/** True when `query` (already filtered to the route's allowlist) turns `route` into a stream. */
export function isStreamCall(route: EngineRoute, query: URLSearchParams): boolean {
  if (!route.stream) return false;
  const value = query.get(route.stream.param);
  return value !== null && route.stream.values.includes(value);
}

export type RouteMatch =
  | { kind: "match"; route: EngineRoute; enginePath: string }
  | { kind: "method_not_allowed"; allow: EngineMethod[] }
  | { kind: "not_found" };

/**
 * Match `rawPath` (the part after the proxy prefix, starting with `/`)
 * against `routes`.
 */
export function matchEngineRoute(routes: readonly EngineRoute[], method: string, rawPath: string): RouteMatch {
  if (!rawPath.startsWith("/")) return { kind: "not_found" };
  const segments = rawPath.slice(1).split("/");
  if (!segments.every(isSafeSegment)) return { kind: "not_found" };
  const allow: EngineMethod[] = [];
  for (const route of routes) {
    if (!pathMatches(route.path, segments)) continue;
    if (route.method === method) return { kind: "match", route, enginePath: `/${segments.join("/")}` };
    allow.push(route.method);
  }
  if (allow.length > 0) return { kind: "method_not_allowed", allow };
  return { kind: "not_found" };
}

function pathMatches(pattern: readonly string[], segments: readonly string[]): boolean {
  if (pattern.length !== segments.length) return false;
  return pattern.every((part, index) => part.startsWith(":") || part === segments[index]);
}

function isSafeSegment(segment: string): boolean {
  if (segment.length === 0) return false;
  let decoded: string;
  try {
    decoded = decodeURIComponent(segment);
  } catch {
    return false;
  }
  // A dot segment would be normalized away by the URL parser and change the engine path.
  if (decoded === "." || decoded === "..") return false;
  // The engine refuses NUL in ids and names; stop it here.
  return !decoded.includes("\u0000");
}
