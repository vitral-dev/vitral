import { describe, expect, test } from "bun:test";
import {
  createSqlReadersClient,
  isSqlReaderReference,
  parseCreatedSqlReader,
  parseSqlReaderList,
  splitList,
  sqlReaderPath,
  sqlReaderReference,
  sqlReadersPath,
  SqlReadersRequestError,
  type FetchLike,
} from "../src/client";
import { DATABASE, fakePassword, initialReaders } from "./sql-readers-engine";

interface Call {
  input: string;
  init: RequestInit;
}

function recorder(respond: (call: Call) => Response | Promise<Response>) {
  const calls: Call[] = [];
  const fetch: FetchLike = async (input, init = {}) => {
    const call = { input, init };
    calls.push(call);
    return respond(call);
  };
  return { calls, fetch };
}

function json(status: number, body: unknown): Response {
  return new Response(JSON.stringify(body), { status, headers: { "content-type": "application/json" } });
}

async function rejection(promise: Promise<unknown>): Promise<SqlReadersRequestError> {
  try {
    await promise;
  } catch (error) {
    if (error instanceof SqlReadersRequestError) return error;
    throw error;
  }
  throw new Error("expected a rejection");
}

const NEW_PASSWORD = fakePassword(42);
/** The engine's real password shape: 64 hex. */
const HEX_PASSWORD = "0123456789abcdef".repeat(4);

function created(overrides: Record<string, unknown> = {}) {
  return {
    role: `${DATABASE}_looker`,
    password: NEW_PASSWORD,
    database: DATABASE,
    schema: "vitral_read",
    tenants: null,
    allowedIps: [],
    connections: 5,
    skipped: [],
    ...overrides,
  };
}

