/**
 * Filter ops and the checks the engine applies before it binds a value.
 *
 * The op table is `filter_ops` in `src/databrowse.rs`. A test parses that
 * function so this file cannot drift from it.
 *
 * Do not escape `\`, `%`, or `_` here. The engine does that when it binds
 * `contains` and `starts_with`. An already escaped value would match the
 * backslashes literally.
 *
 * Send an int64 as a decimal string. A JSON number above
 * `Number.MAX_SAFE_INTEGER` has already lost digits.
 *
 * `tenantId` is an extra predicate. It does not count toward the 10 filters.
 */

import {
  MAX_CURSOR_BYTES,
  MAX_FILTERS,
  MAX_IN_LIST,
  MAX_VALUE_BYTES,
  DEFAULT_PAGE_SIZE,
  type ErrorCode,
  type Filter,
  type FilterOp,
  type FilterValue,
  type PageSize,
  type RowsRequest,
  type Sort,
  type SqlType,
  type CountRequest,
  isPageSize,
  utf8Bytes,
} from "./contract";

/** Same order as the arrays in `filter_ops`. */
export const FILTER_OPS_BY_TYPE: { [K in SqlType]: readonly FilterOp[] } = {
  text: ["eq", "neq", "gt", "gte", "lt", "lte", "in", "contains", "starts_with", "is_null", "not_null"],
  numeric: ["eq", "neq", "gt", "gte", "lt", "lte", "in", "is_null", "not_null"],
  boolean: ["is_true", "is_false", "is_null", "not_null"],
  jsonb: ["is_null", "not_null"],
};

export function opsFor(sqlType: SqlType): readonly FilterOp[] {
  return FILTER_OPS_BY_TYPE[sqlType];
}

export function opAllowed(sqlType: SqlType, op: FilterOp): boolean {
  return (opsFor(sqlType) as readonly string[]).includes(op);
}

const NULLARY: ReadonlySet<FilterOp> = new Set(["is_null", "not_null", "is_true", "is_false"]);

export function opNeedsValue(op: FilterOp): boolean {
  return !NULLARY.has(op);
}

/** `jsonb` is not sortable. Text, numeric, and boolean are. */
export function isSortable(sqlType: SqlType): boolean {
  return sqlType !== "jsonb";
}

export interface NumericParts {
  sign: "" | "-";
  digits: string;
  fraction?: string;
  /** Stored form, including the `e` or `E` and its sign. */
  exponent?: string;
}

/**
 * `^-?\d+(\.\d+)?([eE][-+]?\d+)?$`, the same scan as `is_numeric_literal`
 * in `src/databrowse.rs` (ASCII digits only).
 */
export function splitNumericLiteral(text: string): NumericParts | null {
  if (text.length === 0) return null;
  let i = 0;
  const sign: "" | "-" = text[0] === "-" ? "-" : "";
  if (sign === "-") {
    i = 1;
    if (i >= text.length) return null;
  }
  if (!isAsciiDigit(text.charCodeAt(i))) return null;
  const digitsStart = i;
  while (i < text.length && isAsciiDigit(text.charCodeAt(i))) i += 1;
  const digits = text.slice(digitsStart, i);
  let fraction: string | undefined;
  if (i < text.length && text[i] === ".") {
    i += 1;
    if (i >= text.length || !isAsciiDigit(text.charCodeAt(i))) return null;
    const fractionStart = i;
    while (i < text.length && isAsciiDigit(text.charCodeAt(i))) i += 1;
    fraction = text.slice(fractionStart, i);
  }
  let exponent: string | undefined;
  if (i < text.length && (text[i] === "e" || text[i] === "E")) {
    const exponentStart = i;
    i += 1;
    if (i < text.length && (text[i] === "+" || text[i] === "-")) i += 1;
    if (i >= text.length || !isAsciiDigit(text.charCodeAt(i))) return null;
    while (i < text.length && isAsciiDigit(text.charCodeAt(i))) i += 1;
    exponent = text.slice(exponentStart);
  }
  if (i !== text.length) return null;
  const parts: NumericParts = { sign, digits };
  if (fraction !== undefined) parts.fraction = fraction;
  if (exponent !== undefined) parts.exponent = exponent;
  return parts;
}

export function isNumericLiteral(text: string): boolean {
  return splitNumericLiteral(text) !== null;
}

function isAsciiDigit(code: number): boolean {
  return code >= 48 && code <= 57;
}

/**
 * Decimal string for a JSON number, matching the engine: a safe integer is
 * its digits, anything else is the JSON number text (`1e+21`). `-0` is `0`.
 */
export function canonicalNumeric(value: number): string | null {
  if (!Number.isFinite(value)) return null;
  let text: string;
  if (Object.is(value, -0)) text = "0";
  else if (Number.isSafeInteger(value)) text = String(value);
  else text = JSON.stringify(value);
  return isNumericLiteral(text) ? text : null;
}

