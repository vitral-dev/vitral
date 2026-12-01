/**
 * Engine metrics over the console proxy (`/api/engine/metrics`).
 *
 * The engine serves `GET /metrics` only with `VITRAL_METRICS_TOKEN`. The
 * browser never holds that token: the console server attaches its own copy
 * (see `docs/operations/alerts.md`, "Status"). This client only reads; the
 * engine's reset (`POST /metrics`) is not reachable through the console.
 *
 * The snapshot is a documented but evolving JSON object. The parser keeps
 * the sections it knows, skips a field that is missing or has another type,
 * and never throws on a partial snapshot: only a body that is not a JSON
 * object is `malformed`.
 */

import { ENGINE_PROXY_PREFIX } from "../protocol";
import { consoleFetch, defaultFetch, type FetchLike } from "./http";

/** One latency histogram. Times are in milliseconds; quantiles are bucket upper bounds, so they can exceed `maxMs`. */
export interface MetricsHistogram {
  count: number;
  meanMs: number | null;
  p50Ms: number | null;
  p90Ms: number | null;
  p99Ms: number | null;
  maxMs: number | null;
}

/** A histogram of the snapshot: `key` is the top-level field, `part` the path (`client`, `fanout`, `job`) or sub-part, if any. */
export interface MetricsHistogramRow {
  key: string;
  part: string | null;
  histogram: MetricsHistogram;
}

/** `extra` of the snapshot: the job queue, or the engine's text when it could not read it. */
export interface MetricsJobs {
  pending: number | null;
  due: number | null;
  running: number | null;
  oldestDueMs: number | null;
  /** `jobs_error`, as the engine returned it. */
  error: string | null;
}

export interface MetricsPressure {
  /** Share of every core the engine process used recently, 0 to 1. */
  cpu: number | null;
  /** Client or fan-out executions waiting for an isolate right now. */
  waiting: number | null;
}

export interface MetricsCpu {
  /** CPU time of the whole process since it started, in nanoseconds. */
  processNs: number | null;
  /** CPU time per engine area (`ns`, `count`), largest first. */
  areas: { name: string; ns: number; count: number | null }[];
}

export interface MetricsTenant {
  tenant: string;
  calls: number | null;
  errors: number | null;
  busyMs: number | null;
  /** `query`, `mutation`, `subscribe`, `http`, … as sent. */
  byClass: Record<string, number>;
  subscriptions: number | null;
  connections: number | null;
  jobsQueued: number | null;
  /** Rejections per limit kind, as sent. */
  limited: Record<string, number>;
}

export interface MetricsTenants {
  tracked: number | null;
  /** The busiest tenants, in the engine's order (most call time first). */
  top: MetricsTenant[];
}

export interface MetricsAlert {
  rule: string;
  tenant: string | null;
  value: number | string | null;
  firingSecs: number | null;
}

export interface MetricsAlerts {
  enabled: boolean;
  intervalSecs: number | null;
  notifiers: string[];
  firing: MetricsAlert[];
  lastEval: string | null;
  sent: number | null;
  sendErrors: number | null;
  lastError: string | null;
}

export interface MetricsLimits {
  enabled: boolean | null;
  /** Tenants with their own limits in `limits.json`. */
  overrides: number | null;
  /** The default limits, as sent (`mutationsPerSec`, `subscriptions`, …). */
  defaults: [string, number | string | boolean | null][];
}

export interface MetricsSnapshot {
  jobs: MetricsJobs | null;
  pressure: MetricsPressure | null;
  cpu: MetricsCpu | null;
  limits: MetricsLimits | null;
  alerts: MetricsAlerts | null;
  tenants: MetricsTenants | null;
  /** Every counter, in the engine's order. */
  counters: [string, number][];
  /** Every histogram found: the documented ones first, in a fixed order, then any new ones by name. */
  histograms: MetricsHistogramRow[];
}

/** The documented histograms, in display order. */
export const METRICS_HISTOGRAM_KEYS = [
  "mutation_total",
  "isolate_exec",
  "isolate_wait",
  "db_acquire",
  "tx_hold",
  "commit_lock_wait",
  "commit_lock_hold",
  "delivery",
  "drain",
  "job_lane_wait",
  "settle_wait",
  "seq_pass",
  "seq",
  "isolate_reset",
  "isolate_new",
] as const;

/** Sections of the snapshot that are not histograms. */
const NON_HISTOGRAM_KEYS = new Set(["pressure", "counters", "cpu", "tenants", "alerts", "limits", "extra"]);

export type MetricsErrorKind =
  | "network"
  | "unauthorized"
  | "not_configured"
  | "disabled"
  | "token_rejected"
  | "unreachable"
  | "engine"
  | "malformed";