describe("SQL readers client", () => {
  test("list calls the same-origin proxy and keeps only the documented fields", async () => {
    // An engine that (wrongly) sent a password: the client drops it.
    const leaky = initialReaders().map((row) => ({ ...row, password: NEW_PASSWORD, verifier: "SCRAM-SHA-256$4096:x" }));
    const { calls, fetch } = recorder(() => json(200, { readers: leaky, hardening: { status: "ok", missing: [] }, extra: NEW_PASSWORD }));
    const list = await createSqlReadersClient({ fetch }).list();
    expect(calls).toHaveLength(1);
    expect(calls[0]?.input).toBe("/api/engine/admin/sql-readers");
    expect(calls[0]?.init.method).toBe("GET");
    expect(calls[0]?.init.body).toBeUndefined();
    expect(calls[0]?.init.cache).toBe("no-store");
    const headers = new Headers(calls[0]?.init.headers);
    expect(headers.get("x-vitral-console")).toBe("1");
    expect(headers.get("accept")).toBe("application/json");
    expect(headers.get("authorization")).toBeNull();
    expect(list.readers).toEqual(initialReaders());
    expect(list.hardening).toEqual({ status: "ok", missing: [] });
    for (const row of list.readers) expect(Object.keys(row)).toEqual(["role", "tenants", "allowedIps", "createdAt", "roleExists", "login"]);
    expect(Object.keys(list)).toEqual(["readers", "hardening"]);
    expect(JSON.stringify(list)).not.toContain(NEW_PASSWORD);
    expect(JSON.stringify(list)).not.toContain("SCRAM");
  });

  test("tenants null means every tenant; absent optional fields are tolerated; anything else malformed is refused", () => {
    const list = parseSqlReaderList({ readers: [{ role: "r", tenants: null, createdAt: "t", roleExists: true }] });
    expect(list).toEqual({ readers: [{ role: "r", tenants: null, allowedIps: [], createdAt: "t", roleExists: true, login: null }], hardening: null });
    expect(parseSqlReaderList({ readers: [], hardening: { status: "pending", missing: ["lo_import"] } }).hardening).toEqual({
      status: "pending",
      missing: ["lo_import"],
    });
    const bad: unknown[] = [
      null,
      [],
      { readers: null },
      { readers: [null] },
      { readers: [{ role: 1, createdAt: "t", roleExists: true }] },
      { readers: [{ role: "r", createdAt: "t", roleExists: "yes" }] },
      { readers: [{ role: "r", createdAt: "t", roleExists: true, tenants: "acme" }] },
      { readers: [{ role: "r", createdAt: "t", roleExists: true, allowedIps: [1] }] },
      { readers: [], hardening: "ok" },
      { keys: [] },
    ];
    for (const value of bad) expect(() => parseSqlReaderList(value)).toThrow(SqlReadersRequestError);
  });

  test("create posts only what was given and returns the password to the caller", async () => {
    const { calls, fetch } = recorder(() => json(201, created()));
    const client = createSqlReadersClient({ fetch });

    const result = await client.create({ name: "looker" });
    expect(result).toEqual(created());
    expect(result.password).toBe(NEW_PASSWORD);
    expect(calls[0]?.input).toBe("/api/engine/admin/sql-readers");
    expect(calls[0]?.init.method).toBe("POST");
    expect(calls[0]?.init.body).toBe(JSON.stringify({ name: "looker" }));
    expect(new Headers(calls[0]?.init.headers).get("content-type")).toBe("application/json");

    await client.create({ name: "looker", tenants: [], allowedIps: [] });
    expect(calls[1]?.init.body).toBe(JSON.stringify({ name: "looker" }));
    await client.create({ name: "looker", tenants: ["acme", "beta"], allowedIps: ["203.0.113.0/24"], connections: 2 });
    expect(calls[2]?.init.body).toBe(JSON.stringify({ name: "looker", tenants: ["acme", "beta"], allowedIps: ["203.0.113.0/24"], connections: 2 }));

    for (const call of calls) expect(call.input).not.toContain(NEW_PASSWORD);
  });

  test("a 201 without a password, or with a wrong shape, is malformed", async () => {
    for (const body of [created({ password: undefined }), created({ password: "" }), created({ connections: "5" }), created({ skipped: "x" })]) {
      const { fetch } = recorder(() => json(201, body));
      expect((await rejection(createSqlReadersClient({ fetch }).create({ name: "looker" }))).kind).toBe("malformed");
    }
    expect(parseCreatedSqlReader(created({ tenants: ["acme"], skipped: undefined })).skipped).toEqual([]);
  });

  test("setAllowedIps PUTs the list to the encoded name, and [] empties it", async () => {
    const row = { ...initialReaders()[1], allowedIps: [] as string[], password: NEW_PASSWORD };
    const { calls, fetch } = recorder(() => json(200, row));
    const client = createSqlReadersClient({ fetch });
    const result = await client.setAllowedIps(`${DATABASE}_agency`, []);
    expect(calls[0]?.input).toBe(`/api/engine/admin/sql-readers/${DATABASE}_agency/allowed-ips`);
    expect(calls[0]?.init.method).toBe("PUT");
    expect(calls[0]?.init.body).toBe(JSON.stringify({ allowedIps: [] }));
    expect(result.allowedIps).toEqual([]);
    expect(JSON.stringify(result)).not.toContain(NEW_PASSWORD);

    await client.setAllowedIps("agency", ["192.0.2.1", "198.51.100.0/24"]);
    expect(calls[1]?.input).toBe("/api/engine/admin/sql-readers/agency/allowed-ips");
    expect(calls[1]?.init.body).toBe(JSON.stringify({ allowedIps: ["192.0.2.1", "198.51.100.0/24"] }));
  });

  test("revoke sends DELETE to the name and reads `{ role, revoked }`", async () => {
    const { calls, fetch } = recorder(() => json(200, { role: `${DATABASE}_metabase`, revoked: true }));
    const result = await createSqlReadersClient({ fetch }).revoke("metabase");
    expect(calls[0]?.input).toBe("/api/engine/admin/sql-readers/metabase");
    expect(calls[0]?.init.method).toBe("DELETE");
    expect(calls[0]?.init.body).toBeUndefined();
    expect(result).toEqual({ role: `${DATABASE}_metabase`, revoked: true });
  });

  test("a password, a path, or an empty name never reaches a URL", async () => {
    const { calls, fetch } = recorder(() => json(200, {}));
    const client = createSqlReadersClient({ fetch });
    for (const name of [HEX_PASSWORD, "", ".", "..", "a/b", "a b", "a?b", "a#b", "x".repeat(64), "a%2Fb", "test password"]) {
      expect((await rejection(client.revoke(name))).kind).toBe("invalid_reference");
      expect((await rejection(client.setAllowedIps(name, []))).kind).toBe("invalid_reference");
    }
    expect(calls).toHaveLength(0);
    expect(isSqlReaderReference("metabase")).toBe(true);
    expect(isSqlReaderReference(`${DATABASE}_metabase`)).toBe(true);
    expect(isSqlReaderReference("x".repeat(63))).toBe(true);
    expect(isSqlReaderReference(HEX_PASSWORD)).toBe(false);
    expect(() => sqlReaderPath("/api/engine", HEX_PASSWORD)).toThrow(SqlReadersRequestError);
    expect(sqlReaderPath("/api/engine", "looker")).toBe("/api/engine/admin/sql-readers/looker");
    expect(sqlReadersPath("/x")).toBe("/x/admin/sql-readers");
  });

  test("the reference is the role, or the short name when the role is also another reader's short name", () => {
    const roles = ["app_metabase", "app_app_metabase", "app_looker", "other_x"];
    // `app_metabase` sent as-is would resolve to `app_app_metabase` first.
    expect(sqlReaderReference("app_metabase", roles)).toBe("metabase");
    expect(sqlReaderReference("app_app_metabase", roles)).toBe("app_app_metabase");
    expect(sqlReaderReference("app_looker", roles)).toBe("app_looker");
    expect(sqlReaderReference("other_x", roles)).toBe("other_x");
    expect(sqlReaderReference("lonely", [])).toBe("lonely");
    // A role that only ends the same way but does not share the database prefix is not ambiguous.
    expect(sqlReaderReference("x_y", ["z_x_y"])).toBe("x_y");
  });

  test("the reader `browser` on the database `vitral` is sent by its short name, not the reserved `vitral_browser`", () => {
    // The engine reads `vitral_browser` as the data browser's reserved short name and answers 400.
    expect(sqlReaderReference("vitral_browser", ["vitral_metabase", "vitral_browser"])).toBe("browser");
    expect(sqlReaderReference("vitral_browser", [])).toBe("browser");
    // Only that exact role: a reader whose role merely ends the same way is sent as is.
    expect(sqlReaderReference("app_vitral_browser_x", [])).toBe("app_vitral_browser_x");
    expect(sqlReaderReference("vitral_browsers", [])).toBe("vitral_browsers");
  });

  test("splitList splits lines, commas, and spaces, and drops empties", () => {
    expect(splitList(" 203.0.113.0/24,198.51.100.7\n\n 192.0.2.1  ")).toEqual(["203.0.113.0/24", "198.51.100.7", "192.0.2.1"]);
    expect(splitList("")).toEqual([]);
    expect(splitList("acme corp\nbeta, gamma", /[\n,]+/)).toEqual(["acme corp", "beta", "gamma"]);
  });

  test("errors keep the engine's text and map to a kind", async () => {
    const cases: [number, unknown, string, string | null][] = [
      [400, { error: "invalid reader name: use 1–32 of [a-z0-9_], starting with a letter" }, "bad_request", "invalid reader name: use 1–32 of [a-z0-9_], starting with a letter"],
      [400, { error: "that name is reserved for the data browser" }, "bad_request", "that name is reserved for the data browser"],
      [409, { error: "role app_x already exists; to change its password or tenants, revoke it and create it again" }, "conflict", "role app_x already exists; to change its password or tenants, revoke it and create it again"],
      [409, { error: "the database is not hardened for SQL readers (lo_import). a Postgres superuser must run, in this database: vitral sql harden --print | psql -v ON_ERROR_STOP=1 -d app" }, "conflict", "the database is not hardened for SQL readers (lo_import). a Postgres superuser must run, in this database: vitral sql harden --print | psql -v ON_ERROR_STOP=1 -d app"],
      [404, { error: "there is no reader x" }, "not_found", "there is no reader x"],
      [413, { error: "body too large" }, "too_large", "body too large"],
      [400, { error: { code: "invalid_request", message: "Request body is too large." } }, "bad_request", "Request body is too large."],
      [502, { error: { code: "internal", message: "The console cannot reach the engine." } }, "unreachable", "The console cannot reach the engine."],
      [500, { error: "internal error" }, "engine", "internal error"],
      [503, "plain text", "engine", "plain text"],
    ];
    for (const [status, body, kind, detail] of cases) {
      const { fetch } = recorder(() => (typeof body === "string" ? new Response(body, { status }) : json(status, body)));
      const error = await rejection(createSqlReadersClient({ fetch }).create({ name: "x" }));
      expect(error.kind).toBe(kind as SqlReadersRequestError["kind"]);
      expect(error.status).toBe(status);
      expect(error.detail).toBe(detail);
    }
  });

  test("a 401 calls onUnauthorized; a failed fetch is a network error; an abort is passed on", async () => {
    let ended = 0;
    const unauthorized = recorder(() => json(401, { error: { code: "unauthorized", message: "The session ended. Sign in again." } }));
    const error = await rejection(createSqlReadersClient({ fetch: unauthorized.fetch, onUnauthorized: () => (ended += 1) }).list());
    expect(error.kind).toBe("unauthorized");
    expect(ended).toBe(1);

    const down: FetchLike = async () => {
      throw new TypeError("connection refused");
    };
    expect((await rejection(createSqlReadersClient({ fetch: down }).revoke("x"))).kind).toBe("network");

    const controller = new AbortController();
    controller.abort();
    const aborting: FetchLike = async (_input, init) => {
      throw init?.signal?.reason ?? new DOMException("aborted", "AbortError");
    };
    let caught: unknown;
    try {
      await createSqlReadersClient({ fetch: aborting }).list(controller.signal);
    } catch (thrown) {
      caught = thrown;
    }
    expect(caught).not.toBeInstanceOf(SqlReadersRequestError);
  });

  test("the base prefix is configurable and a trailing slash is dropped", async () => {
    const { calls, fetch } = recorder(() => json(200, { readers: [] }));
    await createSqlReadersClient({ fetch, base: "/api/other/" }).list();
    expect(calls[0]?.input).toBe("/api/other/admin/sql-readers");
  });
});
