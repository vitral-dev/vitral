/**
 * API keys and data-browser keys over the console proxy
 * (`/api/engine/admin/keys` and `/api/engine/admin/admin-keys`).
 *
 * The console server forwards each call to the engine's key routes with the
 * admin token from the session (see `docs/operations/admin.md`). The two
 * families are different credentials and are not interchangeable:
 *
 * - An API key (`vtk_`) calls `POST /api/query` and `POST /api/mutation`.
 *   It never passes the engine's data routes (admin/data).
 * - A data-browser key (`vak_`) calls the data routes (admin/data) and,
 *   with `auth:admin`, the auth admin routes (admin/auth). It never passes
 *   `/api/query` or `/api/mutation`.
 *
 * The lists carry names, prefixes, and dates; never the key text. The parsers
 * keep only the documented fields, so a `key` the engine might send in a list
 * is dropped here. Create returns the plaintext key once, to the caller only:
 * this module keeps no copy, logs nothing, and never puts a key in a URL.
 */

import { ENGINE_PROXY_PREFIX } from "../protocol";
import { consoleFetch, defaultFetch, type FetchLike } from "./http";

/** One row of `GET /admin/keys`. It has no key text on purpose. */
export interface ApiKeyEntry {
  id: string;
  project: string;
  name: string;
  /** `vtk_` plus the first hex characters: enough to recognize a key, not to use it. */
  prefix: string;
  /** The tenant the key is scoped to, or `null` for a project-wide key. */
  tenant: string | null;
  createdAt: string;
  revokedAt: string | null;
  lastUsedAt: string | null;
}

/** One row of `GET /admin/admin-keys`. It has no key text on purpose. */
export interface DataBrowserKeyEntry {
  id: string;
  name: string;
  /** `vak_` plus the first hex characters. */
  prefix: string;
  /** One of `DATA_BROWSER_KEY_SCOPES` per key today; an unknown text is kept as sent. */
  scopes: string[];
  createdAt: string;
  revokedAt: string | null;
}

/** `POST /admin/keys` 201. `key` is the plaintext and is returned this one time only. */
export interface CreatedApiKey {
  id: string;
  name: string;
  prefix: string;
  key: string;
}

/** `POST /admin/admin-keys` 201. `key` is the plaintext and is returned this one time only. */
export interface CreatedDataBrowserKey {
  id: string;
  name: string;
  prefix: string;
  scopes: string[];
  key: string;
}

/** The scopes a data-browser key can have. Exactly one per key. */
export const DATA_BROWSER_KEY_SCOPES = ["data:read", "data:write", "auth:admin"] as const;
export type DataBrowserKeyScope = (typeof DATA_BROWSER_KEY_SCOPES)[number];

export interface CreateApiKeyInput {
  name: string;
  /** Scope the key to one tenant. Omitted or empty means project-wide. */
  tenant?: string;
}

export interface CreateDataBrowserKeyInput {
  name: string;
  scope: DataBrowserKeyScope;
}

/** Names, tenants, and ids are 1–64 of `[A-Za-z0-9_.-]` (ids are ULIDs). The engine checks them; this is for hints. */
export const KEY_NAME_MAX_LENGTH = 64;

const KEY_REFERENCE = /^[A-Za-z0-9_.-]{1,64}$/;

/**
 * True for a name or id the console can send as a revoke target: 1–64 of
 * `[A-Za-z0-9_.-]`, and not `.` or `..` (a URL would normalize those away;
 * revoke such a key by its id). A full key text (`vtk_` or `vak_` plus 64
 * hex) is longer than 64, so it is never accepted and never reaches a URL.
 */
export function isKeyReference(value: string): boolean {
  return KEY_REFERENCE.test(value) && value !== "." && value !== "..";
}

export type KeysErrorKind =
  | "invalid_reference"
  | "network"
  | "unauthorized"
  | "bad_request"
  | "not_found"
  | "conflict"
  | "too_large"
  | "unreachable"
  | "engine"
  | "malformed";

