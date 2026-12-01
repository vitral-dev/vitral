/**
 * `DataBrowserAdapter` and `DataBrowserWriteAdapter` over the console proxy.
 *
 * Every call is a relative, same-origin `/api/engine/admin/data/...` request.
 * The console server forwards it to the engine with the admin token from
 * the session. The engine's Spanish `message` is never shown: errors carry
 * only the engine `code`, which the data browser translates.
 */

import {
  isApiCode,
  parseAuditPage,
  parseCountResponse,
  parseRowResponse,
  parseRowsResponse,
  parseTablesResponse,
  parseWriteResponse,
  type AuditPage,
  type AuditQuery,
  type Cell,
  type DataBrowserWriteAdapter,
} from "@vitral-dev/data-browser/core";
import {
  DataBrowserRequestError,
  DataBrowserWriteError,
  type DataBrowserAdapter,
} from "@vitral-dev/data-browser/react";
import { ENGINE_PROXY_PREFIX } from "../protocol";
import { consoleFetch, defaultFetch, readErrorCode, type FetchLike } from "./http";

export const DEFAULT_ENGINE_BASE = ENGINE_PROXY_PREFIX;

export interface ConsoleDataAdapterOptions {
  /** Same-origin proxy prefix. Default `/api/engine`. */
  base?: string;
  fetch?: FetchLike;
  /** Called on a 401: the session ended or the admin token changed. */
  onUnauthorized?: () => void;
}

export interface ConsoleDataAdapters {
  adapter: DataBrowserAdapter;
  writeAdapter: DataBrowserWriteAdapter;
}

export function createConsoleDataAdapters(options: ConsoleDataAdapterOptions = {}): ConsoleDataAdapters {
  const base = (options.base ?? DEFAULT_ENGINE_BASE).replace(/\/+$/, "");
  const fetchImpl = options.fetch ?? defaultFetch();
  const tablePath = (table: string, rest: string) => `${base}/admin/data/tables/${encodeURIComponent(table)}${rest}`;

  async function send(path: string, init: RequestInit): Promise<Response> {
    let response: Response;
    try {
      response = await consoleFetch(fetchImpl, path, init);
    } catch {
      throw new DataBrowserRequestError("internal");
    }
    if (response.status === 401) options.onUnauthorized?.();
    return response;
  }

  async function read<T>(path: string, init: RequestInit, parse: (value: unknown) => T | null): Promise<T> {
    const response = await send(path, init);
    if (!response.ok) throw await requestError(response);
    const parsed = parse(await response.json().catch(() => undefined));
    if (parsed === null) throw new DataBrowserRequestError("internal");
    return parsed;
  }

  const adapter: DataBrowserAdapter = {
    tables: () => read(`${base}/admin/data/tables`, { method: "GET" }, parseTablesResponse),
    rows: (table, request) =>
      read(tablePath(table, "/rows"), { method: "POST", body: JSON.stringify(request) }, parseRowsResponse),
    row: (table, id) => read(tablePath(table, `/rows/${encodeURIComponent(id)}`), { method: "GET" }, parseRowResponse),
    count: (table, request) =>
      read(tablePath(table, "/count"), { method: "POST", body: JSON.stringify(request) }, parseCountResponse),
    reveal: async ({ table, id, column }) => {
      const body = JSON.stringify({ id, column });
      const revealed = await read(tablePath(table, "/reveal"), { method: "POST", body }, parseRevealResponse);
      return revealed.cell;
    },
  };

  const writeAdapter: DataBrowserWriteAdapter = {
    // `undoOf` is not part of the engine body (the route denies unknown fields).
    async writes(table, batch) {
      const response = await send(tablePath(table, "/writes"), { method: "POST", body: JSON.stringify(batch) });
      const body: unknown = await response.json().catch(() => null);
      if (response.ok) {
        const parsed = parseWriteResponse(body);
        if (parsed) return parsed;
      }
      throw new DataBrowserWriteError(response.status, body);
    },
    audit(query: AuditQuery): Promise<AuditPage> {
      const params = new URLSearchParams();
      if (query.table !== undefined) params.set("table", query.table);
      if (query.docId !== undefined) params.set("docId", query.docId);
      if (query.limit !== undefined) params.set("limit", String(query.limit));
      if (query.cursor !== undefined) params.set("cursor", query.cursor);
      const search = params.toString();
      return read(`${base}/admin/data/audit${search ? `?${search}` : ""}`, { method: "GET" }, parseAuditPage);
    },
  };

  return { adapter, writeAdapter };
}

/** `{"cell": "<address>"}`, or `{"cell": null}` when the user has no verified address. */
function parseRevealResponse(value: unknown): { cell: Cell } | null {
  if (typeof value !== "object" || value === null || !("cell" in value)) return null;
  const cell = (value as { cell: unknown }).cell;
  return typeof cell === "string" || cell === null ? { cell } : null;
}

async function requestError(response: Response): Promise<DataBrowserRequestError> {
  const { code, body } = await readErrorCode(response);
  const retryAfter = retryAfterOf(response, body);
  if (code !== null && isApiCode(code)) return new DataBrowserRequestError(code, retryAfter === undefined ? undefined : { retryAfter });
  if (response.status === 401) return new DataBrowserRequestError("unauthorized");
  if (response.status === 404) return new DataBrowserRequestError("not_enabled");
  return new DataBrowserRequestError("internal");
}

function retryAfterOf(response: Response, body: unknown): number | undefined {
  if (typeof body === "object" && body !== null && "error" in body) {
    const value = (body as { error?: { retryAfter?: unknown } }).error?.retryAfter;
    if (typeof value === "number" && Number.isFinite(value)) return value;
  }
  const header = Number(response.headers.get("retry-after"));
  return Number.isFinite(header) && header > 0 ? header : undefined;
}
