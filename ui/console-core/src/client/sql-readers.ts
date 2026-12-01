/**
 * SQL readers over the console proxy (`/api/engine/admin/sql-readers`).
 *
 * A SQL reader is a read-only Postgres login for a reporting tool (Metabase,
 * Looker, a spreadsheet): it sees the `vitral_read` views and cannot write
 * Vitral data. The console server forwards each call to the engine with the
 * admin token from the session (see `docs/operations/sql-read.md`).
 *
 * The list carries roles, tenants, networks, and dates; never a password.
 * The parsers keep only the documented fields, so a `password` the engine
 * might send in a list is dropped here. Create returns the password once, to
 * the caller only: this module keeps no copy, logs nothing, and never puts a
 * password in a URL.
 */

import { ENGINE_PROXY_PREFIX } from "../protocol";
import { consoleFetch, defaultFetch, type FetchLike } from "./http";

/** One row of `GET /admin/sql-readers`. It has no password on purpose. */
export interface SqlReaderEntry {
  /** The Postgres role, `<database>_<name>`. */
  role: string;
  /** The tenants the reader sees, or `null` when it sees every tenant. */
  tenants: string[] | null;
  /** Networks the engine stores for the reader (`1.2.3.4` is kept as `1.2.3.4/32`). */
  allowedIps: string[];
  createdAt: string;
  /** False when the role is gone from this Postgres server (after a restore elsewhere, for example). */
  roleExists: boolean;
  /** `pg_roles.rolcanlogin`; `null` when the engine did not say. */
  login: boolean | null;
}

/** `hardening` of `GET /admin/sql-readers`: `ok`, or `pending` with what is still missing. */
export interface SqlHardening {
  /** `"ok"` or `"pending"`; another text is kept as sent. */
  status: string;
  missing: string[];
}

export interface SqlReaderList {
  readers: SqlReaderEntry[];
  /** `null` when the engine sent no hardening state. */
  hardening: SqlHardening | null;
}

/** `POST /admin/sql-readers` 201. `password` is returned this one time only. */
export interface CreatedSqlReader {
  role: string;
  password: string;
  database: string;
  schema: string;
  tenants: string[] | null;
  allowedIps: string[];
  connections: number;
  /** Tables or fields the engine could not expose as views, in its own words. */
  skipped: string[];
}

export interface CreateSqlReaderInput {
  name: string;
  /** Limit the reader to these tenants. Omitted or empty means every tenant. */
  tenants?: string[];
  /** Networks to store for the reader. Omitted or empty means none. */
  allowedIps?: string[];
  /** Simultaneous connections, 1–100. Omitted means the engine's default (5). */
  connections?: number;
}

/** `DELETE /admin/sql-readers/{name}` 200. */
export interface RevokedSqlReader {
  role: string;
  revoked: boolean;
}

/** The short name a reader is created with: 1–32 of `[a-z0-9_]`, starting with a letter. */
export const SQL_READER_NAME_PATTERN = /^[a-z][a-z0-9_]{0,31}$/;
export const SQL_READER_NAME_MAX_LENGTH = 32;
/** The engine refuses this name (and the data browser's role) on create, allow, and revoke. */
export const SQL_READER_RESERVED_NAME = "vitral_browser";
export const SQL_READER_DEFAULT_CONNECTIONS = 5;
export const SQL_READER_MAX_CONNECTIONS = 100;
export const SQL_READER_MAX_ALLOWED_IPS = 32;

/** The short name of the role `vitral_browser`: the reader `browser` on the database `vitral`. */
const RESERVED_ROLE_SHORT_NAME = "browser";

/** A Postgres identifier is at most 63 bytes. A reader password (64 hex) never fits. */
const READER_REFERENCE = /^[A-Za-z0-9_$.-]{1,63}$/;

/**
 * True for a short name or a role name the console can send as a path
 * segment: 1–63 of `[A-Za-z0-9_$.-]`, and not `.` or `..`. A password is 64
 * hex characters, so it is never accepted and never reaches a URL.
 */
export function isSqlReaderReference(value: string): boolean {
  return READER_REFERENCE.test(value) && value !== "." && value !== "..";
}