/**
 * A failed keys call. `detail` is the text the engine or the console server
 * returned, as returned (for example `does not exist` or
 * `an active key with that name already exists`).
 */
export class KeysRequestError extends Error {
  constructor(
    readonly kind: KeysErrorKind,
    readonly status: number | null,
    readonly detail: string | null = null,
  ) {
    super(detail ? `${kind}: ${detail}` : kind);
    this.name = "KeysRequestError";
  }
}

export interface KeysClientOptions {
  /** Same-origin proxy prefix. Default `/api/engine`. */
  base?: string;
  fetch?: FetchLike;
  /** Called on a 401: the session ended or the admin token changed. */
  onUnauthorized?: () => void;
}

export interface KeysClient {
  /** Every API key, active and revoked, in creation order. No key text. */
  listApiKeys(signal?: AbortSignal): Promise<ApiKeyEntry[]>;
  /** Mint an API key. The result holds the plaintext: show it once, keep no copy. */
  createApiKey(input: CreateApiKeyInput): Promise<CreatedApiKey>;
  /** Revoke by id (preferred) or by the active key's name. Resolves to the revoked row. */
  revokeApiKey(idOrName: string): Promise<ApiKeyEntry>;
  /** Every data-browser key, active and revoked, in creation order. No key text. */
  listDataBrowserKeys(signal?: AbortSignal): Promise<DataBrowserKeyEntry[]>;
  /** Mint a data-browser key. The result holds the plaintext: show it once, keep no copy. */
  createDataBrowserKey(input: CreateDataBrowserKeyInput): Promise<CreatedDataBrowserKey>;
  /** Revoke by id (preferred) or by the active key's name. Resolves to the revoked row. */
  revokeDataBrowserKey(idOrName: string): Promise<DataBrowserKeyEntry>;
}

/** Proxy path of the API keys collection. */
export function apiKeysPath(base: string): string {
  return `${base}/admin/keys`;
}

/** Proxy path of the data-browser keys collection. */
export function dataBrowserKeysPath(base: string): string {
  return `${base}/admin/admin-keys`;
}

/**
 * Proxy path of one key. It takes a name or an id only; anything else
 * (a key text included) is refused before a URL is built.
 */
export function keyPath(collection: string, idOrName: string): string {
  if (!isKeyReference(idOrName)) throw new KeysRequestError("invalid_reference", null);
  return `${collection}/${encodeURIComponent(idOrName)}`;
}

export function createKeysClient(options: KeysClientOptions = {}): KeysClient {
  const base = (options.base ?? ENGINE_PROXY_PREFIX).replace(/\/+$/, "");
  const fetchImpl = options.fetch ?? defaultFetch();
  const apiKeys = apiKeysPath(base);
  const dataBrowserKeys = dataBrowserKeysPath(base);

  async function send(path: string, init: RequestInit): Promise<unknown> {
    let response: Response;
    try {
      response = await consoleFetch(fetchImpl, path, { ...init, cache: "no-store" });
    } catch (error) {
      if (init.signal?.aborted) throw error;
      throw new KeysRequestError("network", null);
    }
    if (response.status === 401) options.onUnauthorized?.();
    if (!response.ok) throw await errorOf(response);
    return response.json().catch(() => undefined);
  }

  return {
    async listApiKeys(signal) {
      return parseApiKeyList(await send(apiKeys, { method: "GET", signal }));
    },

    async createApiKey({ name, tenant }) {
      const body: { name: string; tenant?: string } = { name };
      if (tenant !== undefined && tenant !== "") body.tenant = tenant;
      return parseCreatedApiKey(await send(apiKeys, { method: "POST", body: JSON.stringify(body) }));
    },

    async revokeApiKey(idOrName) {
      return parseApiKey(await send(keyPath(apiKeys, idOrName), { method: "DELETE" }));
    },

    async listDataBrowserKeys(signal) {
      return parseDataBrowserKeyList(await send(dataBrowserKeys, { method: "GET", signal }));
    },

    async createDataBrowserKey({ name, scope }) {
      return parseCreatedDataBrowserKey(await send(dataBrowserKeys, { method: "POST", body: JSON.stringify({ name, scope }) }));
    },

    async revokeDataBrowserKey(idOrName) {
      return parseDataBrowserKey(await send(keyPath(dataBrowserKeys, idOrName), { method: "DELETE" }));
    },
  };
}

