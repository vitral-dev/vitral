/**
 * Function logs over the console proxy (`/api/engine/admin/logs`).
 *
 * The console server forwards the call to the engine's `GET /admin/logs`
 * with the admin token from the session (see `docs/operations/logs.md`).
 * `list` is one JSON page. `follow` reads the engine's NDJSON follow
 * (`follow=1`) line by line until the caller aborts or the engine closes it.
 * Messages are passed on exactly as the engine stored them, `[redacted]`
 * included.
 */

import { ENGINE_PROXY_PREFIX } from "../protocol";
import { consoleFetch, defaultFetch, type FetchLike } from "./http";

export const LOG_LEVELS = ["debug", "log", "info", "warn", "error"] as const;
export type LogLevel = (typeof LOG_LEVELS)[number];

/** One stored `console.*` line. */
export interface LogEntry {
  /** Engine cursor: `after=<id>` returns the rows after this one. */
  id: number;
  /** RFC 3339 with milliseconds, UTC. */
  ts: string;
  /** Lines of one call share it. */
  execId: string;
  function: string;
  /** `query`, `mutation`, `action`, or `httpAction`. */
  kind: string;
  tenant: string | null;
  level: string;
  message: string;
  /** Whether the call succeeded. */
  ok: boolean;
}

/** The filters of `GET /admin/logs`. Empty values are left out. */
export interface LogsQuery {
  function?: string;
  tenant?: string;
  level?: string;
  /** `30s`, `30m`, `2h`, `7d`, or RFC 3339. */
  since?: string;
  /** Only rows with a greater `id`. */
  after?: string;
  /** 1–5000 (the engine clamps), default 100. */
  limit?: string;
}

/** Query names, in URL order. */
export const LOGS_QUERY_KEYS = ["function", "tenant", "level", "since", "limit", "after"] as const satisfies readonly (keyof LogsQuery)[];

export type LogsErrorKind = "network" | "unauthorized" | "bad_request" | "unreachable" | "engine" | "malformed" | "stream";

/**
 * A failed logs call. `detail` is the text the engine or the console server
 * returned, as returned (engine texts may be in Spanish).
 */
export class LogsRequestError extends Error {
  constructor(
    readonly kind: LogsErrorKind,
    readonly status: number | null,
    readonly detail: string | null = null,
  ) {
    super(detail ? `${kind}: ${detail}` : kind);
    this.name = "LogsRequestError";
  }
}

export interface LogsClientOptions {
  /** Same-origin proxy prefix. Default `/api/engine`. */
  base?: string;
  fetch?: FetchLike;
  /** Called on a 401: the session ended or the admin token changed. */
  onUnauthorized?: () => void;
}

export interface FollowHandlers {
  signal: AbortSignal;
  /** The engine answered and the stream is open. */
  onOpen?: () => void;
  /** New rows, in ascending `id` order. The first call carries the last `limit` rows. */
  onRows: (rows: LogEntry[]) => void;
}

export interface LogsClient {
  /** One page: the last `limit` rows, or the next `limit` rows after `query.after`. */
  list(query: LogsQuery, signal?: AbortSignal): Promise<LogEntry[]>;
  /**
   * Follow new lines. Resolves when the engine closes the stream or `signal`
   * aborts; rejects with `LogsRequestError` when it fails, including an
   * engine `{"error":…}` line in the stream.
   */
  follow(query: LogsQuery, handlers: FollowHandlers): Promise<void>;
}

/** A line with no newline after this many bytes is not a log line. */
const MAX_PENDING_LINE = 1024 * 1024;

export function createLogsClient(options: LogsClientOptions = {}): LogsClient {
  const base = (options.base ?? ENGINE_PROXY_PREFIX).replace(/\/+$/, "");
  const fetchImpl = options.fetch ?? defaultFetch();

  async function send(query: LogsQuery, follow: boolean, signal?: AbortSignal): Promise<Response> {
    const params = logsParams(query);
    if (follow) {
      params.delete("after");
      params.set("follow", "1");
    }
    const search = params.toString();
    let response: Response;
    try {
      response = await consoleFetch(fetchImpl, `${base}/admin/logs${search ? `?${search}` : ""}`, {
        method: "GET",
        signal,
        headers: follow ? { accept: "application/x-ndjson, application/json" } : undefined,
      });
    } catch (error) {
      if (signal?.aborted) throw error;
      throw new LogsRequestError("network", null);
    }
    if (response.status === 401) options.onUnauthorized?.();
    if (!response.ok) throw await errorOf(response);
    return response;
  }

  return {
    async list(query, signal) {
      const response = await send(query, false, signal);
      return parseLogsBody(await response.json().catch(() => undefined));
    },

    async follow(query, handlers) {
      const { signal } = handlers;
      const response = await send(query, true, signal);
      handlers.onOpen?.();
      const type = response.headers.get("content-type") ?? "";
      if (!type.includes("ndjson")) {
        // An engine that does not stream answers one JSON page: show it and stop.
        const rows = parseLogsBody(await response.json().catch(() => undefined));
        if (rows.length > 0) handlers.onRows(rows);
        return;
      }
      if (!response.body) return;
      await readNdjson(response.body, signal, handlers.onRows);
    },
  };
}

