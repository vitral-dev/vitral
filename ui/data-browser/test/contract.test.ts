import { readFileSync } from "node:fs";
import { join } from "node:path";
import { expect, test } from "bun:test";
import {
  columnHiddenByDefault,
  isCell,
  parseApiError,
  parseColumnInfo,
  parseCountRequest,
  parseCountResponse,
  parseRowResponse,
  parseRowsRequest,
  parseRowsResponse,
  parseTablesResponse,
  parseWriteRequest,
  parseWriteResponse,
  statusOf,
} from "../src/core/index";
import { isSortable, opsFor } from "../src/core/filters";

const fixtures = join(import.meta.dir, "../contract/fixtures");

function load(name: string): unknown {
  return JSON.parse(readFileSync(join(fixtures, name), "utf8"));
}

test("request fixtures parse and round-trip", () => {
  const bare = load("rows-request-default.json");
  expect(parseRowsRequest(bare)).toEqual(bare);

  const filtered = load("rows-request-filtered.json");
  expect(parseRowsRequest(filtered)).toEqual(filtered);

  const count = load("count-request.json");
  expect(parseCountRequest(count)).toEqual(count);
});

test("response fixtures parse and round-trip", () => {
  const rows = load("rows-response.json");
  expect(parseRowsResponse(rows)).toEqual(rows);

  const tables = load("tables-response.json");
  expect(parseTablesResponse(tables)).toEqual(tables);

  const count = load("count-response.json");
  expect(parseCountResponse(count)).toEqual(count);

  const error = load("error.json");
  expect(parseApiError(error)).toEqual(error);
  expect(statusOf("unknown_column")).toBe(400);

  const row = load("row-response.json");
  expect(parseRowResponse(row)).toEqual(row);

  const writes = load("writes-response.json");
  expect(parseWriteResponse(writes)).toEqual(writes);
});

test("write request and error fixtures parse", () => {
  const request = load("writes-request.json");
  expect(parseWriteRequest(request)).toEqual(request);
  expect(parseWriteRequest({ ops: [{ op: "upsert", id: "a" }] })).toBeNull();
  expect(parseWriteRequest({ ops: [{ op: "patch", id: "a", expectedVersion: 1, extra: true }] })).toBeNull();
  expect(parseWriteRequest({ ops: [{ op: "patch", id: "a", expectedVersion: 1.5, set: { title: "x" } }] })).toBeNull();
  expect(parseWriteRequest({ ops: [{ op: "replace", id: "a", expectedVersion: 1.5, document: { title: "x" } }] })).toBeNull();
  expect(parseWriteRequest({ ops: [{ op: "delete", id: "a", expectedVersion: 1.5 }] })).toBeNull();
  expect(parseWriteRequest({ ops: [{ op: "insert", document: ["nope"] }] })).toBeNull();

  const names = [
    "writes-error-schema-violation.json",
    "writes-error-immutable-field.json",
    "writes-error-too-many-ops.json",
    "writes-error-read-only-key.json",
    "writes-error-writes-disabled.json",
    "writes-error-protected-table.json",
    "writes-error-version-conflict.json",
    "writes-error-already-exists.json",
    "writes-error-conflict-retry.json",
  ];
  for (const name of names) {
    const body = load(name);
    expect(parseApiError(body)).toEqual(body);
  }
  expect(statusOf("schema_violation")).toBe(400);
  expect(statusOf("protected_table")).toBe(403);
  expect(statusOf("version_conflict")).toBe(409);
  expect(parseApiError({ error: { code: "version_conflict", message: "x", opIndex: -1, currentVersion: 1 } })).toBeNull();
  expect(parseApiError({ error: { code: "version_conflict", message: "x", opIndex: 0, currentVersion: 1.5 } })).toBeNull();
});

test("catalog fixture matches ops, sortability, and _doc hiding", () => {
  const tables = parseTablesResponse(load("tables-response.json"));
  expect(tables).not.toBeNull();
  for (const table of tables?.tables ?? []) {
    for (const column of table.columns) {
      expect(column.filterOps).toEqual([...opsFor(column.sqlType)]);
      expect(column.sortable).toBe(isSortable(column.sqlType));
      expect(column.hiddenByDefault).toBe(columnHiddenByDefault(column.name, table.declared));
    }
  }
  const owner = tables?.tables[0]?.columns.find((column) => column.name === "ownerId");
  expect(owner?.refTable).toBe("users");
  expect(owner?.kind).toBe("id");
  expect(tables?.tables[1]?.strict).toBeNull();
  expect(tables?.tables[1]?.estimatedRows).toBeNull();
});

test("cells accept null, strings, bools, and tagged values only", () => {
  expect(isCell(null)).toBe(true);
  expect(isCell(false)).toBe(true);
  expect(isCell("")).toBe(true);
  expect(isCell({ t: "num", v: "9007199254740993" })).toBe(true);
  expect(isCell({ t: "json", v: null })).toBe(true);
  expect(isCell({ t: "json", v: [1, { ok: true }] })).toBe(true);
  expect(isCell({ t: "trunc", preview: "abcd", bytes: 48000, sqlType: "text" })).toBe(true);
  expect(isCell({ t: "masked", kind: "secret" })).toBe(true);
  expect(isCell({ t: "masked", kind: "email", preview: "j•••@d•••.com" })).toBe(true);

  expect(isCell(1)).toBe(false);
  expect(isCell(1.5)).toBe(false);
  expect(isCell([])).toBe(false);
  expect(isCell({ t: "num", v: 1 })).toBe(false);
  expect(isCell({ t: "num", v: "1", extra: true })).toBe(false);
  expect(isCell({ t: "trunc", preview: "a", bytes: 1.5, sqlType: "text" })).toBe(false);
  expect(isCell({ t: "trunc", preview: "a", bytes: 1, sqlType: "nope" })).toBe(false);
  expect(isCell({ t: "nope" })).toBe(false);
  expect(isCell(undefined)).toBe(false);
  expect(isCell({ t: "masked", kind: "phone" })).toBe(false);
  expect(isCell({ t: "masked", kind: "secret", value: "x" })).toBe(false);
  expect(isCell({ t: "masked", kind: "email", preview: 1 })).toBe(false);
});

