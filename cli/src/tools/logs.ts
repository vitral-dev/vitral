// `logs` (`GET /admin/logs`) and `metrics` (`GET /metrics`).
//
// `logs` uses the flags of the engine binary's `vitral logs` (--function/-f, --tenant/-t,
// --level/-l, --since/-s, --limit/-n, --follow) and its line format. Without `follow` it answers
// once, and `after` (the `id` of the last line you have) pages forward. With `follow` (`vitral
// logs --follow`, a terminal) it streams the engine's NDJSON answer (`?follow=1`) and emits each
// line as it arrives, until the caller stops it. The MCP server gives a handler no sink to stream
// into, so there `follow` is refused before any request.
//
// `metrics` needs VITRAL_METRICS_TOKEN, a different token from the admin one; the engine has the
// route only when that variable is set. It only reads: `POST /metrics` (reset) is not reachable.
import { z } from "zod";

import { ToolError } from "./errors.ts";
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
  follow: z
    .boolean()
    .default(false)
    .describe("Keep the connection open and print new lines as they arrive. Terminal only (`vitral logs --follow`): refused over MCP, where you page with `after`."),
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

/** The engine's row as a `LogLine` (a missing field gets a neutral value). */
function toLogLine(row: unknown): LogLine {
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
}

export const FOLLOW_REFUSED =
  "logs: follow is a streaming mode for a terminal and is not available here (a tool call must return). " +
  "Call logs again with `after` set to the lastId of the last line you have to read newer lines, " +
  "or run `vitral logs --follow` in a terminal.";

function filterQuery(args: z.output<typeof logsInput>) {
  return { function: args.function, tenant: args.tenant, level: args.level, since: args.since, limit: args.limit, after: args.after };
}

/**
 * `GET /admin/logs?follow=1`: NDJSON, first the last `limit` settled lines, then each new one
 * (the engine polls every half second) until the caller stops or the engine ends the stream. A
 * line `{"error": ...}` is the engine saying it failed: the stream is closed and the call fails.
 */
async function followLogs(ctx: ToolContext, args: z.output<typeof logsInput>): Promise<LogsResult> {
  // No sink, no stream: refuse before anything is sent.
  const sink = ctx.follow;
  if (sink === undefined) throw new ToolError(FOLLOW_REFUSED, 0, "follow_unavailable");
  let lastId: number | null = null;
  await ctx.api.stream({
    route: "/admin/logs",
    query: { ...filterQuery(args), follow: "1" },
    signal: sink.signal,
    onLine: (text) => {
      if (text.trim() === "") return;
      let row: unknown;
      try {
        row = JSON.parse(text);
      } catch {
        throw new ToolError("the engine sent a log line that is not JSON", 0, "bad_stream");
      }
      if (row === null || typeof row !== "object" || Array.isArray(row)) {
        throw new ToolError("the engine sent a log line that is not a JSON object", 0, "bad_stream");
      }
      const record = row as Record<string, unknown>;
      if ("error" in record && !("id" in record)) {
        const reason = typeof record.error === "string" ? record.error : "unknown error";
        throw new ToolError(`the engine ended the log stream: ${reason}`, 0, "stream_error", reason);
      }
      // Not an error line and not a log row: the answer is not a log stream (an engine or proxy
      // that ignored `follow` sends `{"logs": [...]}`). Never print it as an empty line.
      if (typeof record.id !== "number") {
        throw new ToolError("the engine answered with something that is not a log stream (a line without an id)", 0, "bad_stream");
      }
      const line = toLogLine(row);
      if (lastId === null || line.id > lastId) lastId = line.id;
      sink.emit(line);
    },
  });
  // The lines went to the sink: the result only says where the stream got to.
  return { logs: [], lastId };
}

async function logsHandler(ctx: ToolContext, args: z.output<typeof logsInput>): Promise<LogsResult> {
  if (args.follow) return followLogs(ctx, args);
  const res = await ctx.api.request({ method: "GET", route: "/admin/logs", query: filterQuery(args) });
  const rows = (res.json as { logs?: unknown } | undefined)?.logs;
  const logs = (Array.isArray(rows) ? rows : []).map(toLogLine);
  return { logs, lastId: logs.length === 0 ? null : Math.max(...logs.map((l) => l.id)) };
}

/** A line break in a message would look like another log line (same escaping as the engine binary). */
function escapeLine(message: string): string {
  return message.replaceAll("\\", "\\\\").replaceAll("\n", "\\n").replaceAll("\r", "\\r");
}

/** The engine binary's line: time, LEVEL, function, kind, [tenant], message. */
export function formatLogLine(l: LogLine): string {
  return `${l.ts} ${l.level.toUpperCase().padEnd(5)} ${l.function} ${l.kind}${l.tenant === null ? "" : ` [${l.tenant}]`} ${escapeLine(l.message)}`;
}

function formatLogs(r: LogsResult): string {
  if (r.logs.length === 0) return "no log lines";
  const lines = r.logs.map(formatLogLine);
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
    "--dangerously-allow-remote-engine and --allow-remote-data. To read newer lines call again with `after`; " +
    "`follow` (keep the connection open and print lines as they arrive) is only for `vitral logs --follow` in a terminal " +
    "and is refused here.",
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
      // No short spelling: `-f` is `--function`.
      follow: { field: "follow", type: "boolean", description: "Keep printing new lines until Ctrl-C (with --json, one object per line)" },
    },
    examples: ["vitral logs --level error --since 2h --json", "vitral logs --function charge --follow"],
    stream: { field: "follow", format: formatLogLine },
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
