import { expect, test } from "bun:test";
import { URL_STATE_KEYS, decodeUrlState, encodeUrlState, type UrlState } from "../src/core/url-state";
import type { ValidateColumn } from "../src/core/filters";

function canonical(state: UrlState): UrlState {
  const out: UrlState = { filters: state.filters };
  if (state.table) out.table = state.table;
  if (state.sort && (state.sort.column !== "id" || state.sort.dir !== "asc")) out.sort = state.sort;
  if (state.tenantId) out.tenantId = state.tenantId;
  if (state.rowId) out.rowId = state.rowId;
  if (state.limit && state.limit !== 100) out.limit = state.limit;
  if (state.tab && state.tab !== "data") out.tab = state.tab;
  if (state.pane && state.pane !== "fields") out.pane = state.pane;
  return out;
}

test("round-trips through the query string", () => {
  const state: UrlState = {
    table: "deals",
    sort: { column: "amount", dir: "desc" },
    filters: [
      { column: "status", op: "eq", value: "open" },
      { column: "amount", op: "gt", value: "10" },
      { column: "title", op: "contains", value: "100%_ok" },
      { column: "tag", op: "in", value: ["a", "b,c", "d\\e", "hello world"] },
      { column: "deletedAt", op: "is_null" },
      { column: "note", op: "eq", value: "" },
    ],
    tenantId: "acme",
    rowId: "s01h",
    limit: 50,
    tab: "schema",
    pane: "json",
  };
  const params = encodeUrlState(state);
  expect(params.get("table")).toBe("deals");
  expect(params.get("tenant")).toBe("acme");
  expect(params.get("sort")).toBe("amount.desc");
  expect(params.getAll("f")).toEqual([
    "status.eq.open",
    "amount.gt.10",
    "title.contains.100%_ok",
    "tag.in.a,b\\,c,d\\\\e,hello world",
    "deletedAt.is_null",
    "note.eq.",
  ]);
  expect(params.get("size")).toBe("50");
  expect(params.get("row")).toBe("s01h");
  expect(params.get("tab")).toBe("schema");
  expect(params.get("pane")).toBe("json");
  expect(params.has("cursor")).toBe(false);
  expect(params.has("mode")).toBe(false);
  for (const key of params.keys()) expect(URL_STATE_KEYS).toContain(key);
  expect(decodeUrlState(params.toString())).toEqual(canonical(state));
  expect(decodeUrlState(params)).toEqual(canonical(state));
});

test("omits the default sort, page size, tab, and pane, and does not store a cursor", () => {
  const params = encodeUrlState({
    filters: [],
    sort: { column: "id", dir: "asc" },
    limit: 100,
    tab: "data",
    pane: "fields",
  });
  expect(params.toString()).toBe("");
  expect(decodeUrlState(params)).toEqual({ filters: [] });
  expect(encodeUrlState({ filters: [], sort: { column: "id", dir: "desc" } }).get("sort")).toBe("id.desc");
  expect(encodeUrlState({ filters: [], tab: "activity" }).get("tab")).toBe("activity");
  expect(encodeUrlState({ filters: [], pane: "json" }).get("pane")).toBe("json");
});

test("drops garbage and keeps the valid filters in order", () => {
  const params = new URLSearchParams();
  params.append("sort", "nope");
  params.append("sort", "amount.desc");
  params.append("f", "???");
  params.append("f", "status.eq");
  params.append("f", "status.eq.open");
  params.append("f", "deletedAt.is_null.extra");
  params.append("f", "deletedAt.is_null");
  params.set("size", "999");
  params.append("size", "250");
  params.set("tenant", "");
  params.set("row", "");
  params.set("bogus", "1");
  params.set("tab", "EDIT");
  params.append("tab", "activity");
  params.set("pane", "nope");
  params.append("pane", "fields");
  params.set("mode", "edit");
  params.set("pending", "1");
  expect(decodeUrlState(params)).toEqual({
    sort: { column: "amount", dir: "desc" },
    filters: [
      { column: "status", op: "eq", value: "open" },
      { column: "deletedAt", op: "is_null" },
    ],
    limit: 250,
    tab: "activity",
    pane: "fields",
  });
  expect(decodeUrlState(params)).not.toHaveProperty("mode");
});

test("mode and pending changes are never encoded", () => {
  expect(URL_STATE_KEYS).not.toContain("mode");
  expect(URL_STATE_KEYS).not.toContain("pending");
  const state = { filters: [], tab: "schema", mode: "edit", pending: [{ id: "1" }] } as UrlState;
  const params = encodeUrlState(state);
  expect(params.get("tab")).toBe("schema");
  expect(params.has("mode")).toBe(false);
  expect(params.has("pending")).toBe(false);
  expect(params.toString()).toBe("tab=schema");
  const dirty = decodeUrlState("mode=edit&pending=1&changes=1&tab=nope&pane=json&size=50");
  expect(dirty).toEqual({ filters: [], pane: "json", limit: 50 });
  expect(dirty).not.toHaveProperty("mode");
});

test("drops unknown columns and illegal ops when a catalog is passed", () => {
  const columns: ValidateColumn[] = [
    { name: "amount", sqlType: "numeric" },
    { name: "title", sqlType: "text" },
    { name: "meta", sqlType: "jsonb" },
  ];
  const params = new URLSearchParams(
    "sort=meta.asc&f=amount.contains.1&f=amount.gt.10&f=amount.gt.nope&f=missing.eq.1&f=title.contains.hi",
  );
  expect(decodeUrlState(params, { columns })).toEqual({
    filters: [
      { column: "amount", op: "gt", value: "10" },
      { column: "title", op: "contains", value: "hi" },
    ],
  });
});

test("a dotted filter column is dropped instead of thrown", () => {
  const params = encodeUrlState({
    filters: [
      { column: "a.b", op: "eq", value: "x" },
      { column: "status", op: "eq", value: "open" },
    ],
  });
  expect(decodeUrlState(params).filters).toEqual([{ column: "status", op: "eq", value: "open" }]);
});

test("a sort column may contain dots", () => {
  const state: UrlState = { filters: [], sort: { column: "a.b", dir: "asc" } };
  expect(decodeUrlState(encodeUrlState(state).toString())).toEqual(state);
});

test("drops a filter value past 1 KiB and an in list past 100", () => {
  const long = "a".repeat(1025);
  const params = new URLSearchParams();
  params.append("f", `title.eq.${long}`);
  params.append("f", `tag.in.${Array.from({ length: 101 }, () => "a").join(",")}`);
  params.append("f", "title.eq.ok");
  expect(decodeUrlState(params).filters).toEqual([{ column: "title", op: "eq", value: "ok" }]);
});

test("drops filters past the cap of 10", () => {
  const params = new URLSearchParams();
  params.append("f", "nope");
  for (let i = 0; i < 11; i += 1) params.append("f", `c${i}.eq.${i}`);
  const filters = decodeUrlState(params).filters;
  expect(filters).toHaveLength(10);
  expect(filters[0]).toEqual({ column: "c0", op: "eq", value: "0" });
  expect(filters[9]).toEqual({ column: "c9", op: "eq", value: "9" });
});

test("numbers in the URL come back as strings", () => {
  const params = encodeUrlState({ filters: [{ column: "amount", op: "lte", value: 99 }] });
  expect(decodeUrlState(params).filters).toEqual([{ column: "amount", op: "lte", value: "99" }]);
});