async function readNdjson(body: ReadableStream<Uint8Array>, signal: AbortSignal, onRows: (rows: LogEntry[]) => void): Promise<void> {
  const reader = body.getReader();
  const stop = () => void reader.cancel().catch(() => undefined);
  if (signal.aborted) stop();
  else signal.addEventListener("abort", stop, { once: true });
  const decoder = new TextDecoder();
  let pending = "";

  /** Parse the complete lines in `pending` and hand them on. The rows before a bad line are still delivered. */
  function take(final: boolean): void {
    const rows: LogEntry[] = [];
    const lines = pending.split("\n");
    pending = final ? "" : (lines.pop() ?? "");
    let failure: LogsRequestError | null = null;
    for (const raw of lines) {
      const line = raw.trim();
      if (line.length === 0) continue;
      let value: unknown;
      try {
        value = JSON.parse(line);
      } catch {
        failure = new LogsRequestError("malformed", null);
        break;
      }
      // A failed engine query ends the stream with `{"error":"…"}`.
      const streamError = isRecord(value) && !("id" in value) ? errorText(value) : null;
      if (streamError !== null) {
        failure = new LogsRequestError("stream", null, streamError);
        break;
      }
      const entry = parseLogEntry(value);
      if (!entry) {
        failure = new LogsRequestError("malformed", null);
        break;
      }
      rows.push(entry);
    }
    if (rows.length > 0) onRows(rows);
    if (failure) throw failure;
  }

  try {
    for (;;) {
      let chunk: Uint8Array | undefined;
      try {
        const read = await reader.read();
        if (read.done) break;
        chunk = read.value;
      } catch {
        if (signal.aborted) return;
        throw new LogsRequestError("network", null);
      }
      pending += decoder.decode(chunk, { stream: true });
      take(false);
      if (pending.length > MAX_PENDING_LINE) throw new LogsRequestError("malformed", null);
    }
    if (signal.aborted) return;
    pending += decoder.decode();
    take(true);
  } catch (error) {
    stop();
    throw error;
  } finally {
    signal.removeEventListener("abort", stop);
  }
}

/** `URLSearchParams` for a query, without empty values, in `LOGS_QUERY_KEYS` order. */
export function logsParams(query: LogsQuery): URLSearchParams {
  const params = new URLSearchParams();
  for (const key of LOGS_QUERY_KEYS) {
    const value = query[key]?.trim();
    if (value) params.set(key, value);
  }
  return params;
}

/** The filters in a page's query string (`context.search`). Unknown names are ignored. */
export function logsQueryFromSearch(search: string): LogsQuery {
  const params = new URLSearchParams(search);
  const query: LogsQuery = {};
  for (const key of LOGS_QUERY_KEYS) {
    const value = params.get(key)?.trim();
    if (value) query[key] = value;
  }
  return query;
}

export function parseLogEntry(value: unknown): LogEntry | null {
  if (!isRecord(value)) return null;
  const { id, ts, execId, kind, tenant, level, message, ok } = value;
  const fn = value.function;
  if (typeof id !== "number" || !Number.isSafeInteger(id)) return null;
  if (typeof ts !== "string" || typeof execId !== "string" || typeof fn !== "string") return null;
  if (typeof kind !== "string" || typeof level !== "string" || typeof message !== "string") return null;
  if (tenant !== null && tenant !== undefined && typeof tenant !== "string") return null;
  if (typeof ok !== "boolean") return null;
  return { id, ts, execId, function: fn, kind, tenant: tenant ?? null, level, message, ok };
}

/** `{"logs": [...]}`. Throws `malformed` when the shape is not that. */
export function parseLogsBody(value: unknown): LogEntry[] {
  if (!isRecord(value) || !Array.isArray(value.logs)) throw new LogsRequestError("malformed", null);
  const rows: LogEntry[] = [];
  for (const item of value.logs) {
    const entry = parseLogEntry(item);
    if (!entry) throw new LogsRequestError("malformed", null);
    rows.push(entry);
  }
  return rows;
}

async function errorOf(response: Response): Promise<LogsRequestError> {
  const text = await response.text().catch(() => "");
  let detail: string | null = text.trim() || null;
  let code: string | null = null;
  try {
    const body: unknown = JSON.parse(text);
    detail = errorText(body) ?? detail;
    code = errorCode(body);
  } catch {
    // Not JSON (for example a query string the engine could not read): keep the text.
  }
  const status = response.status;
  if (status === 401) return new LogsRequestError("unauthorized", status, detail);
  if (status === 400) return new LogsRequestError("bad_request", status, detail);
  if (status === 502 || status === 504 || code === "engine_unreachable") return new LogsRequestError("unreachable", status, detail);
  return new LogsRequestError("engine", status, detail);
}

/** The engine's `{"error": "<text>"}` or the console's `{"error": {"message": "<text>"}}`. */
function errorText(body: unknown): string | null {
  if (!isRecord(body) || !("error" in body)) return null;
  const error = body.error;
  if (typeof error === "string") return error;
  if (isRecord(error) && typeof error.message === "string") return error.message;
  return null;
}

function errorCode(body: unknown): string | null {
  if (!isRecord(body) || !isRecord(body.error)) return null;
  return typeof body.error.code === "string" ? body.error.code : null;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}