export interface ValidateColumn {
  name: string;
  sqlType: SqlType;
  /** Defaults to `isSortable(sqlType)`. The engine rejects a column marked not sortable. */
  sortable?: boolean;
}

export type FilterCheck = { ok: true; filter: Filter } | { ok: false; code: ErrorCode };

export type RowsCheck = { ok: true; request: RowsRequest } | { ok: false; code: ErrorCode };

export type CountCheck = { ok: true; request: CountRequest } | { ok: false; code: ErrorCode };

export interface RowsDraft {
  filters?: readonly Filter[];
  sort?: Sort;
  tenantId?: string;
  limit?: number;
  cursor?: string;
  columns?: readonly string[];
}

export interface CountDraft {
  filters?: readonly Filter[];
  tenantId?: string;
  mode: string;
}

/** No catalog estimate once any filter or `tenantId` is set. An empty string still counts. */
export function catalogEstimateApplies(filters: readonly Filter[], tenantId: string | undefined): boolean {
  return filters.length === 0 && tenantId === undefined;
}

export function makeFilter(column: string, op: FilterOp, value?: FilterValue): Filter {
  if (!opNeedsValue(op) || value === undefined) return { column, op };
  return { column, op, value };
}

/**
 * Coerce numeric JSON numbers to decimal strings and drop the value on a
 * nullary op. Does not validate. `checkFilter` returns the normalized filter.
 */
export function normalizeFilter(filter: Filter, sqlType: SqlType): Filter {
  if (!opNeedsValue(filter.op)) return { column: filter.column, op: filter.op };
  if (sqlType === "numeric" && filter.op === "in" && Array.isArray(filter.value)) {
    const items = filter.value.map((item) => {
      if (typeof item !== "number") return item;
      return canonicalNumeric(item) ?? item;
    });
    return { column: filter.column, op: filter.op, value: items };
  }
  if (sqlType === "numeric" && typeof filter.value === "number") {
    const text = canonicalNumeric(filter.value);
    if (text === null) return { column: filter.column, op: filter.op, value: filter.value };
    return { column: filter.column, op: filter.op, value: text };
  }
  return filter.value === undefined
    ? { column: filter.column, op: filter.op }
    : { column: filter.column, op: filter.op, value: filter.value };
}

export function checkFilter(filter: Filter, column: ValidateColumn): FilterCheck {
  if (filter.column !== column.name) return fail("unknown_column");
  if (hasNul(filter.column)) return fail("invalid_request");
  if (!opAllowed(column.sqlType, filter.op)) return fail("operator_not_allowed");
  const value = filter.value === null ? undefined : filter.value;
  if (!opNeedsValue(filter.op)) {
    if (value !== undefined) return fail("invalid_request");
    return { ok: true, filter: { column: filter.column, op: filter.op } };
  }
  if (value === undefined) return fail("invalid_request");
  if (valueHasNul(value)) return fail("invalid_request");
  if (filter.op === "in") return checkIn(filter.column, column.sqlType, value);
  if (column.sqlType === "text") {
    if (typeof value !== "string") return fail("invalid_request");
    if (utf8Bytes(value) > MAX_VALUE_BYTES) return fail("value_too_long");
    return { ok: true, filter: { column: filter.column, op: filter.op, value } };
  }
  if (column.sqlType === "numeric") {
    const text = numericText(value);
    if (!text.ok) return text;
    return { ok: true, filter: { column: filter.column, op: filter.op, value: text.text } };
  }
  return fail("operator_not_allowed");
}

export function checkFilters(
  filters: readonly Filter[],
  columns: readonly ValidateColumn[],
  tenantId?: string,
): { ok: true; filters: Filter[] } | { ok: false; code: ErrorCode } {
  if (filters.length > MAX_FILTERS) return fail("too_many_filters");
  const tenant = checkTenant(tenantId);
  if (tenant) return tenant;
  const normalized: Filter[] = [];
  for (const filter of filters) {
    if (hasNul(filter.column)) return fail("invalid_request");
    const column = columns.find((item) => item.name === filter.column);
    if (!column) return fail("unknown_column");
    const checked = checkFilter(filter, column);
    if (!checked.ok) return checked;
    normalized.push(checked.filter);
  }
  return { ok: true, filters: normalized };
}

