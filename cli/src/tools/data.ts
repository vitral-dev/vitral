// `data` and `query`: rows of one table through the data browser's read routes
// (`POST /admin/data/tables/{table}/rows` and `/count`).
//
// Read-only by construction, not by checking: the engine runs these routes in a
// `BEGIN READ ONLY` transaction as a read-only role with bound parameters (databrowse.rs), and
// this file only builds a page request (table, columns, filters from a fixed operator list, one
// sort, a page size, a cursor). There is no way to pass SQL or a function name, and the routes
// that write (`/writes`) or reveal masked values (`/reveal`) are not in `engine-api.ts`.
//
// The ops CLI has no ad-hoc read command (SQL logins for BI tools are a separate door and are not
// used here), so `query` is "filtered, sorted rows plus an optional count", which is what the
// data browser offers.
import { z } from "zod";

import { InputError } from "./errors.ts";
import { oneLine, renderTable } from "./format.ts";
import type { ToolContext, ToolDef } from "./types.ts";

/** The page sizes the engine accepts (databrowse.rs `PAGE_SIZES`). */
export const PAGE_SIZES = [50, 100, 250, 500] as const;
/** Small by default: a page goes straight into an agent's context. */
export const DEFAULT_LIMIT = 50;
export const MAX_FILTERS = 10;

export const FILTER_OPS = [
  "eq",
  "neq",
  "gt",
  "gte",
  "lt",
  "lte",
  "in",
  "contains",
  "starts_with",
  "is_null",
  "not_null",
  "is_true",
  "is_false",
] as const;
const NO_VALUE = new Set<string>(["is_null", "not_null", "is_true", "is_false"]);

const scalar = z.union([z.string(), z.number()]);

const filter = z
  .object({
    column: z.string().min(1).describe("A column name from `tables`."),
    op: z.enum(FILTER_OPS).describe("Comparison; the columns list which ones each column accepts."),
    value: z
      .union([scalar, z.array(scalar)])
      .optional()
      .describe("The value to compare with; a list for `in`; absent for is_null, not_null, is_true, is_false."),
  })
  .superRefine((f, ctx) => {
    if (NO_VALUE.has(f.op) && f.value !== undefined) {
      ctx.addIssue({ code: "custom", message: `op ${f.op} takes no value`, path: ["value"] });
    }
    if (!NO_VALUE.has(f.op) && f.value === undefined) {
      ctx.addIssue({ code: "custom", message: `op ${f.op} needs a value`, path: ["value"] });
    }
    if (f.op === "in" && !Array.isArray(f.value)) {
      ctx.addIssue({ code: "custom", message: "op in needs a list of values", path: ["value"] });
    }
    if (f.op !== "in" && Array.isArray(f.value)) {
      ctx.addIssue({ code: "custom", message: `op ${f.op} takes one value, not a list`, path: ["value"] });
    }
  });

export type Filter = z.infer<typeof filter>;

const page = {
  table: z.string().min(1).describe("Table name (see `tables`)."),
  limit: z
    .literal([...PAGE_SIZES])
    .default(DEFAULT_LIMIT)
    .describe(`Rows per page: ${PAGE_SIZES.join(", ")}. Default ${DEFAULT_LIMIT}.`),
  cursor: z.string().min(1).optional().describe("`nextCursor` of the previous page. Valid only with the same filters and sort."),
  tenant: z.string().min(1).optional().describe("Only this tenant's rows."),
  columns: z.array(z.string().min(1)).min(1).optional().describe("Only these columns (default: all but the raw document)."),
};

const dataInput = z.object(page);

const queryInput = z.object({
  ...page,
  filters: z.array(filter).max(MAX_FILTERS).optional().describe(`Conditions combined with AND (at most ${MAX_FILTERS}).`),
  sort: z
    .object({ column: z.string().min(1), dir: z.enum(["asc", "desc"]).default("asc") })
    .optional()
    .describe("Order by one column (default: id ascending)."),
  count: z.enum(["estimate", "exact"]).optional().describe("Also count the rows the filters match (an exact count stops at 100000)."),
});

export interface RowsResult {
  table: string;
  columns: string[];
  /** One object per row, keyed by column. Long text is cut and flagged `{ truncated: true, … }`. */
  rows: Record<string, unknown>[];
  /** Pass it back as `cursor` for the next page; null on the last one. */
  nextCursor: string | null;
  elapsedMs: number | null;
  count?: { value: number | null; exact: boolean; capped: boolean };
}

