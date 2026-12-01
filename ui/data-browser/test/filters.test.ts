import { expect, test } from "bun:test";
import { MAX_CURSOR_BYTES, MAX_IN_LIST, MAX_VALUE_BYTES } from "../src/core/index";
import {
  catalogEstimateApplies,
  checkCountRequest,
  checkFilter,
  checkFilters,
  checkRowsRequest,
  isNumericLiteral,
  makeFilter,
  type ValidateColumn,
} from "../src/core/filters";

const columns: ValidateColumn[] = [
  { name: "id", sqlType: "text" },
  { name: "tenantId", sqlType: "text" },
  { name: "title", sqlType: "text" },
  { name: "status", sqlType: "text" },
  { name: "tag", sqlType: "text" },
  { name: "deletedAt", sqlType: "text" },
  { name: "amount", sqlType: "numeric" },
  { name: "open", sqlType: "boolean" },
  { name: "meta", sqlType: "jsonb" },
];

test("numeric literal matches the Rust scan", () => {
  for (const ok of ["0", "10", "-1", "01", "1.5", "-0.0", "1e+2", "1E-2", "9007199254740993"]) {
    expect(isNumericLiteral(ok)).toBe(true);
  }
  for (const bad of ["", "-", "+", "+1", "1.", ".1", "1.2.3", "1e", "1e+", " 1", "1 ", "nope", "1e2.0"]) {
    expect(isNumericLiteral(bad)).toBe(false);
  }
});

test("checkFilter mirrors engine limits and normalizes numbers", () => {
  const amount = columns.find((column) => column.name === "amount");
  expect(amount).toBeDefined();
  if (!amount) return;

  expect(checkFilter(makeFilter("amount", "lte", 99), amount)).toEqual({
    ok: true,
    filter: { column: "amount", op: "lte", value: "99" },
  });
  expect(checkFilter(makeFilter("amount", "eq", "9007199254740993"), amount).ok).toBe(true);
  expect(checkFilter(makeFilter("amount", "eq", "nope"), amount)).toEqual({ ok: false, code: "invalid_request" });
  expect(checkFilter(makeFilter("amount", "eq", "a".repeat(MAX_VALUE_BYTES + 1)), amount)).toEqual({
    ok: false,
    code: "value_too_long",
  });
  expect(checkFilter(makeFilter("amount", "eq", "9".repeat(MAX_VALUE_BYTES)), amount).ok).toBe(true);
  expect(checkFilter(makeFilter("amount", "contains", "1"), amount)).toEqual({ ok: false, code: "operator_not_allowed" });

  const title = columns.find((column) => column.name === "title");
  expect(title).toBeDefined();
  if (!title) return;
  expect(checkFilter(makeFilter("title", "contains", "100%_ok"), title)).toEqual({
    ok: true,
    filter: { column: "title", op: "contains", value: "100%_ok" },
  });
  expect(checkFilter(makeFilter("title", "eq", "á".repeat(512)), title).ok).toBe(true);
  expect(checkFilter(makeFilter("title", "eq", "á".repeat(513)), title)).toEqual({ ok: false, code: "value_too_long" });
  expect(checkFilter(makeFilter("title", "eq", 1), title)).toEqual({ ok: false, code: "invalid_request" });
  expect(checkFilter(makeFilter("title", "eq", "a\0b"), title)).toEqual({ ok: false, code: "invalid_request" });

  const open = columns.find((column) => column.name === "open");
  expect(open).toBeDefined();
  if (!open) return;
  expect(checkFilter(makeFilter("open", "is_true"), open).ok).toBe(true);
  expect(checkFilter({ column: "open", op: "is_true", value: "x" }, open)).toEqual({ ok: false, code: "invalid_request" });
  expect(checkFilter(makeFilter("open", "eq", "true"), open)).toEqual({ ok: false, code: "operator_not_allowed" });

  const tags = Array.from({ length: MAX_IN_LIST }, (_, i) => String(i));
  expect(checkFilter(makeFilter("tag", "in", tags), columns.find((column) => column.name === "tag")!).ok).toBe(true);
  expect(checkFilter(makeFilter("tag", "in", [...tags, "x"]), columns.find((column) => column.name === "tag")!)).toEqual({
    ok: false,
    code: "value_too_long",
  });
  expect(checkFilter(makeFilter("tag", "in", []), columns.find((column) => column.name === "tag")!)).toEqual({
    ok: false,
    code: "invalid_request",
  });
  expect(checkFilter(makeFilter("amount", "in", ["10", 11]), amount)).toEqual({
    ok: true,
    filter: { column: "amount", op: "in", value: ["10", "11"] },
  });
});

