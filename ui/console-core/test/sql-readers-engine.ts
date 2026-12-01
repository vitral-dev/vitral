/**
 * A fake engine for the SQL readers tests: `/admin/data/tables` for sign-in,
 * and the `/admin/sql-readers` routes of `src/admin.rs` over an in-memory
 * list. Error texts are the engine's own. Passwords are obviously fake
 * (`test-password-not-real-` plus a counter). Not a test file on its own.
 */

import { ADMIN_TOKEN, engineJson, mockEngine } from "./helpers";

export const DATABASE = "vitral_test";

export interface FakeSqlReader {
  role: string;
  tenants: string[] | null;
  allowedIps: string[];
  createdAt: string;
  roleExists: boolean;
  login: boolean;
}

/** An obviously fake password. */
export function fakePassword(n: number): string {
  return `test-password-not-real-${n}`;
}

/** A password the engine "issued" before the test, kept only to check it never shows up. */
export const OLD_PASSWORD = fakePassword(0);

export const SHAPE_ERROR = 'expected {"name": string, "tenants"?: string[], "allowedIps"?: string[], "connections"?: number}';
export const NAME_ERROR = "invalid reader name: use 1–32 of [a-z0-9_], starting with a letter";
export const RESERVED_ERROR = "that name is reserved for the data browser";
export const UNHARDENED_ERROR = `the database is not hardened for SQL readers (lo_import, pg_advisory_lock). a Postgres superuser must run, in this database: vitral sql harden --print | psql -v ON_ERROR_STOP=1 -d ${DATABASE}`;

export function existsError(role: string): string {
  return `role ${role} already exists; to change its password or tenants, revoke it and create it again`;
}

export function missingError(name: string): string {
  return `there is no reader ${name}`;
}

export function initialReaders(database: string = DATABASE): FakeSqlReader[] {
  return [
    {
      role: `${database}_metabase`,
      tenants: null,
      allowedIps: [],
      createdAt: "2026-11-01T09:00:00.123456+00:00",
      roleExists: true,
      login: true,
    },
    {
      role: `${database}_agency`,
      tenants: ["acme", "beta"],
      allowedIps: ["203.0.113.0/24", "198.51.100.7/32"],
      createdAt: "2026-11-10T10:00:00+00:00",
      roleExists: true,
      login: true,
    },
    {
      role: `${database}_restored`,
      tenants: ["acme"],
      allowedIps: [],
      createdAt: "2026-10-01T08:00:00+00:00",
      roleExists: false,
      login: false,
    },
  ];
}

export interface SqlReadersEngineOptions {
  /** Never answer the reader routes (timeout tests). */
  hang?: boolean;
  /** Add a `password` to every listed row, as a broken engine might. */
  leakInList?: boolean;
  /** `hardening.status` is `pending` and create answers 409. */
  unhardened?: boolean;
  /** The engine's `current_database()`. Default `DATABASE`. */
  database?: string;
  /** The readers at start. Default `initialReaders(database)`. */
  readers?: FakeSqlReader[];
}

const NAME = /^[a-z][a-z0-9_]{0,31}$/;
const IP = /^(\d{1,3}\.){3}\d{1,3}(\/\d{1,2})?$/;