test("guards reject unknown fields and bad error bodies", () => {
  const rows = load("rows-response.json") as Record<string, unknown>;
  expect(parseRowsResponse({ ...rows, extra: 1 })).toBeNull();
  expect(parseRowsRequest({ filters: [], limit: 75 })).toBeNull();
  expect(parseRowsRequest({ filters: [], limit: "100" })).toBeNull();
  expect(parseRowsRequest({})).toEqual({ filters: [], limit: 100 });
  expect(parseColumnInfo({ name: "id" })).toBeNull();

  expect(parseApiError({ error: { code: "busy", message: "busy", retryAfter: 1 } })).toEqual({
    error: { code: "busy", message: "busy", retryAfter: 1 },
  });
  expect(parseApiError({ error: { code: "internal", message: "internal error" } })?.error.code).toBe("internal");
  expect(statusOf("internal")).toBe(500);
  expect(statusOf("sort_value_too_long")).toBe(422);
  expect(statusOf("query_timeout")).toBe(504);
  expect(statusOf("busy")).toBe(429);
  expect(statusOf("row_too_large")).toBe(413);
  expect(parseApiError({ error: { code: "busy", message: "x", retryAfter: -1 } })).toBeNull();
  expect(parseApiError({ error: { code: "busy", message: "x", retryAfter: 1.5 } })).toBeNull();
  expect(parseApiError({ error: { code: "nope", message: "x" } })).toBeNull();
  expect(parseApiError({ error: { code: "busy", message: "x" }, extra: 1 })).toBeNull();
});

test("optional catalog fields parse and bad values are rejected", () => {
  const tables = load("tables-response.json") as {
    tables: Record<string, unknown>[];
    skipped: string[];
    serverTime: string;
    capabilities?: unknown;
  };
  const clone = () => JSON.parse(JSON.stringify(tables)) as typeof tables;

  const withAccess = clone();
  withAccess.tables[0]!.access = "read_only";
  withAccess.capabilities = { writes: true };
  expect(parseTablesResponse(withAccess)).toEqual(withAccess);

  const hidden = clone();
  hidden.tables[1]!.access = "hidden";
  expect(parseTablesResponse(hidden)?.tables[1]?.access).toBe("hidden");

  const badAccess = clone();
  badAccess.tables[0]!.access = "nope";
  expect(parseTablesResponse(badAccess)).toBeNull();

  const badWrites = clone();
  badWrites.capabilities = { writes: "yes" };
  expect(parseTablesResponse(badWrites)).toBeNull();

  const extraCap = clone();
  extraCap.capabilities = { writes: true, audit: true };
  expect(parseTablesResponse(extraCap)).toBeNull();

  const badOps = clone();
  badOps.capabilities = { writes: true, writeOps: ["upsert"] };
  expect(parseTablesResponse(badOps)).toBeNull();

  const emptyCap = clone();
  emptyCap.capabilities = {};
  expect(parseTablesResponse(emptyCap)?.capabilities).toEqual({});

  const maskedRows = load("rows-response.json") as { rows: { cells: unknown[] }[] };
  const rows = JSON.parse(JSON.stringify(maskedRows)) as typeof maskedRows;
  rows.rows[0]!.cells[0] = { t: "masked", kind: "email", preview: "j•••@d•••.com" };
  expect(parseRowsResponse(rows)?.rows[0]?.cells[0]).toEqual({ t: "masked", kind: "email", preview: "j•••@d•••.com" });
});

test("a full row body parses", () => {
  const row = { id: "s01", tenantId: "acme", values: { title: "hello", n: 1 }, bytes: 12 };
  expect(parseRowResponse(row)).toEqual(row);
  expect(parseRowResponse({ ...row, version: 7 })).toEqual({ ...row, version: 7 });
  expect(parseRowResponse({ ...row, version: -1 })).toBeNull();
  expect(parseRowResponse({ ...row, version: 1.5 })).toBeNull();
  expect(parseRowResponse({ ...row, values: [] })).toBeNull();
});

test("redacted catalog and rows fixtures parse (engine-emitted masked cells)", () => {
  const tables = load("tables-response-redacted.json");
  const parsed = parseTablesResponse(tables);
  expect(parsed).toEqual(tables);
  expect(parsed?.tables.map((table) => table.name)).toEqual(["_auth.users", "_auth.sessions"]);
  expect(parsed?.tables.every((table) => table.access === "redacted")).toBe(true);
  const rows = load("rows-response-redacted.json");
  const page = parseRowsResponse(rows);
  expect(page).toEqual(rows);
  const email = page?.rows[0]?.cells[1];
  expect(email).toEqual({ t: "masked", kind: "email", preview: "a•••@e•••.com" });
  expect(page?.columns).toEqual(parsed?.tables[0]?.columns.map((column) => column.name));
});