test("ten filters pass and the eleventh is too_many_filters, before a bad column", () => {
  const filters = Array.from({ length: 10 }, () => makeFilter("status", "eq", "open"));
  expect(checkFilters(filters, columns).ok).toBe(true);
  expect(checkFilters([...filters, makeFilter("missing", "eq", "x")], columns)).toEqual({
    ok: false,
    code: "too_many_filters",
  });
  expect(checkFilters([makeFilter("missing", "eq", "x")], columns)).toEqual({ ok: false, code: "unknown_column" });
});

test("tenantId does not count toward the filter cap and blocks a catalog estimate", () => {
  const filters = Array.from({ length: 10 }, () => makeFilter("status", "eq", "open"));
  expect(checkFilters(filters, columns, "acme").ok).toBe(true);
  expect(checkFilters([], columns, "a".repeat(MAX_VALUE_BYTES + 1))).toEqual({ ok: false, code: "value_too_long" });
  expect(catalogEstimateApplies([], undefined)).toBe(true);
  expect(catalogEstimateApplies([], "")).toBe(false);
  expect(catalogEstimateApplies([makeFilter("status", "eq", "open")], undefined)).toBe(false);
});

test("rows checks follow the engine order", () => {
  const many = Array.from({ length: 11 }, () => makeFilter("status", "eq", "open"));
  expect(checkRowsRequest({ filters: many, limit: 75 }, columns)).toEqual({ ok: false, code: "invalid_request" });
  expect(checkRowsRequest({ filters: many, sort: { column: "missing", dir: "asc" } }, columns)).toEqual({
    ok: false,
    code: "too_many_filters",
  });
  expect(checkRowsRequest({ sort: { column: "meta", dir: "asc" } }, columns)).toEqual({ ok: false, code: "invalid_request" });
  expect(checkRowsRequest({ sort: { column: "nope", dir: "asc" } }, columns)).toEqual({ ok: false, code: "unknown_column" });
  expect(checkRowsRequest({ columns: [] }, columns)).toEqual({ ok: false, code: "invalid_request" });
  expect(checkRowsRequest({ columns: ["title", "title"] }, columns)).toEqual({ ok: false, code: "invalid_request" });
  expect(checkRowsRequest({ columns: ["secret"] }, columns)).toEqual({ ok: false, code: "unknown_column" });
  expect(checkRowsRequest({ cursor: "!!!" }, columns).code).toBe("cursor_invalid");
  expect(checkRowsRequest({ cursor: "!!!", limit: 75 }, columns)).toEqual({ ok: false, code: "cursor_invalid" });
  expect(checkRowsRequest({ cursor: "\0" }, columns)).toEqual({ ok: false, code: "invalid_request" });
  expect(checkRowsRequest({ cursor: "a".repeat(MAX_CURSOR_BYTES) }, columns).ok).toBe(true);
  expect(checkRowsRequest({ cursor: "a".repeat(MAX_CURSOR_BYTES + 1) }, columns)).toEqual({
    ok: false,
    code: "cursor_invalid",
  });
  expect(checkRowsRequest({}, columns.filter((column) => column.name !== "id"))).toEqual({
    ok: false,
    code: "unknown_column",
  });

  const ok = checkRowsRequest(
    {
      filters: [makeFilter("amount", "gt", "10"), makeFilter("deletedAt", "is_null")],
      sort: { column: "amount", dir: "desc" },
      tenantId: "acme",
      limit: 50,
      columns: ["id", "title"],
    },
    columns,
  );
  expect(ok.ok).toBe(true);
  if (ok.ok) {
    expect(ok.request.limit).toBe(50);
    expect(ok.request.filters[0]).toEqual({ column: "amount", op: "gt", value: "10" });
    expect(ok.request.filters[1]).toEqual({ column: "deletedAt", op: "is_null" });
  }
});

test("count mode is estimate or exact", () => {
  expect(checkCountRequest({ mode: "exact", filters: [makeFilter("status", "eq", "open")] }, columns).ok).toBe(true);
  expect(checkCountRequest({ mode: "later" }, columns)).toEqual({ ok: false, code: "invalid_request" });
});