/** An in-memory engine with the SQL reader routes of `src/admin.rs`. */
export function sqlReadersEngine(options: SqlReadersEngineOptions = {}) {
  const database = options.database ?? DATABASE;
  const readers = options.readers ?? initialReaders(database);
  /** Every password issued while the test ran. */
  const issued: string[] = [];
  let counter = 0;
  let clock = 0;
  const now = () => `2026-12-01T12:${String(clock++).padStart(2, "0")}:00+00:00`;
  const noStore = { "cache-control": "no-store" };

  /** Short name first, then the role, as `find_reader` does. */
  function find(name: string): FakeSqlReader | undefined {
    return readers.find((row) => row.role === `${database}_${name}`) ?? readers.find((row) => row.role === name);
  }

  /** `is_browser_name`: the reserved short name, or this database's exact browser role. */
  function isBrowserName(name: string): boolean {
    return name === "vitral_browser" || name === `${database}_vitral_browser`;
  }

  function ips(list: string[]): string[] | string {
    if (list.length > 32) return "at most 32 networks per reader";
    const out: string[] = [];
    for (const raw of list) {
      const text = raw.trim();
      if (!IP.test(text)) return `invalid network: ${raw}`;
      out.push(text.includes("/") ? text : `${text}/32`);
    }
    return out;
  }

  async function body(request: Request): Promise<Record<string, unknown> | null> {
    try {
      const value: unknown = JSON.parse(await request.text());
      return typeof value === "object" && value !== null && !Array.isArray(value) ? (value as Record<string, unknown>) : {};
    } catch {
      return null;
    }
  }

  function stringList(value: unknown): string[] | null | undefined {
    if (value === undefined || value === null) return null;
    if (!Array.isArray(value) || !value.every((item) => typeof item === "string")) return undefined;
    return value as string[];
  }

  const engine = mockEngine(async (request) => {
    if (request.headers.get("authorization") !== `Bearer ${ADMIN_TOKEN}`) {
      return new Response(null, { status: 401, headers: { "www-authenticate": "Bearer" } });
    }
    const url = new URL(request.url);
    if (url.pathname === "/admin/data/tables") return engineJson(200, { tables: [] });
    const match = /^\/admin\/sql-readers(?:\/([^/]+)(\/allowed-ips)?)?$/.exec(url.pathname);
    if (!match) return new Response(null, { status: 404 });
    if (options.hang) {
      return new Promise<Response>((_, reject) => request.signal.addEventListener("abort", () => reject(request.signal.reason)));
    }
    const name = match[1] === undefined ? null : decodeURIComponent(match[1]);
    const allow = match[2] !== undefined;

    if (name === null && request.method === "GET") {
      const listed = readers.map((row) => (options.leakInList ? { ...row, password: issued[0] ?? OLD_PASSWORD } : row));
      const hardening = options.unhardened ? { status: "pending", missing: ["lo_import", "pg_advisory_lock"] } : { status: "ok", missing: [] };
      return engineJson(200, { readers: listed, hardening }, noStore);
    }

    if (name === null && request.method === "POST") {
      const value = await body(request);
      if (value === null) return engineJson(400, { error: "invalid JSON" });
      if (typeof value.name !== "string") return engineJson(400, { error: SHAPE_ERROR });
      const tenants = stringList(value.tenants);
      const allowed = stringList(value.allowedIps);
      if (tenants === undefined || allowed === undefined) return engineJson(400, { error: SHAPE_ERROR });
      let connections = 5;
      if (value.connections !== undefined && value.connections !== null) {
        if (typeof value.connections !== "number" || !Number.isInteger(value.connections)) return engineJson(400, { error: SHAPE_ERROR });
        connections = value.connections;
      }
      if (tenants !== null && (tenants.length === 0 || tenants.some((tenant) => tenant === ""))) return engineJson(400, { error: "empty tenant" });
      if (connections < 1 || connections > 100) return engineJson(400, { error: "connections: 1 to 100" });
      const networks = ips(allowed ?? []);
      if (typeof networks === "string") return engineJson(400, { error: networks });
      if (value.name === "vitral_browser") return engineJson(400, { error: RESERVED_ERROR });
      if (!NAME.test(value.name)) return engineJson(400, { error: NAME_ERROR });
      if (options.unhardened) return engineJson(409, { error: UNHARDENED_ERROR });
      const role = `${database}_${value.name}`;
      if (readers.some((row) => row.role === role)) return engineJson(409, { error: existsError(role) });
      counter += 1;
      const password = fakePassword(counter);
      issued.push(password);
      readers.push({ role, tenants, allowedIps: networks, createdAt: now(), roleExists: true, login: true });
      return engineJson(
        201,
        { role, password, database, schema: "vitral_read", tenants, allowedIps: networks, connections, skipped: ["_auth_x: reserved name of the _auth area"] },
        noStore,
      );
    }

    if (name !== null && allow && request.method === "PUT") {
      const value = await body(request);
      if (value === null) return engineJson(400, { error: "invalid JSON" });
      const list = stringList(value.allowedIps);
      if (!list) return engineJson(400, { error: 'expected {"allowedIps": string[]}' });
      const networks = ips(list);
      if (typeof networks === "string") return engineJson(400, { error: networks });
      if (isBrowserName(name)) return engineJson(400, { error: "the browser reader cannot be modified" });
      const row = find(name);
      if (!row) return engineJson(404, { error: missingError(name) });
      row.allowedIps = networks;
      return engineJson(200, { ...row }, noStore);
    }

    if (name !== null && !allow && request.method === "DELETE") {
      if (isBrowserName(name)) return engineJson(400, { error: "the browser reader cannot be revoked" });
      const row = find(name);
      if (!row) return engineJson(404, { error: missingError(name) });
      readers.splice(readers.indexOf(row), 1);
      // The engine does not mark this one no-store; the console relay does.
      return engineJson(200, { role: row.role, revoked: true });
    }

    return new Response(null, { status: 405 });
  });
  return { ...engine, readers, issued };
}
