/**
 * Pure helpers for the read UI. No React, so the core entry stays untouched
 * and these can be checked without a document.
 */

import type { Cell, ColumnInfo, Filter, Sort, TableInfo, VKind } from "../core";
import { canonicalNumeric, checkFilter } from "../core";

/** The client stops and asks for a narrower query. Matches the v1 plan. */
export const MAX_LOADED_ROWS = 5000;

/**
 * Stop once `limit` rows are loaded. Exactly `limit` rows with no further
 * cursor is the whole result, so the capped notice stays off.
 */
export function limitLoadedRows<T>(
  rows: readonly T[],
  nextCursor: string | null,
  limit = MAX_LOADED_ROWS,
): { rows: T[]; nextCursor: string | null; capped: boolean } {
  if (rows.length > limit) return { rows: rows.slice(0, limit), nextCursor: null, capped: true };
  if (rows.length === limit && nextCursor !== null) return { rows: rows.slice(), nextCursor: null, capped: true };
  return { rows: rows as T[], nextCursor, capped: false };
}

/** Page arrays in the JSON tree render this many nodes, then a continuation. */
export const JSON_PAGE = 200;

export const DEFINE_TABLE_EXAMPLE = `defineTable("tasks", {\n  title: v.string()\n})`;

/**
 * Only `id` (with or without a tenant scope) is index-backed.
 * Any other sort, or a `contains` filter, reads the whole table.
 */
export function scansWholeTable(sort: Sort | undefined, filters: readonly Filter[]): boolean {
  if ((sort?.column ?? "id") !== "id") return true;
  return filters.some((filter) => filter.op === "contains");
}

export function shouldLoadMore(metrics: { scrollHeight: number; scrollTop: number; clientHeight: number }): boolean {
  if (metrics.clientHeight <= 0) return false;
  // A viewport with no reported scroll height has not overflowed yet
  // (happy-dom, and the first layout pass). Another keyset page still fits.
  if (metrics.scrollHeight <= 0) return true;
  const remaining = metrics.scrollHeight - metrics.scrollTop - metrics.clientHeight;
  return remaining <= metrics.clientHeight * 2;
}

export type TableGroupId = "schema" | "undeclared" | "system";

/**
 * Groups for the rail. Hidden tables are omitted.
 * `members` (or the caller's protected list) is System even while writes
 * are off, when the capability reason is the engine rather than "protected".
 */
export function tableGroup(table: TableInfo, protectedNames: ReadonlySet<string>): TableGroupId | null {
  if (table.access === "hidden") return null;
  if (protectedNames.has(table.name) || table.access === "read_only" || table.access === "redacted") return "system";
  if (!table.declared) return "undeclared";
  return "schema";
}

export function stateFiltersForTable(filters: readonly Filter[], sort: Sort | undefined, table: TableInfo): { filters: Filter[]; sort?: Sort } {
  const nextFilters: Filter[] = [];
  for (const filter of filters) {
    const column = table.columns.find((item) => item.name === filter.column);
    if (!column) continue;
    const checked = checkFilter(filter, column);
    if (checked.ok) nextFilters.push(checked.filter);
  }
  if (!sort) return { filters: nextFilters };
  const column = table.columns.find((item) => item.name === sort.column);
  if (!column || !column.sortable) return { filters: nextFilters };
  return { filters: nextFilters, sort };
}

export function defaultColumnWidth(column: { name: string; sqlType?: string; kind?: VKind }): number {
  if (column.name === "id") return 220;
  if (column.sqlType === "boolean" || column.kind === "boolean") return 90;
  if (column.sqlType === "numeric" || column.kind === "number" || column.kind === "int64") return 130;
  if (column.sqlType === "jsonb" || column.kind === "object" || column.kind === "array" || column.kind === "record") return 280;
  return 240;
}

export function jsonToCell(value: unknown): Cell {
  if (value === null || value === undefined) return null;
  if (typeof value === "string" || typeof value === "boolean") return value;
  if (typeof value === "number") {
    const text = canonicalNumeric(value);
    return text === null ? { t: "json", v: value } : { t: "num", v: text };
  }
  return { t: "json", v: value };
}

export function isMaskedCell(cell: Cell): cell is { t: "masked"; kind: "secret" | "email"; preview?: string } {
  return cell !== null && typeof cell === "object" && "t" in cell && cell.t === "masked";
}

/** Best-effort `defineTable` the schema tab can copy. The browser does not write it. */
export function defineTableSnippet(table: TableInfo): string {
  const lines = table.columns
    .filter((column) => !column.system)
    .map((column) => `  ${fieldKey(column.name)}: ${validator(column)}`);
  const body = lines.length > 0 ? `\n${lines.join(",\n")}\n` : "";
  const options = table.strict === true ? ", { strict: true }" : "";
  return `defineTable(${JSON.stringify(table.name)}, {${body}}${options})`;
}

function validator(column: ColumnInfo): string {
  let base: string;
  switch (column.kind) {
    case "string":
      base = "v.string()";
      break;
    case "id":
      base = `v.id(${JSON.stringify(column.refTable ?? "")})`;
      break;
    case "number":
      base = "v.number()";
      break;
    case "int64":
      base = "v.int64()";
      break;
    case "boolean":
      base = "v.boolean()";
      break;
    case "array":
      base = "v.array(v.any())";
      break;
    case "object":
      base = "v.object({})";
      break;
    case "record":
      base = "v.record(v.string(), v.any())";
      break;
    case "null":
      base = "v.null()";
      break;
    default:
      base = "v.any()";
  }
  return column.optional ? `v.optional(${base})` : base;
}

function fieldKey(name: string): string {
  return /^[A-Za-z_][A-Za-z0-9_]*$/.test(name) ? name : JSON.stringify(name);
}
