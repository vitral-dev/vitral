/**
 * URL state for the data browser.
 *
 *   ?table=deals&tenant=acme&sort=amount.desc&f=status.eq.open&f=amount.gt.10&size=50&row=s01&tab=schema&pane=json
 *
 * The state object uses `tenantId`, `rowId`, and `limit`. The query uses
 * `tenant`, `row`, and `size`, which is the shape in the plan. `size` is the
 * page size. `table` is included so a caller that keeps the table in the
 * query can round-trip it; the console route also puts the table in the path
 * and can omit it here.
 *
 * `tab` is `data`, `schema`, or `activity`. `pane` is `fields` or `json`.
 * The defaults (`data`, `fields`, sort `id` ascending, page size 100) are
 * omitted on write.
 *
 * Mode (view or edit) is not URL state. Pending edits are not either. A
 * shared link always opens in view. This codec never writes `mode` or a
 * change list, and it drops them if a link already has them.
 *
 * The cursor is not stored. Invalid params are dropped, never thrown.
 * Repeated `f` is AND, in order. An `in` list joins items with `,` and
 * escapes `\` and `,` as `\\` and `\,`.
 *
 * A filter column name cannot contain `.` (the separator). Vitral field
 * names do not. Sort uses the last segment as `asc` or `desc`, so a sort
 * column may contain dots.
 *
 * Unknown columns are dropped when `columns` is passed, so the screen can
 * toast. Without a catalog, only a broken token or a value past the engine
 * limits is dropped.
 */

import {
  DEFAULT_PAGE_SIZE,
  FILTER_OPS,
  MAX_FILTERS,
  MAX_IN_LIST,
  MAX_VALUE_BYTES,
  type Filter,
  type FilterOp,
  type PageSize,
  type Sort,
  isFilterOp,
  isPageSize,
  utf8Bytes,
} from "./contract";
import { canonicalNumeric, checkFilter, isSortable, opNeedsValue, type ValidateColumn } from "./filters";

export const BROWSER_TABS = ["data", "schema", "activity"] as const;
export type BrowserTab = (typeof BROWSER_TABS)[number];

export const INSPECTOR_PANES = ["fields", "json"] as const;
export type InspectorPane = (typeof INSPECTOR_PANES)[number];

export const DEFAULT_TAB: BrowserTab = "data";
export const DEFAULT_PANE: InspectorPane = "fields";

/**
 * Keys this codec writes. `mode` and pending changes are not in the list.
 */
export const URL_STATE_KEYS = ["table", "sort", "f", "tenant", "row", "size", "tab", "pane"] as const;

export interface UrlState {
  table?: string;
  sort?: Sort;
  filters: Filter[];
  tenantId?: string;
  rowId?: string;
  limit?: PageSize;
  tab?: BrowserTab;
  pane?: InspectorPane;
}

export interface UrlDecodeOptions {
  columns?: readonly ValidateColumn[];
}

const OPS_BY_LENGTH: readonly FilterOp[] = [...FILTER_OPS].sort((a, b) => b.length - a.length);

export function encodeUrlState(state: UrlState): URLSearchParams {
  const params = new URLSearchParams();
  const table = cleanName(state.table);
  if (table) params.set("table", table);
  const tenant = cleanName(state.tenantId);
  if (tenant) params.set("tenant", tenant);
  if (
    state.sort &&
    (state.sort.column !== "id" || state.sort.dir !== "asc") &&
    (state.sort.dir === "asc" || state.sort.dir === "desc") &&
    cleanName(state.sort.column)
  ) {
    params.set("sort", `${state.sort.column}.${state.sort.dir}`);
  }
  for (const filter of state.filters ?? []) {
    const token = encodeFilter(filter);
    if (token) params.append("f", token);
  }
  if (state.limit !== undefined && state.limit !== DEFAULT_PAGE_SIZE && isPageSize(state.limit)) {
    params.set("size", String(state.limit));
  }
  const row = cleanName(state.rowId);
  if (row) params.set("row", row);
  if (state.tab && state.tab !== DEFAULT_TAB && isBrowserTab(state.tab)) params.set("tab", state.tab);
  if (state.pane && state.pane !== DEFAULT_PANE && isInspectorPane(state.pane)) params.set("pane", state.pane);
  return params;
}

export function decodeUrlState(input: URLSearchParams | string, options?: UrlDecodeOptions): UrlState {
  let params: URLSearchParams;
  try {
    if (typeof input === "string") {
      const text = input.startsWith("?") ? input.slice(1) : input;
      params = new URLSearchParams(text);
    } else {
      params = input;
    }
  } catch {
    return { filters: [] };
  }
  const state: UrlState = { filters: [] };
  const table = firstOk(params.getAll("table"), cleanName);
  if (table) state.table = table;
  const tenant = firstOk(params.getAll("tenant"), cleanName);
  if (tenant) state.tenantId = tenant;
  const sort = firstOk(params.getAll("sort"), (token) => parseSortToken(token, options));
  if (sort) state.sort = sort;
  for (const token of params.getAll("f")) {
    // A pasted link with more than 10 filters drops the extras. It does not error.
    if (state.filters.length >= MAX_FILTERS) break;
    const filter = parseFilterToken(token, options);
    if (filter) state.filters.push(filter);
  }
  const limit = firstOk(params.getAll("size"), parseSize);
  if (limit) state.limit = limit;
  const row = firstOk(params.getAll("row"), cleanName);
  if (row) state.rowId = row;
  const tab = firstOk(params.getAll("tab"), parseTab);
  if (tab) state.tab = tab;
  const pane = firstOk(params.getAll("pane"), parsePane);
  if (pane) state.pane = pane;
  return state;
}