/** `{"keys": [...]}`. Only the documented fields are kept; a `key` or hash field is dropped. */
export function parseApiKeyList(value: unknown): ApiKeyEntry[] {
  if (!isRecord(value) || !Array.isArray(value.keys)) throw malformed();
  return value.keys.map(parseApiKey);
}

/** One API key row (also the body of a revoke). Only the documented fields are kept. */
export function parseApiKey(value: unknown): ApiKeyEntry {
  if (!isRecord(value)) throw malformed();
  return {
    id: text(value.id),
    project: text(value.project),
    name: text(value.name),
    prefix: text(value.prefix),
    tenant: optionalText(value.tenant),
    createdAt: text(value.createdAt),
    revokedAt: optionalText(value.revokedAt),
    lastUsedAt: optionalText(value.lastUsedAt),
  };
}

/** `{"adminKeys": [...]}`. Only the documented fields are kept; a `key` or hash field is dropped. */
export function parseDataBrowserKeyList(value: unknown): DataBrowserKeyEntry[] {
  if (!isRecord(value) || !Array.isArray(value.adminKeys)) throw malformed();
  return value.adminKeys.map(parseDataBrowserKey);
}

/** One data-browser key row (also the body of a revoke). Only the documented fields are kept. */
export function parseDataBrowserKey(value: unknown): DataBrowserKeyEntry {
  if (!isRecord(value)) throw malformed();
  return {
    id: text(value.id),
    name: text(value.name),
    prefix: text(value.prefix),
    scopes: scopes(value.scopes),
    createdAt: text(value.createdAt),
    revokedAt: optionalText(value.revokedAt),
  };
}

export function parseCreatedApiKey(value: unknown): CreatedApiKey {
  if (!isRecord(value)) throw malformed();
  return { id: text(value.id), name: text(value.name), prefix: text(value.prefix), key: text(value.key) };
}

export function parseCreatedDataBrowserKey(value: unknown): CreatedDataBrowserKey {
  if (!isRecord(value)) throw malformed();
  return {
    id: text(value.id),
    name: text(value.name),
    prefix: text(value.prefix),
    scopes: scopes(value.scopes),
    key: text(value.key),
  };
}

function text(value: unknown): string {
  if (typeof value !== "string") throw malformed();
  return value;
}

function optionalText(value: unknown): string | null {
  if (value === null || value === undefined) return null;
  return text(value);
}

function scopes(value: unknown): string[] {
  if (!Array.isArray(value)) throw malformed();
  return value.map(text);
}

function malformed(): KeysRequestError {
  return new KeysRequestError("malformed", null);
}

async function errorOf(response: Response): Promise<KeysRequestError> {
  const raw = await response.text().catch(() => "");
  let detail: string | null = raw.trim() || null;
  let code: string | null = null;
  try {
    const body: unknown = JSON.parse(raw);
    detail = errorText(body) ?? detail;
    code = errorCode(body);
  } catch {
    // Not JSON: keep the text.
  }
  const status = response.status;
  if (status === 401) return new KeysRequestError("unauthorized", status, detail);
  if (status === 400) return new KeysRequestError("bad_request", status, detail);
  if (status === 404) return new KeysRequestError("not_found", status, detail);
  if (status === 409) return new KeysRequestError("conflict", status, detail);
  if (status === 413) return new KeysRequestError("too_large", status, detail);
  if (status === 502 || status === 504 || code === "engine_unreachable") return new KeysRequestError("unreachable", status, detail);
  return new KeysRequestError("engine", status, detail);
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