/** One cell of the engine's page, as plain JSON (see `Cell` in databrowse.rs). */
export function plainCell(cell: unknown): unknown {
  if (cell === null || typeof cell !== "object") return cell;
  const c = cell as Record<string, unknown>;
  switch (c.t) {
    case "num": {
      const text = String(c.v);
      const n = Number(text);
      // Keep the exact text when a number would lose digits.
      return Number.isFinite(n) && String(n) === text ? n : text;
    }
    case "json":
      return c.v;
    case "trunc":
      return { truncated: true, preview: c.preview, bytes: c.bytes };
    case "masked":
      return { masked: c.kind, ...(typeof c.preview === "string" ? { preview: c.preview } : {}) };
    default:
      return c;
  }
}

function toRows(table: string, json: unknown): Omit<RowsResult, "count"> {
  const body = (json ?? {}) as Record<string, unknown>;
  const columns = Array.isArray(body.columns) ? body.columns.map(String) : [];
  const rows = Array.isArray(body.rows) ? body.rows : [];
  return {
    table,
    columns,
    rows: rows.map((row) => {
      const r = (row ?? {}) as Record<string, unknown>;
      const cells = Array.isArray(r.cells) ? r.cells : [];
      const out: Record<string, unknown> = { id: r.id };
      columns.forEach((name, i) => {
        out[name] = plainCell(cells[i]);
      });
      return out;
    }),
    nextCursor: typeof body.nextCursor === "string" ? body.nextCursor : null,
    elapsedMs: typeof body.elapsedMs === "number" ? body.elapsedMs : null,
  };
}

interface PageArgs {
  table: string;
  limit: number;
  cursor?: string | undefined;
  tenant?: string | undefined;
  columns?: string[] | undefined;
  filters?: Filter[] | undefined;
  sort?: { column: string; dir: "asc" | "desc" } | undefined;
  count?: "estimate" | "exact" | undefined;
}

async function readPage(ctx: ToolContext, args: PageArgs): Promise<RowsResult> {
  const table = encodeURIComponent(args.table);
  const filters = args.filters ?? [];
  const body: Record<string, unknown> = { filters, limit: args.limit };
  if (args.sort !== undefined) body.sort = args.sort;
  if (args.tenant !== undefined) body.tenantId = args.tenant;
  if (args.cursor !== undefined) body.cursor = args.cursor;
  if (args.columns !== undefined) body.columns = args.columns;
  const res = await ctx.api.request({ method: "POST", route: `/admin/data/tables/${table}/rows`, body });
  const result: RowsResult = toRows(args.table, res.json);
  if (args.count !== undefined) {
    const countBody: Record<string, unknown> = { filters, mode: args.count };
    if (args.tenant !== undefined) countBody.tenantId = args.tenant;
    const counted = await ctx.api.request({ method: "POST", route: `/admin/data/tables/${table}/count`, body: countBody });
    const c = (counted.json ?? {}) as Record<string, unknown>;
    result.count = {
      value: typeof c.value === "number" ? c.value : null,
      exact: c.exact === true,
      capped: c.capped === true,
    };
  }
  return result;
}

function format(r: RowsResult): string {
  const lines: string[] = [];
  if (r.rows.length === 0) lines.push(`${r.table}: no rows`);
  else {
    const header = r.columns.includes("id") ? r.columns : ["id", ...r.columns];
    lines.push(renderTable(header, r.rows.map((row) => header.map((name) => oneLine(row[name] ?? "", 40)))));
  }
  if (r.count !== undefined) {
    const { value, exact, capped } = r.count;
    lines.push(value === null ? "count: not available (timed out)" : `count: ${value}${capped ? "+" : ""}${exact ? "" : " (estimate)"}`);
  }
  if (r.nextCursor !== null) lines.push(`more rows: --cursor ${r.nextCursor}`);
  return lines.join("\n");
}