function encodeFilter(filter: Filter): string | null {
  if (!isFilterOp(filter.op)) return null;
  if (!cleanName(filter.column) || filter.column.includes(".")) return null;
  if (!opNeedsValue(filter.op)) {
    if (filter.value !== undefined && filter.value !== null) return null;
    return `${filter.column}.${filter.op}`;
  }
  if (filter.op === "in") {
    if (!Array.isArray(filter.value) || filter.value.length === 0 || filter.value.length > MAX_IN_LIST) return null;
    const items: string[] = [];
    for (const item of filter.value) {
      if (typeof item === "boolean") return null;
      const text = scalarText(item);
      if (text === null || utf8Bytes(text) > MAX_VALUE_BYTES) return null;
      items.push(escapeInItem(text));
    }
    return `${filter.column}.in.${items.join(",")}`;
  }
  if (typeof filter.value !== "string" && typeof filter.value !== "number") return null;
  const text = scalarText(filter.value);
  if (text === null || utf8Bytes(text) > MAX_VALUE_BYTES) return null;
  return `${filter.column}.${filter.op}.${text}`;
}

function parseFilterToken(token: string, options: UrlDecodeOptions | undefined): Filter | null {
  const dot = token.indexOf(".");
  if (dot <= 0) return null;
  const column = token.slice(0, dot);
  if (!cleanName(column) || column.includes(".")) return null;
  const rest = token.slice(dot + 1);
  const op = matchOp(rest);
  if (!op) return null;
  const after = rest.slice(op.length);
  let filter: Filter;
  if (!opNeedsValue(op)) {
    if (after !== "") return null;
    filter = { column, op };
  } else if (!after.startsWith(".")) {
    return null;
  } else if (op === "in") {
    const items = splitIn(after.slice(1));
    if (!items || items.length === 0 || items.length > MAX_IN_LIST) return null;
    if (items.some((item) => utf8Bytes(item) > MAX_VALUE_BYTES)) return null;
    filter = { column, op, value: items };
  } else {
    const value = after.slice(1);
    if (value.includes("\0") || utf8Bytes(value) > MAX_VALUE_BYTES) return null;
    filter = { column, op, value };
  }
  if (!options?.columns) return filter;
  const known = options.columns.find((item) => item.name === column);
  if (!known) return null;
  const checked = checkFilter(filter, known);
  return checked.ok ? checked.filter : null;
}

function parseSortToken(token: string, options: UrlDecodeOptions | undefined): Sort | null {
  const dot = token.lastIndexOf(".");
  if (dot <= 0) return null;
  const column = token.slice(0, dot);
  const dir = token.slice(dot + 1);
  if ((dir !== "asc" && dir !== "desc") || !cleanName(column)) return null;
  if (options?.columns) {
    const known = options.columns.find((item) => item.name === column);
    if (!known) return null;
    const sortable = known.sortable ?? isSortable(known.sqlType);
    if (!sortable || !isSortable(known.sqlType)) return null;
  }
  return { column, dir };
}

function matchOp(rest: string): FilterOp | null {
  for (const op of OPS_BY_LENGTH) {
    if (rest === op || rest.startsWith(`${op}.`)) return op;
  }
  return null;
}

function splitIn(raw: string): string[] | null {
  const items: string[] = [];
  let current = "";
  for (let i = 0; i < raw.length; i += 1) {
    const ch = raw[i] ?? "";
    if (ch === "\\") {
      const next = raw[i + 1];
      if (next === "\\" || next === ",") {
        current += next;
        i += 1;
        continue;
      }
      current += ch;
      continue;
    }
    if (ch === "\0") return null;
    if (ch === ",") {
      items.push(current);
      current = "";
      continue;
    }
    current += ch;
  }
  items.push(current);
  return items;
}

function escapeInItem(text: string): string {
  return text.replace(/\\/g, "\\\\").replace(/,/g, "\\,");
}

function scalarText(value: string | number): string | null {
  if (typeof value === "number") return canonicalNumeric(value);
  if (value.includes("\0")) return null;
  return value;
}

function cleanName(value: string | undefined): string | null {
  if (!value || value.includes("\0")) return null;
  if (utf8Bytes(value) > MAX_VALUE_BYTES) return null;
  return value;
}

function parseSize(token: string): PageSize | null {
  if (!/^(50|100|250|500)$/.test(token)) return null;
  const value = Number(token);
  return isPageSize(value) ? value : null;
}

export function isBrowserTab(value: unknown): value is BrowserTab {
  return value === "data" || value === "schema" || value === "activity";
}

export function isInspectorPane(value: unknown): value is InspectorPane {
  return value === "fields" || value === "json";
}

function parseTab(token: string): BrowserTab | null {
  return isBrowserTab(token) ? token : null;
}

function parsePane(token: string): InspectorPane | null {
  return isInspectorPane(token) ? token : null;
}

function firstOk<T>(values: readonly string[], parse: (value: string) => T | null): T | null {
  for (const value of values) {
    const parsed = parse(value);
    if (parsed !== null) return parsed;
  }
  return null;
}
