// `logs` (`GET /admin/logs`) and `metrics` (`GET /metrics`).
//
// `logs` uses the flags of the engine binary's `vitral logs` (--function/-f, --tenant/-t,
// --level/-l, --since/-s, --limit/-n) and its line format. It has no --follow: that route streams,
// and these tools answer once. `after` (the `id` of the last line you have) pages forward instead.
//
// `metrics` needs VITRAL_METRICS_TOKEN, a different token from the admin one; the engine has the
// route only when that variable is set. It only reads: `POST /metrics` (reset) is not reachable.
import { z } from "zod";

import { renderFields } from "./format.ts";
import type { ToolContext, ToolDef } from "./types.ts";

export const LEVELS = ["debug", "log", "info", "warn", "error"] as const;
export const MAX_LOG_LIMIT = 1000;

const logsInput = z.object({
  function: z.string().min(1).optional().describe("Only this function."),
  tenant: z.string().min(1).optional().describe("Only this tenant."),
  level: z.enum(LEVELS).optional().describe("This level and above."),
  since: z.string().min(1).optional().describe("How far back: 30m, 2h, 7d or an RFC 3339 time."),
  limit: z.number().int().min(1).max(MAX_LOG_LIMIT).default(100).describe(`Lines to return (1-${MAX_LOG_LIMIT}, default 100).`),
  after: z.number().int().min(0).optional().describe("Only lines with an id greater than this (to page forward)."),
});

export interface LogLine {
  id: number;
  ts: string;
  execId: string;
  function: string;
  kind: string;
  tenant: string | null;
  level: string;
  message: string;
  ok: boolean;
}

export interface LogsResult {
  logs: LogLine[];
  /** The id of the last line: pass it as `after` for newer ones. */
  lastId: number | null;
}

async function logsHandler(ctx: ToolContext, args: z.output<typeof logsInput>): Promise<LogsResult> {
  const res = await ctx.api.request({
    method: "GET",
    route: "/admin/logs",
    query: {
      function: args.function,
      tenant: args.tenant,
      level: args.level,
      since: args.since,
      limit: args.limit,
      after: args.after,
    },
  });
  const rows = (res.json as { logs?: unknown } | undefined)?.logs;
  const logs = (Array.isArray(rows) ? rows : []).map((row): LogLine => {
    const r = (row ?? {}) as Record<string, unknown>;
    return {
      id: Number(r.id ?? 0),
      ts: String(r.ts ?? ""),
      execId: String(r.execId ?? ""),
      function: String(r.function ?? ""),
      kind: String(r.kind ?? ""),
      tenant: typeof r.tenant === "string" ? r.tenant : null,
      level: String(r.level ?? ""),
      message: String(r.message ?? ""),
      ok: r.ok === true,
    };
  });
  return { logs, lastId: logs.length === 0 ? null : Math.max(...logs.map((l) => l.id)) };
}

/** A line break in a message would look like another log line (same escaping as the engine binary). */
function escapeLine(message: string): string {
  return message.replaceAll("\\", "\\\\").replaceAll("\n", "\\n").replaceAll("\r", "\\r");
}

/** The engine binary's line: time, LEVEL, function, kind, [tenant], message. */
function formatLogs(r: LogsResult): string {
  if (r.logs.length === 0) return "no log lines";
  const lines = r.logs.map(
    (l) => `${l.ts} ${l.level.toUpperCase().padEnd(5)} ${l.function} ${l.kind}${l.tenant === null ? "" : ` [${l.tenant}]`} ${escapeLine(l.message)}`,
  );
  lines.push(`last id: ${r.lastId ?? "-"} (--after ${r.lastId ?? 0} for newer lines)`);
  return lines.join("\n");
}

export const logs: ToolDef<typeof logsInput, LogsResult> = {
  name: "logs",
  title: "Function logs",
  description:
    "Read the `console.*` lines the engine stored for function calls, newest last, with filters (function, tenant, " +
    "level, since). Values of environment variables are already removed by the engine. Lines are written by the app " +
    "and can contain personal data: on an engine that is not on this machine reading them needs both " +
    "--dangerously-allow-remote-engine and --allow-remote-data. No follow mode: call again with `after`.",
  input: logsInput,
  safety: { mutates: false, readsData: true },
  cli: {
    command: "logs",
    flags: {
      function: { field: "function", short: "f", type: "string", description: "Only this function" },
      tenant: { field: "tenant", short: "t", type: "string", description: "Only this tenant" },
      level: { field: "level", short: "l", type: "string", description: `This level and above (${LEVELS.join(", ")})` },
      since: { field: "since", short: "s", type: "string", description: "30m, 2h, 7d or an RFC 3339 time" },
      limit: { field: "limit", short: "n", type: "number", description: `Lines to return (1-${MAX_LOG_LIMIT}, default 100)` },
      after: { field: "after", type: "number", description: "Only lines with an id greater than this" },
    },
    examples: ["vitral logs --level error --since 2h --json"],
  },
  handler: logsHandler,
  format: formatLogs,
};

const metricsInput = z.object({});

export interface MetricsResult {
  /** The engine's `GET /metrics` answer, as it is. */
  metrics: unknown;
}

async function metricsHandler(ctx: ToolContext): Promise<MetricsResult> {
  const res = await ctx.api.request({ method: "GET", route: "/metrics" });
  return { metrics: res.json ?? null };
}

/** Dotted leaf paths of a metrics tree; histograms collapse to one line (count, p50, p99, max). */
export function flattenMetrics(value: unknown, prefix = ""): [string, string][] {
  if (value === null || typeof value !== "object" || Array.isArray(value)) return prefix === "" ? [] : [[prefix, JSON.stringify(value)]];
  const node = value as Record<string, unknown>;
  if (typeof node.count === "number" && "p50_ms" in node) {
    const n = (key: string) => (typeof node[key] === "number" ? String(node[key]) : "-");
    return [[prefix, `count ${n("count")}, p50 ${n("p50_ms")} ms, p99 ${n("p99_ms")} ms, max ${n("max_ms")} ms`]];
  }
  return Object.entries(node).flatMap(([key, item]) => flattenMetrics(item, prefix === "" ? key : `${prefix}.${key}`));
}

function formatMetrics(r: MetricsResult): string {
  const fields = flattenMetrics(r.metrics);
  return fields.length === 0 ? "no metrics" : renderFields(fields);
}

export const metrics: ToolDef<typeof metricsInput, MetricsResult> = {
  name: "metrics",
  title: "Engine metrics",
  description:
    "Read the engine's metrics: where time goes (database connection, isolate, commit lock), how long commits take to " +
    "reach subscribers, and the state of the job queue. Needs the engine's VITRAL_METRICS_TOKEN (--metrics-token / " +
    "env VITRAL_METRICS_TOKEN), which is not the admin token. Read-only: it never resets the counters.",
  input: metricsInput,
  safety: { mutates: false, readsData: false },
  cli: { command: "metrics" },
  handler: metricsHandler,
  format: formatMetrics,
};