export function checkRowsRequest(draft: RowsDraft, columns: readonly ValidateColumn[]): RowsCheck {
  if (draftHasNul(draft)) return fail("invalid_request");
  if (draft.cursor !== undefined && !cursorShapeOk(draft.cursor)) return fail("cursor_invalid");
  const limit = draft.limit === undefined ? DEFAULT_PAGE_SIZE : draft.limit;
  if (!isPageSize(limit)) return fail("invalid_request");
  const filters = draft.filters ?? [];
  if (filters.length > MAX_FILTERS) return fail("too_many_filters");
  if (draft.sort) {
    const column = columns.find((item) => item.name === draft.sort?.column);
    if (!column) return fail("unknown_column");
    const sortable = column.sortable ?? isSortable(column.sqlType);
    if (!sortable || !isSortable(column.sqlType)) return fail("invalid_request");
  }
  if (draft.columns) {
    if (draft.columns.length === 0) return fail("invalid_request");
    const seen = new Set<string>();
    for (const name of draft.columns) {
      if (!columns.some((column) => column.name === name)) return fail("unknown_column");
      if (seen.has(name)) return fail("invalid_request");
      seen.add(name);
    }
  }
  if (!columns.some((column) => column.name === "id")) return fail("unknown_column");
  const checked = checkFilters(filters, columns, draft.tenantId);
  if (!checked.ok) return checked;
  const request: RowsRequest = { filters: checked.filters, limit };
  if (draft.sort) request.sort = { column: draft.sort.column, dir: draft.sort.dir };
  if (draft.tenantId !== undefined) request.tenantId = draft.tenantId;
  if (draft.cursor !== undefined) request.cursor = draft.cursor;
  if (draft.columns) request.columns = draft.columns.slice();
  return { ok: true, request };
}

export function checkCountRequest(draft: CountDraft, columns: readonly ValidateColumn[]): CountCheck {
  if (draft.mode !== "estimate" && draft.mode !== "exact") return fail("invalid_request");
  const filters = draft.filters ?? [];
  if (filters.some((filter) => hasNul(filter.column) || (filter.value !== undefined && valueHasNul(filter.value)))) {
    return fail("invalid_request");
  }
  if (draft.tenantId !== undefined && hasNul(draft.tenantId)) return fail("invalid_request");
  const checked = checkFilters(filters, columns, draft.tenantId);
  if (!checked.ok) return checked;
  const request: CountRequest = { filters: checked.filters, mode: draft.mode };
  if (draft.tenantId !== undefined) request.tenantId = draft.tenantId;
  return { ok: true, request };
}

function checkTenant(tenantId: string | undefined): { ok: false; code: ErrorCode } | null {
  if (tenantId === undefined) return null;
  if (hasNul(tenantId)) return fail("invalid_request");
  if (utf8Bytes(tenantId) > MAX_VALUE_BYTES) return fail("value_too_long");
  return null;
}

function checkIn(column: string, sqlType: SqlType, value: FilterValue): FilterCheck {
  if (!Array.isArray(value)) return fail("invalid_request");
  if (value.length === 0) return fail("invalid_request");
  if (value.length > MAX_IN_LIST) return fail("value_too_long");
  if (sqlType !== "text" && sqlType !== "numeric") return fail("operator_not_allowed");
  const items: (string | number)[] = [];
  for (const item of value) {
    if (sqlType === "text") {
      if (typeof item !== "string") return fail("invalid_request");
      if (utf8Bytes(item) > MAX_VALUE_BYTES) return fail("value_too_long");
      items.push(item);
    } else {
      const text = numericText(item);
      if (!text.ok) return text;
      items.push(text.text);
    }
  }
  return { ok: true, filter: { column, op: "in", value: items } };
}

/** Length is checked before the numeric grammar, matching `numeric_text`. */
function numericText(value: FilterValue): { ok: true; text: string } | { ok: false; code: ErrorCode } {
  let text: string;
  if (typeof value === "number") {
    const canonical = canonicalNumeric(value);
    if (canonical === null) return fail("invalid_request");
    text = canonical;
  } else if (typeof value === "string") {
    text = value;
  } else {
    return fail("invalid_request");
  }
  if (utf8Bytes(text) > MAX_VALUE_BYTES) return fail("value_too_long");
  if (!isNumericLiteral(text)) return fail("invalid_request");
  return { ok: true, text };
}

function fail(code: ErrorCode): { ok: false; code: ErrorCode } {
  return { ok: false, code };
}

function hasNul(text: string): boolean {
  return text.includes("\0");
}

function valueHasNul(value: FilterValue): boolean {
  if (typeof value === "string") return hasNul(value);
  if (typeof value === "number" || typeof value === "boolean") return false;
  return value.some((item) => typeof item === "string" && hasNul(item));
}

function draftHasNul(draft: RowsDraft): boolean {
  if (draft.tenantId !== undefined && hasNul(draft.tenantId)) return true;
  if (draft.cursor !== undefined && hasNul(draft.cursor)) return true;
  if (draft.sort && hasNul(draft.sort.column)) return true;
  if (draft.columns?.some((name) => hasNul(name))) return true;
  for (const filter of draft.filters ?? []) {
    if (hasNul(filter.column)) return true;
    if (filter.value !== undefined && valueHasNul(filter.value)) return true;
  }
  return false;
}

/** Empty, too long, or not base64url without padding. The server still re-checks the payload. */
function cursorShapeOk(cursor: string): boolean {
  if (cursor.length === 0 || utf8Bytes(cursor) > MAX_CURSOR_BYTES) return false;
  return /^[A-Za-z0-9_-]+$/.test(cursor);
}