/**
 * The name to send for `role` when acting on it from the list.
 *
 * The engine resolves a name as a short name first (`<database>_<name>`),
 * then as a role. So a role `app_metabase` is read as the short name of
 * `app_app_metabase` when that reader also exists. The list has no short
 * names, but in that case the other role gives the database away, and the
 * short name (`metabase`) is unambiguous. Otherwise the role is sent.
 *
 * One role is never sent as is: `vitral_browser`. The engine reads that
 * text as the data browser's reserved short name and answers 400. That role
 * can only be the reader `browser` on the database `vitral` (a name starts
 * with a letter, so the split is at its only `_`), and the browser's own
 * role is `<database>_vitral_browser`, which is never listed. So the short
 * name `browser` is sent.
 */
export function sqlReaderReference(role: string, roles: readonly string[]): string {
  if (role === SQL_READER_RESERVED_NAME) return RESERVED_ROLE_SHORT_NAME;
  for (const other of roles) {
    if (other === role || !other.endsWith(`_${role}`)) continue;
    const database = other.slice(0, other.length - role.length - 1);
    if (database !== "" && role.startsWith(`${database}_`)) return role.slice(database.length + 1);
  }
  return role;
}

/** Split a list typed by hand (one per line, or separated by commas or spaces). Empty entries are dropped. */
export function splitList(text: string, separators: RegExp = /[\s,]+/): string[] {
  return text
    .split(separators)
    .map((item) => item.trim())
    .filter((item) => item !== "");
}

export type SqlReadersErrorKind =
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
 * A failed SQL readers call. `detail` is the text the engine or the console
 * server returned, as returned (such as `there is no reader metabase`).
 */
export class SqlReadersRequestError extends Error {
  constructor(
    readonly kind: SqlReadersErrorKind,
    readonly status: number | null,
    readonly detail: string | null = null,
  ) {
    super(detail ? `${kind}: ${detail}` : kind);
    this.name = "SqlReadersRequestError";
  }
}

export interface SqlReadersClientOptions {
  /** Same-origin proxy prefix. Default `/api/engine`. */
  base?: string;
  fetch?: FetchLike;
  /** Called on a 401: the session ended or the admin token changed. */
  onUnauthorized?: () => void;
}

export interface SqlReadersClient {
  /** Every reader and the database's hardening state. No passwords. */
  list(signal?: AbortSignal): Promise<SqlReaderList>;
  /** Create a reader. The result holds the password: show it once, keep no copy. */
  create(input: CreateSqlReaderInput): Promise<CreatedSqlReader>;
  /** Replace the reader's networks. `[]` empties the list. The password does not change. */
  setAllowedIps(name: string, allowedIps: string[]): Promise<SqlReaderEntry>;
  /** Revoke by short name or role name: drop the role and close its sessions. */
  revoke(name: string): Promise<RevokedSqlReader>;
}

/** Proxy path of the SQL readers collection. */
export function sqlReadersPath(base: string): string {
  return `${base}/admin/sql-readers`;
}

/**
 * Proxy path of one reader. It takes a short name or a role name only;
 * anything else (a password included) is refused before a URL is built.
 */
export function sqlReaderPath(base: string, name: string): string {
  if (!isSqlReaderReference(name)) throw new SqlReadersRequestError("invalid_reference", null);
  return `${sqlReadersPath(base)}/${encodeURIComponent(name)}`;
}

