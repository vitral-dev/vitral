/**
 * A fake engine for the keys tests: `/admin/data/tables` for sign-in, and the
 * `/admin/keys` and `/admin/admin-keys` routes of `src/admin.rs` over two
 * in-memory lists. Error texts are the engine's own. Key texts are obviously
 * fake (`vtk_` / `vak_` plus a counter and zeros). Not a test file on its own.
 */

import { ADMIN_TOKEN, engineJson, mockEngine } from "./helpers";

export interface FakeApiKey {
  id: string;
  project: string;
  name: string;
  prefix: string;
  tenant: string | null;
  createdAt: string;
  revokedAt: string | null;
  lastUsedAt: string | null;
}

export interface FakeDataBrowserKey {
  id: string;
  name: string;
  prefix: string;
  scopes: string[];
  createdAt: string;
  revokedAt: string | null;
}

/** An obviously fake key text: the mark, an 8-hex counter, then zeros (64 hex in all). */
export function fakeKeyText(mark: "vtk" | "vak", n: number): string {
  return `${mark}_${n.toString(16).padStart(8, "0")}${"0".repeat(56)}`;
}

/** The engine's prefix: the mark plus the first 8 hex characters. */
export function fakePrefix(key: string): string {
  return key.slice(0, 12);
}

/** A ULID-shaped fake id. */
export function fakeId(family: "A" | "B", n: number): string {
  return `01JTEST${family}${String(n).padStart(18, "0")}`;
}

/** Key texts the engine "issued" before the test, kept only to check they never show up. */
export const OLD_API_KEY_TEXT = fakeKeyText("vtk", 1);
export const OLD_DATA_BROWSER_KEY_TEXT = fakeKeyText("vak", 1);

const NAME = /^[A-Za-z0-9_.-]{1,64}$/;
const SCOPES = ["data:read", "data:write", "auth:admin"];
const API_SHAPE = 'expected {"name": string, "tenant"?: string}';
const DATA_BROWSER_SHAPE = 'expected {"name": string, "scope": "data:read" | "data:write" | "auth:admin"}';

export function initialApiKeys(): FakeApiKey[] {
  return [
    {
      id: fakeId("A", 1),
      project: "vitral_test",
      name: "backend",
      prefix: fakePrefix(OLD_API_KEY_TEXT),
      tenant: null,
      createdAt: "2026-11-01T09:00:00.123456+00:00",
      revokedAt: null,
      lastUsedAt: "2026-12-01T08:30:00+00:00",
    },
    {
      id: fakeId("A", 2),
      project: "vitral_test",
      name: "old-worker",
      prefix: fakePrefix(fakeKeyText("vtk", 2)),
      tenant: "acme",
      createdAt: "2026-10-01T09:00:00+00:00",
      revokedAt: "2026-11-15T12:00:00+00:00",
      lastUsedAt: null,
    },
    {
      id: fakeId("A", 3),
      project: "vitral_test",
      name: "tenant-sync",
      prefix: fakePrefix(fakeKeyText("vtk", 3)),
      tenant: "acme",
      createdAt: "2026-11-20T10:00:00+00:00",
      revokedAt: null,
      lastUsedAt: null,
    },
  ];
}

export function initialDataBrowserKeys(): FakeDataBrowserKey[] {
  return [
    {
      id: fakeId("B", 1),
      name: "browser-read",
      prefix: fakePrefix(OLD_DATA_BROWSER_KEY_TEXT),
      scopes: ["data:read"],
      createdAt: "2026-11-02T09:00:00+00:00",
      revokedAt: null,
    },
    {
      id: fakeId("B", 2),
      name: "auth-desk",
      prefix: fakePrefix(fakeKeyText("vak", 2)),
      scopes: ["auth:admin"],
      createdAt: "2026-11-03T09:00:00+00:00",
      revokedAt: "2026-11-25T09:00:00+00:00",
    },
  ];
}

export interface KeysEngineOptions {
  /** Never answer the key routes (timeout tests). */
  hang?: boolean;
  /** Add a `key` and a `hash` to every listed row, as a broken engine might. */
  leakInList?: boolean;
}

