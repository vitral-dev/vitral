// `tables`: the data browser's catalog (`GET /admin/data/tables`): table names, their columns and
// types, indexes and estimated row counts. Names and estimates only, never rows.
import { z } from "zod";

import { ToolError } from "./errors.ts";
import { oneLine, plural, renderTable } from "./format.ts";
import type { ToolContext, ToolDef } from "./types.ts";

const input = z.object({
  table: z.string().min(1).optional().describe("Show only this table."),
});

export interface ColumnSummary {
  name: string;
  /** `text`, `numeric`, `boolean` or `jsonb`: what `query` filters compare against. */
  type: string;
  /** How the scenes declared it: `string`, `number`, `id`, ... */
  kind: string;
  /** For an `id` column, the table it points to. */
  refTable: string | null;
  optional: boolean;
  /** `id`, `tenantId` and the other columns the engine adds. */
  system: boolean;
  sortable: boolean;
  /** The `op` values a `query` filter on this column accepts. */
  filterOps: string[];
}

export interface TableSummary {
  name: string;
  /** Declared with `defineTable` in the scenes (otherwise inferred from stored documents). */
  declared: boolean;
  strict: boolean | null;
  estimatedRows: number | null;
  access: unknown;
  columns: ColumnSummary[];
  indexes: { name: string; fields: string[] }[];
}

export interface TablesResult {
  tables: TableSummary[];
  /** Names the catalog left out (too many tables to list). */
  skipped: string[];
}

function arr(value: unknown): Record<string, unknown>[] {
  return Array.isArray(value) ? value.filter((v): v is Record<string, unknown> => v !== null && typeof v === "object") : [];
}

export function summarizeTables(json: unknown): TablesResult {
  const body = (json ?? {}) as Record<string, unknown>;
  const tables = arr(body.tables).map((t): TableSummary => ({
    name: String(t.name ?? ""),
    declared: t.declared === true,
    strict: typeof t.strict === "boolean" ? t.strict : null,
    estimatedRows: typeof t.estimatedRows === "number" ? t.estimatedRows : null,
    access: t.access ?? null,
    columns: arr(t.columns).map((c): ColumnSummary => ({
      name: String(c.name ?? ""),
      type: String(c.sqlType ?? ""),
      kind: String(c.kind ?? ""),
      refTable: typeof c.refTable === "string" ? c.refTable : null,
      optional: c.optional === true,
      system: c.system === true,
      sortable: c.sortable === true,
      filterOps: Array.isArray(c.filterOps) ? c.filterOps.map(String) : [],
    })),
    indexes: arr(t.indexes).map((i) => ({
      name: String(i.name ?? ""),
      fields: Array.isArray(i.fields) ? i.fields.map(String) : [],
    })),
  }));
  const skipped = Array.isArray(body.skipped) ? body.skipped.map(String) : [];
  return { tables, skipped };
}

async function handler(ctx: ToolContext, args: z.output<typeof input>): Promise<TablesResult> {
  const res = await ctx.api.request({ method: "GET", route: "/admin/data/tables" });
  const result = summarizeTables(res.json);
  if (args.table === undefined) return result;
  const tables = result.tables.filter((t) => t.name === args.table);
  if (tables.length === 0) {
    throw new ToolError(`no table named ${JSON.stringify(args.table)} (run \`vitral tables\` for the list)`, 404, "unknown_table");
  }
  return { tables, skipped: [] };
}

function format(r: TablesResult): string {
  if (r.tables.length === 0) return "no tables";
  const one = r.tables.length === 1;
  const lines: string[] = [];
  if (!one) {
    lines.push(
      renderTable(
        ["table", "rows (est.)", "columns"],
        r.tables.map((t) => [t.name, t.estimatedRows === null ? "?" : String(t.estimatedRows), String(t.columns.length)]),
      ),
    );
  }
  if (one || r.tables.length <= 5) {
    for (const t of r.tables) {
      if (!one) lines.push("");
      lines.push(`${t.name} (${t.declared ? "declared" : "inferred"}, ${t.estimatedRows === null ? "?" : t.estimatedRows} rows est.)`);
      lines.push(
        renderTable(
          ["column", "type", "kind", "notes"],
          t.columns.map((c) => [
            c.name,
            c.type,
            c.kind + (c.refTable !== null ? ` -> ${c.refTable}` : ""),
            [c.system ? "system" : "", c.optional ? "optional" : "", c.sortable ? "" : "not sortable"].filter(Boolean).join(", "),
          ]),
        ),
      );
      if (t.indexes.length > 0) lines.push(`indexes: ${t.indexes.map((i) => `${i.name}(${i.fields.join(", ")})`).join("; ")}`);
    }
  } else {
    lines.push("", `${plural(r.tables.length, "table")}; run \`vitral tables <table>\` for the columns of one`);
  }
  if (r.skipped.length > 0) lines.push(`not listed: ${oneLine(r.skipped.join(", "), 200)}`);
  return lines.join("\n");
}

export const tables: ToolDef<typeof input, TablesResult> = {
  name: "tables",
  title: "Tables and columns",
  description:
    "List the engine's tables with their columns (name, type, how the scenes declared it, which filter operators " +
    "`query` accepts), indexes and estimated row counts. Schema only: no rows are returned. Pass `table` for one table.",
  input,
  safety: { mutates: false, readsData: false },
  cli: { command: "tables", positional: ["table?"] },
  handler,
  format,
};