export const data: ToolDef<typeof dataInput, RowsResult> = {
  name: "data",
  title: "Read a table",
  description:
    "Read one page of rows from a table, read-only (the data browser's read route). Pass `cursor` from `nextCursor` " +
    "to continue. Returns application data, possibly personal data: on an engine that is not on this machine it " +
    "needs both --dangerously-allow-remote-engine and --allow-remote-data.",
  input: dataInput,
  safety: { mutates: false, readsData: true },
  cli: {
    command: "data",
    positional: ["table"],
    flags: {
      limit: { field: "limit", type: "number", description: `Rows per page: ${PAGE_SIZES.join(", ")} (default ${DEFAULT_LIMIT})` },
      cursor: { field: "cursor", type: "string", description: "Continue after a previous page (its nextCursor)" },
      tenant: { field: "tenant", type: "string", description: "Only this tenant's rows" },
      columns: { field: "columns", type: "list", description: "Comma-separated columns to return" },
    },
    examples: ["vitral data notes --limit 100", "vitral data notes --cursor <nextCursor>"],
  },
  handler: (ctx, args) => readPage(ctx, args),
  format,
};

/** `--filter status:eq:open`, `--filter id:in:["a","b"]`, `--filter archived:is_null`. */
export function parseFilter(text: string): Filter {
  const first = text.indexOf(":");
  const second = first === -1 ? -1 : text.indexOf(":", first + 1);
  const column = first === -1 ? text : text.slice(0, first);
  const op = first === -1 ? "" : second === -1 ? text.slice(first + 1) : text.slice(first + 1, second);
  const raw = second === -1 ? undefined : text.slice(second + 1);
  if (column === "" || op === "" || !(FILTER_OPS as readonly string[]).includes(op)) {
    throw new InputError(`--filter ${JSON.stringify(text)}: use column:op[:value] with op one of ${FILTER_OPS.join(", ")}`);
  }
  if (raw === undefined) return { column, op: op as Filter["op"] };
  if (op === "in") {
    let list: unknown;
    try {
      list = JSON.parse(raw);
    } catch {
      list = undefined;
    }
    if (!Array.isArray(list)) throw new InputError(`--filter ${JSON.stringify(text)}: in needs a JSON list, e.g. id:in:["a","b"]`);
    return { column, op: "in", value: list as (string | number)[] };
  }
  return { column, op: op as Filter["op"], value: raw };
}

/** `--sort createdAt:desc` (direction defaults to asc). */
export function parseSort(text: string): { column: string; dir: "asc" | "desc" } {
  const at = text.lastIndexOf(":");
  const column = at === -1 ? text : text.slice(0, at);
  const dir = at === -1 ? "asc" : text.slice(at + 1);
  if (column === "" || (dir !== "asc" && dir !== "desc")) {
    throw new InputError(`--sort ${JSON.stringify(text)}: use column or column:asc or column:desc`);
  }
  return { column, dir };
}

export const query: ToolDef<typeof queryInput, RowsResult> = {
  name: "query",
  title: "Filter and sort a table",
  description:
    "Read rows of one table with filters (AND), one sort and an optional count. Read-only by construction: there is no " +
    "SQL and no function call, only column conditions from a fixed operator list, run in a read-only transaction. " +
    "Use `tables` for the columns and the operators each accepts. Returns application data, possibly personal data: " +
    "on an engine that is not on this machine it needs both --dangerously-allow-remote-engine and --allow-remote-data.",
  input: queryInput,
  safety: { mutates: false, readsData: true },
  cli: {
    command: "query",
    positional: ["table"],
    flags: {
      filter: {
        field: "filters",
        type: "string",
        repeatable: true,
        parse: parseFilter,
        description: "Condition column:op[:value], repeatable (AND). ops: " + FILTER_OPS.join(", "),
      },
      sort: { field: "sort", type: "string", parse: parseSort, description: "Order by column[:asc|:desc]" },
      count: { field: "count", type: "string", description: "Also count the matches: estimate or exact" },
      limit: { field: "limit", type: "number", description: `Rows per page: ${PAGE_SIZES.join(", ")} (default ${DEFAULT_LIMIT})` },
      cursor: { field: "cursor", type: "string", description: "Continue after a previous page (its nextCursor)" },
      tenant: { field: "tenant", type: "string", description: "Only this tenant's rows" },
      columns: { field: "columns", type: "list", description: "Comma-separated columns to return" },
    },
    examples: ["vitral query orders --filter status:eq:open --sort createdAt:desc --count exact"],
  },
  handler: (ctx, args) => readPage(ctx, args),
  format,
};
