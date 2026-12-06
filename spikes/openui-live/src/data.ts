// Turning what a query returned into rows, numbers and text. Everything here accepts any value and
// returns something drawable: the engine's answer is not trusted to have the shape the catalog says.
import { DEFAULT_LIMIT, type CatalogQuery, type ColumnType, type Request } from "./catalog";

export type Row = Record<string, unknown>;

const isRow = (value: unknown): value is Row => typeof value === "object" && value !== null && !Array.isArray(value);

/** The rows of the results of a query's requests, in order (see `rowsAt` in the catalog). */
export function rowsOf(query: CatalogQuery, results: readonly unknown[]): Row[] {
  const rows: Row[] = [];
  for (const result of results) {
    const lists = query.rowsAt.length === 0 ? [result] : query.rowsAt.map((key) => (isRow(result) ? result[key] : undefined));
    for (const list of lists) {
      if (Array.isArray(list)) rows.push(...list.filter(isRow));
    }
  }
  return rows;
}

/**
 * True when a request returned as many rows as its `limit` (100 when it names none): there may be
 * more, and a count or a sum over these rows is then a lower bound. `crmTasksDue` takes `limit` of
 * each of its lists, so each list is checked on its own.
 */
export function isCapped(query: CatalogQuery, requests: readonly Request[], results: readonly unknown[]): boolean {
  return requests.some((request, i) => {
    const limit = typeof request.args.limit === "number" ? request.args.limit : DEFAULT_LIMIT;
    const result = results[i];
    const lists = query.rowsAt.length === 0 ? [result] : query.rowsAt.map((key) => (isRow(result) ? result[key] : undefined));
    return lists.some((list) => Array.isArray(list) && list.filter(isRow).length >= limit);
  });
}

/** The number in a cell, or null when it is not one. */
export function numberOf(value: unknown): number | null {
  return typeof value === "number" && Number.isFinite(value) ? value : null;
}

export function sum(rows: readonly Row[], column: string): number {
  return rows.reduce((total, row) => total + (numberOf(row[column]) ?? 0), 0);
}

export interface Point {
  label: string;
  value: number;
}

/**
 * One point per distinct value of `category`: how many rows have it, or the sum of `valueColumn`.
 * In the order the values first appear, except times, which go oldest first.
 */
export function points(
  rows: readonly Row[],
  category: { name: string; type: ColumnType },
  aggregate: "count" | "sum",
  valueColumn: string | null,
): Point[] {
  const totals = new Map<string, { value: number; sort: unknown }>();
  for (const row of rows) {
    const label = category.type === "time" ? formatDay(row[category.name]) : formatCell(row[category.name], category.type);
    const entry = totals.get(label) ?? { value: 0, sort: row[category.name] };
    entry.value += aggregate === "sum" && valueColumn !== null ? (numberOf(row[valueColumn]) ?? 0) : 1;
    totals.set(label, entry);
  }
  const list = [...totals].map(([label, entry]) => ({ label, value: entry.value, sort: entry.sort }));
  if (category.type === "time") list.sort((a, b) => (numberOf(a.sort) ?? 0) - (numberOf(b.sort) ?? 0));
  return list.map(({ label, value }) => ({ label, value }));
}

const money = new Intl.NumberFormat("en-US", { minimumFractionDigits: 2, maximumFractionDigits: 2 });
const count = new Intl.NumberFormat("en-US", { maximumFractionDigits: 2 });

export function formatCents(cents: number): string {
  return money.format(cents / 100);
}

export function formatNumber(value: number): string {
  return count.format(value);
}

/** UTC, so the same row reads the same wherever the page is opened. */
function formatDay(value: unknown): string {
  const ms = numberOf(value);
  return ms === null ? "" : new Date(ms).toISOString().slice(0, 10);
}

function formatTime(value: unknown): string {
  const ms = numberOf(value);
  return ms === null ? "" : `${new Date(ms).toISOString().slice(0, 16).replace("T", " ")} UTC`;
}

/** A cell as text: empty for null, undefined and anything that is not the column's type. */
export function formatCell(value: unknown, type: ColumnType): string {
  if (value === null || value === undefined) return "";
  switch (type) {
    case "cents": {
      const cents = numberOf(value);
      return cents === null ? "" : formatCents(cents);
    }
    case "number": {
      const n = numberOf(value);
      return n === null ? "" : formatNumber(n);
    }
    case "time":
      return formatTime(value);
    case "text":
      return typeof value === "string" ? value : typeof value === "number" ? String(value) : "";
  }
}

/** A total in the unit of the column it sums. */
export function formatTotal(value: number, type: ColumnType): string {
  return type === "cents" ? formatCents(value) : formatNumber(value);
}
