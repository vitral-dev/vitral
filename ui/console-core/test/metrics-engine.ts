/**
 * A fake engine for the metrics tests: the admin routes take the admin
 * token, `GET /metrics` takes only the metrics token (404 without one, 401
 * for any other), as `metrics_allowed` in the engine's `src/server.rs` does.
 */

import { ADMIN_TOKEN, engineJson, mockEngine } from "./helpers";

/** Obviously fake, 16+ characters, and different from the admin test token. */
export const METRICS_TOKEN = "metrics-test-token-not-real-0123456789";

function hist(count: number, p50: number, p90: number, p99: number, max: number) {
  return {
    count,
    mean_ms: count === 0 ? 0 : p50 * 0.9,
    p50_ms: count === 0 ? 0 : p50,
    p90_ms: count === 0 ? 0 : p90,
    p99_ms: count === 0 ? 0 : p99,
    max_ms: max,
    sum_ms: count * p50,
    bounds_us: [100, 250, 500, 1000, 2500, 5000, 10000],
    buckets: [0, 0, 0, count, 0, 0, 0],
  };
}

const EMPTY = hist(0, 0, 0, 0, 0);

function byPath(client: ReturnType<typeof hist>, fanout = EMPTY, job = EMPTY) {
  return { client, fanout, job };
}

/** A snapshot shaped like `metrics::snapshot` plus the jobs `extra`. */
export function metricsSnapshot(): Record<string, unknown> {
  return {
    db_acquire: byPath(hist(120, 0.5, 1, 2.5, 3.1)),
    isolate_wait: byPath(hist(118, 0.25, 0.5, 1, 1.2)),
    commit_lock_wait: byPath(EMPTY),
    commit_lock_hold: byPath(EMPTY),
    settle_wait: byPath(EMPTY),
    seq_pass: byPath(EMPTY),
    seq: { acquire: hist(4, 0.1, 0.25, 0.25, 0.2), lock_wait: EMPTY },
    tx_hold: byPath(hist(40, 2.5, 5, 10, 12)),
    isolate_exec: byPath(hist(118, 1, 2.5, 5, 6.4), hist(30, 0.5, 1, 1, 0.9), hist(12, 5, 10, 25, 21)),
    isolate_reset: EMPTY,
    isolate_new: hist(4, 25, 50, 50, 41),
    job_lane_wait: EMPTY,
    pressure: { cpu: 0.42, waiting: 3 },
    mutation_total: byPath(hist(40, 5, 10, 25, 31.5), EMPTY, hist(12, 10, 25, 50, 44)),
    delivery: hist(64, 2.5, 5, 10, 9),
    drain: hist(20, 1, 2.5, 2.5, 2.2),
    counters: { isolate_overflow: 0, mutation_retry: 7, client_calls: 1234, client_errors: 5, jobs_failed: 0, log_lines: 98765 },
    cpu: {
      areas: { ws_recv: { ns: 2_000_000_000, count: 400 }, fanout: { ns: 500_000_000, count: 20 }, idle: { ns: 0, count: 0 } },
      threads: { tokio: 3_000_000_000 },
      process_ns: 12_500_000_000,
    },
    tenants: {
      tracked: 3,
      top: {
        acme: {
          calls: 900,
          by_class: { query: 500, mutation: 300, subscribe: 90, http: 10 },
          errors: 4,
          busy_ms: 1520.5,
          quota: { subscriptions: 12, connections: 3, jobs_queued: 2, storage_bytes: 1024, limited: { mutations: 6 } },
        },
        "(no tenant)": {
          calls: 40,
          by_class: { query: 40, mutation: 0, subscribe: 0, http: 0 },
          errors: 0,
          busy_ms: 80,
          quota: { subscriptions: 0, connections: 0, jobs_queued: 0, storage_bytes: 0, limited: {} },
        },
      },
    },
    alerts: {
      enabled: true,
      interval_secs: 30,
      notifiers: ["log", "webhook"],
      firing: [{ rule: "error_rate", tenant: "acme", value: 0.125, firing_secs: 95 }],
      last_eval: "2026-12-01T10:00:00Z",
      sent: 2,
      send_errors: 1,
      last_error: "webhook: 500",
    },
    limits: { enabled: true, default: { mutationsPerSec: 50, mutationsBurst: 100, subscriptions: 1000 }, overrides: 2 },
    extra: { jobs_pending: 17, jobs_due: 5, jobs_running: 2, oldest_due_job_ms: 125_000 },
  };
}

export interface MetricsEngineOptions {
  /** The engine's own `VITRAL_METRICS_TOKEN`. `null`: `/metrics` is 404, like an engine without one. */
  engineToken?: string | null;
  /** Replace the snapshot body (a string is sent as is). */
  body?: unknown;
}

export function metricsEngine(options: MetricsEngineOptions = {}) {
  const engineToken = options.engineToken === undefined ? METRICS_TOKEN : options.engineToken;
  let resets = 0;
  const engine = mockEngine((request) => {
    const url = new URL(request.url);
    const auth = request.headers.get("authorization");
    if (url.pathname === "/metrics") {
      // The route only has GET and POST: any other method is an empty 405, before the token check.
      if (request.method !== "GET" && request.method !== "POST") return new Response(null, { status: 405, headers: { allow: "GET,HEAD,POST" } });
      if (engineToken === null) return new Response(null, { status: 404 });
      if (auth !== `Bearer ${engineToken}`) return new Response(null, { status: 401 });
      if (request.method === "POST") {
        resets += 1;
        return new Response(null, { status: 204 });
      }
      const body = options.body === undefined ? metricsSnapshot() : options.body;
      return new Response(typeof body === "string" ? body : JSON.stringify(body), { headers: { "content-type": "application/json" } });
    }
    const admin: Record<string, unknown> = {
      "/admin/data/tables": { tables: [], skipped: [], serverTime: "2026-12-01T00:00:00Z" },
      "/admin/env": { vars: [] },
      "/admin/keys": { keys: [] },
      "/admin/admin-keys": { keys: [] },
      "/admin/sql-readers": { readers: [], hardening: { status: "ok", missing: [] } },
      "/admin/logs": { logs: [] },
    };
    // Unknown routes are an empty 404, as in the engine (axum's fallback).
    if (!(url.pathname in admin)) return new Response(null, { status: 404 });
    // `admin::allowed`: a wrong admin token is an empty 401 with `WWW-Authenticate: Bearer`.
    if (auth !== `Bearer ${ADMIN_TOKEN}`) return new Response(null, { status: 401, headers: { "www-authenticate": "Bearer" } });
    return engineJson(200, admin[url.pathname]);
  });
  return {
    ...engine,
    get resets() {
      return resets;
    },
  };
}