/** An in-memory engine with the key routes of `src/admin.rs`. */
export function keysEngine(options: KeysEngineOptions = {}) {
  const apiKeys = initialApiKeys();
  const dataBrowserKeys = initialDataBrowserKeys();
  /** Every key text minted while the test ran. */
  const issued: string[] = [];
  let counter = 0x10;
  let clock = 0;
  const now = () => `2026-12-01T12:${String(clock++).padStart(2, "0")}:00+00:00`;

  const engine = mockEngine(async (request) => {
    if (request.headers.get("authorization") !== `Bearer ${ADMIN_TOKEN}`) {
      return new Response(null, { status: 401, headers: { "www-authenticate": "Bearer" } });
    }
    const url = new URL(request.url);
    if (url.pathname === "/admin/data/tables") return engineJson(200, { tables: [] });
    const match = /^\/admin\/(keys|admin-keys)(?:\/([^/]+))?$/.exec(url.pathname);
    // Like the engine's router: an unknown route is a 404 with an empty body.
    if (!match) return new Response(null, { status: 404 });
    if (options.hang) {
      return new Promise<Response>((_, reject) => request.signal.addEventListener("abort", () => reject(request.signal.reason)));
    }
    const api = match[1] === "keys";
    const rows: (FakeApiKey | FakeDataBrowserKey)[] = api ? apiKeys : dataBrowserKeys;
    const reference = match[2] === undefined ? null : decodeURIComponent(match[2]);
    const noStore = { "cache-control": "no-store" };

    if (reference === null && request.method === "GET") {
      const listed = rows.map((row) => (options.leakInList ? { ...row, key: issued[0] ?? OLD_API_KEY_TEXT, hash: "00".repeat(32) } : row));
      return engineJson(200, api ? { keys: listed } : { adminKeys: listed }, noStore);
    }

    if (reference === null && request.method === "POST") {
      let body: unknown;
      try {
        body = JSON.parse(await request.text());
      } catch {
        return engineJson(400, { error: "invalid JSON" });
      }
      const value = (typeof body === "object" && body !== null ? body : {}) as Record<string, unknown>;
      const shape = api ? API_SHAPE : DATA_BROWSER_SHAPE;
      if (typeof value.name !== "string") return engineJson(400, { error: shape });
      const name = value.name;
      let tenant: string | null = null;
      let scope = "";
      // The engine checks the body's shape first, then the name, then the tenant or scope.
      if (api) {
        if (value.tenant !== undefined && value.tenant !== null) {
          if (typeof value.tenant !== "string") return engineJson(400, { error: shape });
          tenant = value.tenant;
        }
      } else {
        if (typeof value.scope !== "string") return engineJson(400, { error: shape });
        scope = value.scope;
      }
      if (!NAME.test(name)) return engineJson(400, { error: "invalid name" });
      if (tenant !== null && !NAME.test(tenant)) return engineJson(400, { error: "invalid tenant" });
      if (!api && !SCOPES.includes(scope)) return engineJson(400, { error: "invalid scope" });
      if (rows.some((row) => row.name === name && row.revokedAt === null)) {
        return engineJson(409, { error: "an active key with that name already exists" });
      }
      counter += 1;
      const key = fakeKeyText(api ? "vtk" : "vak", counter);
      issued.push(key);
      const id = fakeId(api ? "A" : "B", counter);
      const prefix = fakePrefix(key);
      if (api) {
        apiKeys.push({ id, project: "vitral_test", name, prefix, tenant, createdAt: now(), revokedAt: null, lastUsedAt: null });
        return engineJson(201, { id, name, prefix, key }, noStore);
      }
      dataBrowserKeys.push({ id, name, prefix, scopes: [scope], createdAt: now(), revokedAt: null });
      return engineJson(201, { id, name, prefix, scopes: [scope], key }, noStore);
    }

    if (reference !== null && request.method === "DELETE") {
      const byId = rows.find((row) => row.id === reference);
      const byName = rows.find((row) => row.name === reference && row.revokedAt === null);
      if (byId && byName && byId.id !== byName.id) return engineJson(409, { error: "matches one key's id and another key's name" });
      const row = byId ?? byName;
      if (!row) return engineJson(404, { error: "does not exist" });
      row.revokedAt ??= now();
      return engineJson(200, { ...row }, api ? {} : noStore);
    }

    // Like the engine's router: a wrong method is a 405 with an empty body.
    return new Response(null, { status: 405 });
  });
  return { ...engine, apiKeys, dataBrowserKeys, issued };
}