/**
 * A failed metrics call. `detail` is the text the console server or the
 * engine returned, as returned.
 */
export class MetricsRequestError extends Error {
  constructor(
    readonly kind: MetricsErrorKind,
    readonly status: number | null,
    readonly detail: string | null = null,
  ) {
    super(detail ? `${kind}: ${detail}` : kind);
    this.name = "MetricsRequestError";
  }
}

export interface MetricsClientOptions {
  /** Same-origin proxy prefix. Default `/api/engine`. */
  base?: string;
  fetch?: FetchLike;
  /** Called on a 401: the console session ended. */
  onUnauthorized?: () => void;
}

export interface MetricsClient {
  /** One snapshot of the engine process's metrics. Read-only. */
  snapshot(signal?: AbortSignal): Promise<MetricsSnapshot>;
}

/** Proxy path of the metrics snapshot. */
export function metricsPath(base: string): string {
  return `${base}/metrics`;
}

export function createMetricsClient(options: MetricsClientOptions = {}): MetricsClient {
  const base = (options.base ?? ENGINE_PROXY_PREFIX).replace(/\/+$/, "");
  const fetchImpl = options.fetch ?? defaultFetch();

  return {
    async snapshot(signal) {
      let response: Response;
      try {
        response = await consoleFetch(fetchImpl, metricsPath(base), { method: "GET", signal, cache: "no-store" });
      } catch (error) {
        if (signal?.aborted) throw error;
        throw new MetricsRequestError("network", null);
      }
      if (response.status === 401) options.onUnauthorized?.();
      if (!response.ok) throw await errorOf(response);
      let body: unknown;
      try {
        body = await response.json();
      } catch {
        throw new MetricsRequestError("malformed", response.status);
      }
      return parseMetricsSnapshot(body);
    },
  };
}

/** Keep the known sections of a `GET /metrics` body. Throws only when it is not a JSON object. */
export function parseMetricsSnapshot(value: unknown): MetricsSnapshot {
  if (!isRecord(value)) throw new MetricsRequestError("malformed", null);
  return {
    jobs: parseJobs(value.extra),
    pressure: parsePressure(value.pressure),
    cpu: parseCpu(value.cpu),
    limits: parseLimits(value.limits),
    alerts: parseAlerts(value.alerts),
    tenants: parseTenants(value.tenants),
    counters: isRecord(value.counters) ? numericEntries(value.counters) : [],
    histograms: parseHistograms(value),
  };
}

/** A histogram object, or `null` when `value` does not look like one. */
export function parseHistogram(value: unknown): MetricsHistogram | null {
  if (!isRecord(value) || typeof value.count !== "number" || !("p50_ms" in value)) return null;
  return {
    count: value.count,
    meanMs: num(value.mean_ms),
    p50Ms: num(value.p50_ms),
    p90Ms: num(value.p90_ms),
    p99Ms: num(value.p99_ms),
    maxMs: num(value.max_ms),
  };
}

function parseHistograms(snapshot: Record<string, unknown>): MetricsHistogramRow[] {
  const known: readonly string[] = METRICS_HISTOGRAM_KEYS;
  const extra = Object.keys(snapshot)
    .filter((key) => !known.includes(key) && !NON_HISTOGRAM_KEYS.has(key))
    .sort();
  const rows: MetricsHistogramRow[] = [];
  for (const key of [...known, ...extra]) {
    const value = snapshot[key];
    const single = parseHistogram(value);
    if (single) {
      rows.push({ key, part: null, histogram: single });
      continue;
    }
    // Split by path (`client`, `fanout`, `job`) or by part (`seq`).
    if (!isRecord(value)) continue;
    for (const [part, child] of Object.entries(value)) {
      const histogram = parseHistogram(child);
      if (histogram) rows.push({ key, part, histogram });
    }
  }
  return rows;
}

function parseJobs(value: unknown): MetricsJobs | null {
  if (!isRecord(value)) return null;
  const jobs: MetricsJobs = {
    pending: num(value.jobs_pending),
    due: num(value.jobs_due),
    running: num(value.jobs_running),
    oldestDueMs: num(value.oldest_due_job_ms),
    error: str(value.jobs_error),
  };
  const empty = jobs.pending === null && jobs.due === null && jobs.running === null && jobs.oldestDueMs === null && jobs.error === null;
  return empty ? null : jobs;
}

function parsePressure(value: unknown): MetricsPressure | null {
  if (!isRecord(value)) return null;
  return { cpu: num(value.cpu), waiting: num(value.waiting) };
}

