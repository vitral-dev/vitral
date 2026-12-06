// What a live component needs before it can subscribe, worked out from its props: the catalog's
// answer, or why it cannot yet. Pure, so a test can ask it directly. While a screen streams in, a
// prop may be missing or half written: that is "incomplete", never an error by itself.
import { check, checkColumn, type CatalogColumn, type CatalogQuery, type Request } from "./catalog";

export type Prepared<T> = { kind: "incomplete" } | { kind: "error"; message: string } | { kind: "ready"; value: T };

const incomplete = { kind: "incomplete" } as const;
const failed = (message: string): Prepared<never> => ({ kind: "error", message });

interface Source {
  query: CatalogQuery;
  requests: Request[];
}

function source(query: unknown, args: unknown): Prepared<Source> {
  if (query === undefined) return incomplete;
  const checked = check(query, args);
  return checked.ok ? { kind: "ready", value: { query: checked.query, requests: checked.requests } } : failed(checked.error);
}

function column(from: Source, name: unknown): Prepared<CatalogColumn> {
  if (name === undefined) return incomplete;
  const found = checkColumn(from.query, name);
  return found.ok ? { kind: "ready", value: found.column } : failed(found.error);
}

/** A sum needs a column with numbers in it. */
function summable(found: CatalogColumn): string | null {
  return found.type === "number" || found.type === "cents" ? null : `"${found.name}" is ${found.type}, not a number: it cannot be summed.`;
}

export interface PreparedTable extends Source {
  columns: CatalogColumn[];
}

export function prepareTable(props: { query?: string; args?: unknown; columns?: (string | undefined)[] }): Prepared<PreparedTable> {
  const from = source(props.query, props.args);
  if (from.kind !== "ready") return from;
  const names = props.columns;
  if (names === undefined || names.some((name) => name === undefined)) return incomplete;
  if (names.length === 0) return failed("It needs at least one column.");
  const columns: CatalogColumn[] = [];
  for (const name of names) {
    const found = column(from.value, name);
    if (found.kind !== "ready") return found;
    columns.push(found.value);
  }
  return { kind: "ready", value: { ...from.value, columns } };
}

export interface PreparedStat extends Source {
  aggregate: "count" | "sum";
  column: CatalogColumn | null;
}

export function prepareStat(props: { query?: string; args?: unknown; aggregate?: string; column?: string }): Prepared<PreparedStat> {
  const from = source(props.query, props.args);
  if (from.kind !== "ready") return from;
  return aggregated(from.value, props.aggregate, props.column);
}

function aggregated(from: Source, aggregate: string | undefined, name: string | undefined): Prepared<PreparedStat> {
  if (aggregate === undefined) return incomplete;
  if (aggregate !== "count" && aggregate !== "sum") return failed(`The aggregate must be "count" or "sum", not "${aggregate}".`);
  if (aggregate === "count" && name === undefined) return { kind: "ready", value: { ...from, aggregate, column: null } };
  if (name === undefined) return failed('"sum" needs the column to add up.');
  const found = column(from, name);
  if (found.kind !== "ready") return found;
  const problem = aggregate === "sum" ? summable(found.value) : null;
  return problem ? failed(problem) : { kind: "ready", value: { ...from, aggregate, column: found.value } };
}

export interface PreparedChart extends Source {
  kind: "bar" | "line";
  category: CatalogColumn;
  aggregate: "count" | "sum";
  column: CatalogColumn | null;
}

export function prepareChart(props: {
  kind?: string;
  query?: string;
  args?: unknown;
  categoryColumn?: string;
  aggregate?: string;
  valueColumn?: string;
}): Prepared<PreparedChart> {
  const from = source(props.query, props.args);
  if (from.kind !== "ready") return from;
  if (props.kind === undefined) return incomplete;
  if (props.kind !== "bar" && props.kind !== "line") return failed(`The chart kind must be "bar" or "line", not "${props.kind}".`);
  const category = column(from.value, props.categoryColumn);
  if (category.kind !== "ready") return category;
  const measure = aggregated(from.value, props.aggregate, props.valueColumn);
  if (measure.kind !== "ready") return measure;
  return {
    kind: "ready",
    value: { ...from.value, kind: props.kind, category: category.value, aggregate: measure.value.aggregate, column: measure.value.column },
  };
}
