/**
 * Scene environment variables over the console proxy (`/api/engine/admin/env`).
 *
 * The console server forwards each call to the engine's env routes (`GET`,
 * `PUT`, and `DELETE` on admin/env) with the admin token from the session
 * (see `docs/operations/env.md`).
 *
 * - `list` returns names, sources, and update times. Never values.
 * - `get` reads one value. Call it only when the operator asks to see it.
 * - `set` writes a value to the table (`PUT`, value in the JSON body).
 * - `remove` deletes the table row (`DELETE`); a container value applies again.
 *
 * A value travels only in a request or response body, never in a URL, and
 * this module keeps no copy and logs nothing.
 */

import { ENGINE_PROXY_PREFIX } from "../protocol";
import { consoleFetch, defaultFetch, type FetchLike } from "./http";

/** Where a variable comes from, as the engine names it. */
export const ENV_SOURCES = ["container", "table", "table (overrides container)"] as const;
export type EnvSource = (typeof ENV_SOURCES)[number];

/** One row of `GET /admin/env`. It has no value on purpose. */
export interface EnvVarEntry {
  name: string;
  /** One of `ENV_SOURCES`; an unknown text is kept as sent. */
  source: string;
  /** RFC 3339 for a table row, `null` for a container-only variable. */
  updatedAt: string | null;
}

/** `GET /admin/env/{name}`: the value the scene sees. */
export interface EnvVarValue {
  name: string;
  value: string;
  source: string;
}

/** The engine's own limits (`src/envvars.rs`). The engine checks them; these are for hints. */
export const ENV_NAME_MAX_LENGTH = 256;
export const ENV_VALUE_MAX_BYTES = 8 * 1024;

const ENV_NAME = /^[A-Za-z][A-Za-z0-9_]*$/;

/** A name the engine accepts: an ASCII letter, then ASCII letters, digits, or `_`, up to 256. */
export function isValidEnvName(name: string): boolean {
  return name.length <= ENV_NAME_MAX_LENGTH && ENV_NAME.test(name);
}

/** True when a table row backs this variable, so `remove` has something to delete. */
export function isTableSource(source: string): boolean {
  return source === "table" || source === "table (overrides container)";
}

export type EnvErrorKind = "network" | "unauthorized" | "bad_request" | "not_found" | "unreachable" | "engine" | "malformed";

/**
 * A failed env call. `detail` is the text the engine or the console server
 * returned, as returned (engine texts may be in Spanish, such as `no existe`).
 */
export class EnvRequestError extends Error {
  constructor(
    readonly kind: EnvErrorKind,
    readonly status: number | null,
    readonly detail: string | null = null,
  ) {
    super(detail ? `${kind}: ${detail}` : kind);
    this.name = "EnvRequestError";
  }
}

export interface EnvClientOptions {
  /** Same-origin proxy prefix. Default `/api/engine`. */
  base?: string;
  fetch?: FetchLike;
  /** Called on a 401: the session ended or the admin token changed. */
  onUnauthorized?: () => void;
}

export interface EnvClient {
  /** Every variable the scenes see, by name. No values. */
  list(signal?: AbortSignal): Promise<EnvVarEntry[]>;
  /** One value. Rejects with `not_found` (`no existe`) when it is not set. */
  get(name: string, signal?: AbortSignal): Promise<EnvVarValue>;
  /** Write `value` to the table: creates the variable or overrides a container one. */
  set(name: string, value: string): Promise<void>;
  /** Delete the table row. Rejects with `not_found` (`no está en la tabla`) for a container-only variable. */
  remove(name: string): Promise<void>;
}

/** Proxy path of one variable. It takes the name only; a value never goes in a URL. */
export function envVarPath(base: string, name: string): string {
  return `${base}/admin/env/${encodeURIComponent(name)}`;
}

export function createEnvClient(options: EnvClientOptions = {}): EnvClient {
  const base = (options.base ?? ENGINE_PROXY_PREFIX).replace(/\/+$/, "");
  const fetchImpl = options.fetch ?? defaultFetch();

  async function send(path: string, init: RequestInit): Promise<Response> {
    let response: Response;
    try {
      response = await consoleFetch(fetchImpl, path, init);
    } catch (error) {
      if (init.signal?.aborted) throw error;
      throw new EnvRequestError("network", null);
    }
    if (response.status === 401) options.onUnauthorized?.();
    if (!response.ok) throw await errorOf(response);
    return response;
  }

  async function noContent(response: Response): Promise<void> {
    await response.body?.cancel().catch(() => undefined);
  }

  return {
    async list(signal) {
      const response = await send(`${base}/admin/env`, { method: "GET", signal });
      return parseEnvList(await response.json().catch(() => undefined));
    },

    async get(name, signal) {
      const response = await send(envVarPath(base, name), { method: "GET", signal, cache: "no-store" });
      return parseEnvValue(await response.json().catch(() => undefined));
    },

    async set(name, value) {
      const response = await send(envVarPath(base, name), { method: "PUT", body: JSON.stringify({ value }) });
      await noContent(response);
    },

    async remove(name) {
      const response = await send(envVarPath(base, name), { method: "DELETE" });
      await noContent(response);
    },
  };
}

/**
 * `{"vars": [{"name","source","updatedAt"}]}`. Only those three fields are
 * kept, so a `value` the engine might add later is dropped here, not shown.
 */
export function parseEnvList(value: unknown): EnvVarEntry[] {
  if (!isRecord(value) || !Array.isArray(value.vars)) throw new EnvRequestError("malformed", null);
  const rows: EnvVarEntry[] = [];
  for (const item of value.vars) {
    if (!isRecord(item)) throw new EnvRequestError("malformed", null);
    const { name, source, updatedAt } = item;
    if (typeof name !== "string" || typeof source !== "string") throw new EnvRequestError("malformed", null);
    if (updatedAt !== null && updatedAt !== undefined && typeof updatedAt !== "string") throw new EnvRequestError("malformed", null);
    rows.push({ name, source, updatedAt: updatedAt ?? null });
  }
  return rows;
}

export function parseEnvValue(value: unknown): EnvVarValue {
  if (!isRecord(value)) throw new EnvRequestError("malformed", null);
  const { name, source } = value;
  const text = value.value;
  if (typeof name !== "string" || typeof text !== "string" || typeof source !== "string") {
    throw new EnvRequestError("malformed", null);
  }
  return { name, value: text, source };
}

async function errorOf(response: Response): Promise<EnvRequestError> {
  const text = await response.text().catch(() => "");
  let detail: string | null = text.trim() || null;
  let code: string | null = null;
  try {
    const body: unknown = JSON.parse(text);
    detail = errorText(body) ?? detail;
    code = errorCode(body);
  } catch {
    // Not JSON: keep the text.
  }
  const status = response.status;
  if (status === 401) return new EnvRequestError("unauthorized", status, detail);
  if (status === 400) return new EnvRequestError("bad_request", status, detail);
  if (status === 404) return new EnvRequestError("not_found", status, detail);
  if (status === 502 || status === 504 || code === "engine_unreachable") return new EnvRequestError("unreachable", status, detail);
  return new EnvRequestError("engine", status, detail);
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