function parseCpu(value: unknown): MetricsCpu | null {
  if (!isRecord(value)) return null;
  const areas: MetricsCpu["areas"] = [];
  if (isRecord(value.areas)) {
    for (const [name, area] of Object.entries(value.areas)) {
      if (!isRecord(area)) continue;
      const ns = num(area.ns);
      if (ns !== null) areas.push({ name, ns, count: num(area.count) });
    }
  }
  areas.sort((a, b) => b.ns - a.ns);
  return { processNs: num(value.process_ns), areas };
}

function parseLimits(value: unknown): MetricsLimits | null {
  if (!isRecord(value)) return null;
  const defaults: MetricsLimits["defaults"] = [];
  if (isRecord(value.default)) {
    for (const [name, item] of Object.entries(value.default)) {
      if (item === null || typeof item === "number" || typeof item === "string" || typeof item === "boolean") defaults.push([name, item]);
    }
  }
  return { enabled: typeof value.enabled === "boolean" ? value.enabled : null, overrides: num(value.overrides), defaults };
}

function parseAlerts(value: unknown): MetricsAlerts | null {
  if (!isRecord(value)) return null;
  const firing: MetricsAlert[] = [];
  if (Array.isArray(value.firing)) {
    for (const item of value.firing) {
      if (!isRecord(item)) continue;
      const alertValue = typeof item.value === "number" || typeof item.value === "string" ? item.value : null;
      firing.push({ rule: str(item.rule) ?? "(unnamed rule)", tenant: str(item.tenant), value: alertValue, firingSecs: num(item.firing_secs) });
    }
  }
  return {
    enabled: value.enabled === true,
    intervalSecs: num(value.interval_secs),
    notifiers: Array.isArray(value.notifiers) ? value.notifiers.filter((item): item is string => typeof item === "string") : [],
    firing,
    lastEval: str(value.last_eval),
    sent: num(value.sent),
    sendErrors: num(value.send_errors),
    lastError: str(value.last_error),
  };
}

function parseTenants(value: unknown): MetricsTenants | null {
  if (!isRecord(value)) return null;
  const top: MetricsTenant[] = [];
  if (isRecord(value.top)) {
    for (const [tenant, usage] of Object.entries(value.top)) {
      if (!isRecord(usage)) continue;
      const quota = isRecord(usage.quota) ? usage.quota : {};
      top.push({
        tenant,
        calls: num(usage.calls),
        errors: num(usage.errors),
        busyMs: num(usage.busy_ms),
        byClass: isRecord(usage.by_class) ? Object.fromEntries(numericEntries(usage.by_class)) : {},
        subscriptions: num(quota.subscriptions),
        connections: num(quota.connections),
        jobsQueued: num(quota.jobs_queued),
        limited: isRecord(quota.limited) ? Object.fromEntries(numericEntries(quota.limited)) : {},
      });
    }
  }
  return { tracked: num(value.tracked), top };
}

async function errorOf(response: Response): Promise<MetricsRequestError> {
  const raw = await response.text().catch(() => "");
  let detail: string | null = raw.trim() || null;
  let code: string | null = null;
  try {
    const body: unknown = JSON.parse(raw);
    detail = errorText(body) ?? detail;
    code = errorCode(body);
  } catch {
    // Not JSON: keep the text.
  }
  const status = response.status;
  if (status === 401) return new MetricsRequestError("unauthorized", status, detail);
  if (code === "metrics_not_configured") return new MetricsRequestError("not_configured", status, detail);
  if (code === "metrics_disabled") return new MetricsRequestError("disabled", status, detail);
  if (code === "metrics_token_rejected") return new MetricsRequestError("token_rejected", status, detail);
  if (status === 502 || status === 504 || code === "engine_unreachable") return new MetricsRequestError("unreachable", status, detail);
  return new MetricsRequestError("engine", status, detail);
}

/** The engine's `{"error": "<text>"}` or the console's `{"error": {"message": "<text>"}}`. */
function errorText(body: unknown): string | null {
  if (!isRecord(body) || !("error" in body)) return null;
  const error = body.error;
  if (typeof error === "string") return error;
  if (isRecord(error) && typeof error.message === "string") return error.message;
  return null;
}

function errorCode(body: unknown): string | null {
  if (!isRecord(body) || !isRecord(body.error)) return null;
  return typeof body.error.code === "string" ? body.error.code : null;
}

function numericEntries(record: Record<string, unknown>): [string, number][] {
  const out: [string, number][] = [];
  for (const [name, value] of Object.entries(record)) if (typeof value === "number" && Number.isFinite(value)) out.push([name, value]);
  return out;
}

function num(value: unknown): number | null {
  return typeof value === "number" && Number.isFinite(value) ? value : null;
}

function str(value: unknown): string | null {
  return typeof value === "string" ? value : null;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}