export function createSqlReadersClient(options: SqlReadersClientOptions = {}): SqlReadersClient {
  const base = (options.base ?? ENGINE_PROXY_PREFIX).replace(/\/+$/, "");
  const fetchImpl = options.fetch ?? defaultFetch();

  async function send(path: string, init: RequestInit): Promise<unknown> {
    let response: Response;
    try {
      response = await consoleFetch(fetchImpl, path, { ...init, cache: "no-store" });
    } catch (error) {
      if (init.signal?.aborted) throw error;
      throw new SqlReadersRequestError("network", null);
    }
    if (response.status === 401) options.onUnauthorized?.();
    if (!response.ok) throw await errorOf(response);
    return response.json().catch(() => undefined);
  }

  return {
    async list(signal) {
      return parseSqlReaderList(await send(sqlReadersPath(base), { method: "GET", signal }));
    },

    async create({ name, tenants, allowedIps, connections }) {
      const body: CreateSqlReaderInput = { name };
      if (tenants !== undefined && tenants.length > 0) body.tenants = tenants;
      if (allowedIps !== undefined && allowedIps.length > 0) body.allowedIps = allowedIps;
      if (connections !== undefined) body.connections = connections;
      return parseCreatedSqlReader(await send(sqlReadersPath(base), { method: "POST", body: JSON.stringify(body) }));
    },

    async setAllowedIps(name, allowedIps) {
      const path = `${sqlReaderPath(base, name)}/allowed-ips`;
      return parseSqlReader(await send(path, { method: "PUT", body: JSON.stringify({ allowedIps }) }));
    },

    async revoke(name) {
      return parseRevokedSqlReader(await send(sqlReaderPath(base, name), { method: "DELETE" }));
    },
  };
}

/** `{"readers": [...], "hardening": {...}}`. Only the documented fields are kept; a `password` is dropped. */
export function parseSqlReaderList(value: unknown): SqlReaderList {
  if (!isRecord(value) || !Array.isArray(value.readers)) throw malformed();
  return { readers: value.readers.map(parseSqlReader), hardening: parseHardening(value.hardening) };
}

/** One reader row (also the body of an allowed-IPs change). Only the documented fields are kept. */
export function parseSqlReader(value: unknown): SqlReaderEntry {
  if (!isRecord(value)) throw malformed();
  return {
    role: text(value.role),
    tenants: optionalTexts(value.tenants),
    allowedIps: optionalTexts(value.allowedIps) ?? [],
    createdAt: text(value.createdAt),
    roleExists: flag(value.roleExists),
    login: value.login === undefined || value.login === null ? null : flag(value.login),
  };
}

export function parseCreatedSqlReader(value: unknown): CreatedSqlReader {
  if (!isRecord(value)) throw malformed();
  const connections = value.connections;
  if (typeof connections !== "number" || !Number.isFinite(connections)) throw malformed();
  const password = text(value.password);
  if (password === "") throw malformed();
  return {
    role: text(value.role),
    password,
    database: text(value.database),
    schema: text(value.schema),
    tenants: optionalTexts(value.tenants),
    allowedIps: optionalTexts(value.allowedIps) ?? [],
    connections,
    skipped: optionalTexts(value.skipped) ?? [],
  };
}

export function parseRevokedSqlReader(value: unknown): RevokedSqlReader {
  if (!isRecord(value)) throw malformed();
  return { role: text(value.role), revoked: value.revoked === true };
}

function parseHardening(value: unknown): SqlHardening | null {
  if (value === undefined || value === null) return null;
  if (!isRecord(value)) throw malformed();
  return { status: text(value.status), missing: optionalTexts(value.missing) ?? [] };
}

function text(value: unknown): string {
  if (typeof value !== "string") throw malformed();
  return value;
}

function flag(value: unknown): boolean {
  if (typeof value !== "boolean") throw malformed();
  return value;
}

function optionalTexts(value: unknown): string[] | null {
  if (value === undefined || value === null) return null;
  if (!Array.isArray(value)) throw malformed();
  return value.map(text);
}

function malformed(): SqlReadersRequestError {
  return new SqlReadersRequestError("malformed", null);
}

async function errorOf(response: Response): Promise<SqlReadersRequestError> {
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
  if (status === 401) return new SqlReadersRequestError("unauthorized", status, detail);
  if (status === 400) return new SqlReadersRequestError("bad_request", status, detail);
  if (status === 404) return new SqlReadersRequestError("not_found", status, detail);
  if (status === 409) return new SqlReadersRequestError("conflict", status, detail);
  if (status === 413) return new SqlReadersRequestError("too_large", status, detail);
  if (status === 502 || status === 504 || code === "engine_unreachable") return new SqlReadersRequestError("unreachable", status, detail);
  return new SqlReadersRequestError("engine", status, detail);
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
