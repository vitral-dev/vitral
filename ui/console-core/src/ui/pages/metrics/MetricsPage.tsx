import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import type { FetchLike } from "../../../client/http";
import {
  createMetricsClient,
  METRICS_HISTOGRAM_KEYS,
  MetricsRequestError,
  type MetricsAlerts,
  type MetricsClient,
  type MetricsCpu,
  type MetricsHistogramRow,
  type MetricsJobs,
  type MetricsLimits,
  type MetricsPressure,
  type MetricsSnapshot,
  type MetricsTenants,
} from "../../../client/metrics";
import type { ConsoleModule, ModuleRenderContext } from "../../../registry";
import { useConsoleRuntime } from "../../shell/runtime";

/** Auto-refresh period when it is turned on. */
export const DEFAULT_METRICS_REFRESH_MS = 15_000;

export interface MetricsPageOptions {
  /** Same-origin proxy prefix. Default `/api/engine`. */
  engineBase?: string;
  /** Transport for the default client (tests). */
  fetch?: FetchLike;
  /** Replace the metrics client (tests, or a host with its own transport). */
  client?: MetricsClient;
  /** Auto-refresh period in milliseconds. Default 15 s. Auto-refresh starts off. */
  refreshIntervalMs?: number;
}

export interface MetricsPageProps extends MetricsPageOptions {
  context: ModuleRenderContext;
}

/** Histograms shown in the main latency table; the rest are under "More histograms". */
const MAIN_HISTOGRAMS = new Set(["mutation_total", "isolate_exec", "isolate_wait", "db_acquire", "tx_hold", "commit_lock_wait", "delivery"]);

const HISTOGRAM_LABELS: Record<(typeof METRICS_HISTOGRAM_KEYS)[number], string> = {
  mutation_total: "Mutation, end to end",
  isolate_exec: "Function execution",
  isolate_wait: "Wait for an isolate",
  db_acquire: "Database connection",
  tx_hold: "Transaction held",
  commit_lock_wait: "Commit lock wait",
  commit_lock_hold: "Commit lock held",
  delivery: "Commit to delivery",
  drain: "Fan-out pass",
  job_lane_wait: "Job lane wait",
  settle_wait: "Settle wait",
  seq_pass: "Sequencer pass",
  seq: "Sequencer step",
  isolate_reset: "Isolate cleanup",
  isolate_new: "New isolate",
};

/**
 * A read-only dashboard of the engine's `GET /metrics` snapshot. The console
 * server adds the metrics token; this page never sees it. There is no reset
 * here: that call is not allowed through the console.
 */
export function MetricsPage({ engineBase, fetch: transport, client, refreshIntervalMs }: MetricsPageProps) {
  const runtime = useConsoleRuntime();
  const metrics = useMemo(
    () => client ?? createMetricsClient({ base: engineBase, fetch: transport, onUnauthorized: () => runtime.onUnauthorized() }),
    [client, engineBase, transport, runtime],
  );
  const interval = Math.max(1000, refreshIntervalMs ?? DEFAULT_METRICS_REFRESH_MS);

  const [snapshot, setSnapshot] = useState<MetricsSnapshot | null>(null);
  const [error, setError] = useState<unknown>(null);
  const [loading, setLoading] = useState(true);
  const [updatedAt, setUpdatedAt] = useState<Date | null>(null);
  const [auto, setAuto] = useState(false);
  const inFlight = useRef<AbortController | null>(null);

  const load = useCallback(() => {
    // One request at a time: a slow engine is not asked again until it answers.
    if (inFlight.current) return;
    const controller = new AbortController();
    inFlight.current = controller;
    setLoading(true);
    metrics.snapshot(controller.signal).then(
      (next) => {
        if (controller.signal.aborted) return;
        inFlight.current = null;
        setSnapshot(next);
        setError(null);
        setUpdatedAt(new Date());
        setLoading(false);
      },
      (failure: unknown) => {
        if (controller.signal.aborted) return;
        inFlight.current = null;
        setError(failure);
        setLoading(false);
      },
    );
  }, [metrics]);

  useEffect(() => {
    load();
    return () => {
      inFlight.current?.abort();
      inFlight.current = null;
    };
  }, [load]);

  useEffect(() => {
    if (!auto) return;
    const timer = setInterval(() => {
      if (typeof document !== "undefined" && document.visibilityState === "hidden") return;
      load();
    }, interval);
    return () => clearInterval(timer);
  }, [auto, interval, load]);

  const seconds = Math.round(interval / 1000);

  return (
    <div className="vc-page vc-page-metrics">
      <header className="vc-keys-head">
        <h1>Metrics</h1>
        <p className="vc-hint">
          A read-only snapshot of the engine process: the job queue, CPU pressure, limits, alerts, the busiest tenants, counters, and
          latency. Numbers count from the process start. With several engine processes, each one reports its own.
        </p>
        <div className="vc-metrics-toolbar">
          <button type="button" className="vc-button" disabled={loading} onClick={load}>
            Refresh
          </button>
          <label className="vc-metrics-auto">
            <input type="checkbox" checked={auto} onChange={(event) => setAuto(event.target.checked)} />
            Auto-refresh every {seconds} s
          </label>
          <p className="vc-keys-status" role="status" aria-live="polite">
            {loading ? "Loading…" : updatedAt ? `Updated at ${updatedAt.toLocaleTimeString("en-GB")}` : ""}
          </p>
        </div>
      </header>

      {error !== null && <MetricsError error={error} stale={snapshot !== null} />}

      {snapshot === null ? (
        loading && error === null ? <p className="vc-keys-empty">Loading…</p> : null
      ) : (
        <>
          <div className="vc-metrics-overview">
            <JobsSection jobs={snapshot.jobs} />
            <PressureSection pressure={snapshot.pressure} cpu={snapshot.cpu} />
          </div>
          <AlertsSection alerts={snapshot.alerts} />
          <LatencySection rows={snapshot.histograms} />
          <TenantsSection tenants={snapshot.tenants} />
          <LimitsSection limits={snapshot.limits} />
          <CountersSection counters={snapshot.counters} />
        </>
      )}
    </div>
  );
}

function Section({ id, title, children, hint }: { id: string; title: string; hint?: ReactNode; children: ReactNode }) {
  return (
    <section className="vc-keys-section vc-metrics-section" aria-labelledby={id}>
      <h2 id={id}>{title}</h2>
      {hint && <p className="vc-hint">{hint}</p>}
      {children}
    </section>
  );
}

function Stats({ label, items }: { label: string; items: [string, ReactNode][] }) {
  return (
    <dl className="vc-metrics-stats" aria-label={label}>
      {items.map(([name, value]) => (
        <div key={name} className="vc-metrics-stat">
          <dt>{name}</dt>
          <dd>{value}</dd>
        </div>
      ))}
    </dl>
  );
}

function Missing() {
  return <span className="vc-keys-none">not reported</span>;
}

function JobsSection({ jobs }: { jobs: MetricsJobs | null }) {
  return (
    <Section id="vc-metrics-jobs" title="Job queue">
      {jobs === null ? (
        <p className="vc-keys-empty">The engine did not report the job queue.</p>
      ) : jobs.error !== null ? (
        <div className="vc-keys-error" role="alert">
          <p className="vc-keys-error-title">The engine could not read the job queue.</p>
          <pre className="vc-keys-error-detail">{jobs.error}</pre>
        </div>
      ) : (
        <Stats
          label="Job queue"
          items={[
            ["Pending", count(jobs.pending)],
            ["Due now", count(jobs.due)],
            ["Running", count(jobs.running)],
            ["Oldest due job waiting", jobs.oldestDueMs === null ? <Missing /> : age(jobs.oldestDueMs)],
          ]}
        />
      )}
    </Section>
  );
}

function PressureSection({ pressure, cpu }: { pressure: MetricsPressure | null; cpu: MetricsCpu | null }) {
  const areas = cpu?.areas.filter((area) => area.ns > 0) ?? [];
  return (
    <Section id="vc-metrics-pressure" title="Pressure and CPU">
      {pressure === null && cpu === null ? (
        <p className="vc-keys-empty">The engine did not report CPU or pressure.</p>
      ) : (
        <>
          <Stats
            label="Pressure and CPU"
            items={[
              ["CPU (share of all cores)", pressure?.cpu == null ? <Missing /> : percent(pressure.cpu)],
              ["Waiting for an isolate", count(pressure?.waiting ?? null)],
              ["Process CPU time", cpu?.processNs == null ? <Missing /> : duration(cpu.processNs / 1e6)],
            ]}
          />
          {areas.length > 0 && (
            <details className="vc-metrics-more">
              <summary>CPU by area</summary>
              <div className="vc-keys-table-wrap">
                <table className="vc-keys-table vc-metrics-table" aria-label="CPU by area">
                  <thead>
                    <tr>
                      <th scope="col">Area</th>
                      <th scope="col">CPU time</th>
                      <th scope="col">Count</th>
                    </tr>
                  </thead>
                  <tbody>
                    {areas.map((area) => (
                      <tr key={area.name}>
                        <td className="vc-keys-mono">{area.name}</td>
                        <td className="vc-metrics-num">{duration(area.ns / 1e6)}</td>
                        <td className="vc-metrics-num">{count(area.count)}</td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            </details>
          )}
        </>
      )}
    </Section>
  );
}

function AlertsSection({ alerts }: { alerts: MetricsAlerts | null }) {
  if (alerts === null) {
    return (
      <Section id="vc-metrics-alerts" title="Alerts">
        <p className="vc-keys-empty">The engine did not report alerts.</p>
      </Section>
    );
  }
  if (!alerts.enabled) {
    return (
      <Section id="vc-metrics-alerts" title="Alerts">
        <p className="vc-keys-empty">
          Alerts are off on the engine. See <code>docs/operations/alerts.md</code> to turn them on.
        </p>
      </Section>
    );
  }
  return (
    <Section id="vc-metrics-alerts" title="Alerts">
      {alerts.firing.length === 0 ? (
        <p className="vc-keys-empty">No alerts firing.</p>
      ) : (
        <div className="vc-keys-table-wrap">
          <table className="vc-keys-table vc-metrics-table" aria-label="Firing alerts">
            <thead>
              <tr>
                <th scope="col">Rule</th>
                <th scope="col">Tenant</th>
                <th scope="col">Value</th>
                <th scope="col">Firing for</th>
              </tr>
            </thead>
            <tbody>
              {alerts.firing.map((alert, index) => (
                <tr key={`${alert.rule}:${alert.tenant ?? ""}:${index}`} className="vc-metrics-firing">
                  <td className="vc-keys-mono">{alert.rule}</td>
                  <td className="vc-keys-mono">{alert.tenant ?? <span className="vc-keys-none">deployment</span>}</td>
                  <td className="vc-metrics-num">{alert.value === null ? "—" : typeof alert.value === "number" ? decimal(alert.value) : alert.value}</td>
                  <td className="vc-metrics-num">{alert.firingSecs === null ? "—" : age(alert.firingSecs * 1000)}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
      <Stats
        label="Alert delivery"
        items={[
          ["Notifiers", alerts.notifiers.length > 0 ? alerts.notifiers.join(", ") : <span className="vc-keys-none">none</span>],
          ["Evaluated every", alerts.intervalSecs === null ? <Missing /> : `${count(alerts.intervalSecs)} s`],
          ["Last evaluation", alerts.lastEval ?? <span className="vc-keys-none">not yet</span>],
          ["Sent", count(alerts.sent)],
          ["Send errors", count(alerts.sendErrors)],
        ]}
      />
      {alerts.lastError !== null && (
        <div className="vc-keys-error" role="note" aria-label="Last alert delivery error">
          <p className="vc-keys-error-title">Last delivery error</p>
          <pre className="vc-keys-error-detail">{alerts.lastError}</pre>
        </div>
      )}
    </Section>
  );
}

function LatencySection({ rows }: { rows: MetricsHistogramRow[] }) {
  const [showEmpty, setShowEmpty] = useState(false);
  const visible = showEmpty ? rows : rows.filter((row) => row.histogram.count > 0);
  const main = visible.filter((row) => MAIN_HISTOGRAMS.has(row.key));
  const more = visible.filter((row) => !MAIN_HISTOGRAMS.has(row.key));
  const hidden = rows.length - visible.length;
  return (
    <Section
      id="vc-metrics-latency"
      title="Latency"
      hint="Quantiles are the upper bound of a histogram bucket, so p99 can be above the maximum. Path is who did the work: client calls, the subscription fan-out, or jobs."
    >
      <label className="vc-metrics-auto">
        <input type="checkbox" checked={showEmpty} onChange={(event) => setShowEmpty(event.target.checked)} />
        Show histograms with no samples{hidden > 0 && !showEmpty ? ` (${hidden} hidden)` : ""}
      </label>
      {rows.length === 0 ? (
        <p className="vc-keys-empty">The engine did not report any histogram.</p>
      ) : visible.length === 0 ? (
        <p className="vc-keys-empty">No samples yet. Latency shows up after the engine serves calls.</p>
      ) : (
        <>
          {main.length > 0 && <HistogramTable label="Latency" rows={main} />}
          {more.length > 0 && (
            <details className="vc-metrics-more">
              <summary>More histograms ({more.length})</summary>
              <HistogramTable label="More histograms" rows={more} />
            </details>
          )}
        </>
      )}
    </Section>
  );
}

function HistogramTable({ label, rows }: { label: string; rows: MetricsHistogramRow[] }) {
  return (
    <div className="vc-keys-table-wrap">
      <table className="vc-keys-table vc-metrics-table" aria-label={label}>
        <thead>
          <tr>
            <th scope="col">Measure</th>
            <th scope="col">Path</th>
            <th scope="col">Count</th>
            <th scope="col">p50</th>
            <th scope="col">p90</th>
            <th scope="col">p99</th>
            <th scope="col">Max</th>
          </tr>
        </thead>
        <tbody>
          {rows.map((row) => {
            const empty = row.histogram.count === 0;
            return (
              <tr key={`${row.key}/${row.part ?? ""}`} data-histogram={row.part ? `${row.key}.${row.part}` : row.key}>
                <td>
                  {histogramLabel(row.key)} <span className="vc-metrics-key">{row.key}</span>
                </td>
                <td className="vc-keys-mono">{row.part ?? <span className="vc-keys-none">all</span>}</td>
                <td className="vc-metrics-num">{count(row.histogram.count)}</td>
                <td className="vc-metrics-num">{empty ? "—" : millis(row.histogram.p50Ms)}</td>
                <td className="vc-metrics-num">{empty ? "—" : millis(row.histogram.p90Ms)}</td>
                <td className="vc-metrics-num">{empty ? "—" : millis(row.histogram.p99Ms)}</td>
                <td className="vc-metrics-num">{empty ? "—" : millis(row.histogram.maxMs)}</td>
              </tr>
            );
          })}
        </tbody>
      </table>
    </div>
  );
}

function TenantsSection({ tenants }: { tenants: MetricsTenants | null }) {
  return (
    <Section
      id="vc-metrics-tenants"
      title="Busiest tenants"
      hint={
        <>
          The tenants with the most call time. <code>(otros)</code> groups tenants past the tracking cap or with ids longer than 64
          bytes; <code>(no tenant)</code> counts calls without a tenant.
        </>
      }
    >
      {tenants === null ? (
        <p className="vc-keys-empty">The engine did not report tenants.</p>
      ) : (
        <>
          <p className="vc-keys-status">Tenants tracked: {count(tenants.tracked)}</p>
          {tenants.top.length === 0 ? (
            <p className="vc-keys-empty">No tenant calls yet.</p>
          ) : (
            <div className="vc-keys-table-wrap">
              <table className="vc-keys-table vc-metrics-table" aria-label="Busiest tenants">
                <thead>
                  <tr>
                    <th scope="col">Tenant</th>
                    <th scope="col">Calls</th>
                    <th scope="col">Errors</th>
                    <th scope="col">Busy time</th>
                    <th scope="col">Queries</th>
                    <th scope="col">Mutations</th>
                    <th scope="col">Subscribes</th>
                    <th scope="col">HTTP</th>
                    <th scope="col">Subscriptions</th>
                    <th scope="col">Connections</th>
                    <th scope="col">Limited</th>
                  </tr>
                </thead>
                <tbody>
                  {tenants.top.map((tenant) => {
                    const limited = Object.entries(tenant.limited);
                    return (
                      <tr key={tenant.tenant} data-tenant={tenant.tenant}>
                        <td className="vc-keys-mono">{tenant.tenant}</td>
                        <td className="vc-metrics-num">{count(tenant.calls)}</td>
                        <td className="vc-metrics-num">{count(tenant.errors)}</td>
                        <td className="vc-metrics-num">{tenant.busyMs === null ? "—" : duration(tenant.busyMs)}</td>
                        <td className="vc-metrics-num">{count(tenant.byClass.query ?? null)}</td>
                        <td className="vc-metrics-num">{count(tenant.byClass.mutation ?? null)}</td>
                        <td className="vc-metrics-num">{count(tenant.byClass.subscribe ?? null)}</td>
                        <td className="vc-metrics-num">{count(tenant.byClass.http ?? null)}</td>
                        <td className="vc-metrics-num">{count(tenant.subscriptions)}</td>
                        <td className="vc-metrics-num">{count(tenant.connections)}</td>
                        <td className="vc-keys-mono">
                          {limited.length === 0 ? (
                            <span className="vc-keys-none">none</span>
                          ) : (
                            limited.map(([kind, times]) => `${kind}: ${count(times)}`).join(", ")
                          )}
                        </td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
          )}
        </>
      )}
    </Section>
  );
}

function LimitsSection({ limits }: { limits: MetricsLimits | null }) {
  return (
    <Section id="vc-metrics-limits" title="Limits" hint={<>Per-tenant limits from <code>limits.json</code>.</>}>
      {limits === null ? (
        <p className="vc-keys-empty">The engine did not report limits.</p>
      ) : (
        <>
          <Stats
            label="Limits"
            items={[
              ["Enforced", limits.enabled === null ? <Missing /> : limits.enabled ? "yes" : "no"],
              ["Tenants with their own limits", count(limits.overrides)],
            ]}
          />
          {limits.defaults.length > 0 && (
            <details className="vc-metrics-more">
              <summary>Default limits per tenant</summary>
              <dl className="vc-metrics-stats" aria-label="Default limits per tenant">
                {limits.defaults.map(([name, value]) => (
                  <div key={name} className="vc-metrics-stat">
                    <dt className="vc-keys-mono">{name}</dt>
                    <dd>{typeof value === "number" ? decimal(value) : String(value)}</dd>
                  </div>
                ))}
              </dl>
            </details>
          )}
        </>
      )}
    </Section>
  );
}

function CountersSection({ counters }: { counters: [string, number][] }) {
  const [showZero, setShowZero] = useState(false);
  const visible = showZero ? counters : counters.filter(([, value]) => value !== 0);
  const hidden = counters.length - visible.length;
  return (
    <Section id="vc-metrics-counters" title="Counters">
      {counters.length === 0 ? (
        <p className="vc-keys-empty">The engine did not report counters.</p>
      ) : (
        <>
          <label className="vc-metrics-auto">
            <input type="checkbox" checked={showZero} onChange={(event) => setShowZero(event.target.checked)} />
            Show counters at zero{hidden > 0 && !showZero ? ` (${hidden} hidden)` : ""}
          </label>
          {visible.length === 0 ? (
            <p className="vc-keys-empty">Every counter is at zero.</p>
          ) : (
            <div className="vc-keys-table-wrap">
              <table className="vc-keys-table vc-metrics-table vc-metrics-counters" aria-label="Counters">
                <thead>
                  <tr>
                    <th scope="col">Counter</th>
                    <th scope="col">Value</th>
                  </tr>
                </thead>
                <tbody>
                  {visible.map(([name, value]) => (
                    <tr key={name} data-counter={name}>
                      <td className="vc-keys-mono">{name}</td>
                      <td className="vc-metrics-num">{count(value)}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          )}
        </>
      )}
    </Section>
  );
}

function MetricsError({ error, stale }: { error: unknown; stale: boolean }) {
  const { title, detail, setup } = describeError(error);
  return (
    <div className="vc-keys-error" role="alert">
      <p className="vc-keys-error-title">{title}</p>
      {setup && <p className="vc-keys-error-reason">{setup}</p>}
      {stale && <p className="vc-keys-error-reason">The numbers below are from the last successful refresh.</p>}
      {detail && <pre className="vc-keys-error-detail">{detail}</pre>}
    </div>
  );
}

const SETUP =
  "The console reads the engine's metrics with its own copy of VITRAL_METRICS_TOKEN (16 or more characters). Set the same value on the engine and on the console, then restart both. The browser never receives this token.";

/** A short English reason, plus the console's or engine's text exactly as it returned it. */
function describeError(error: unknown): { title: string; detail: string | null; setup: string | null } {
  if (!(error instanceof MetricsRequestError)) return { title: "Something went wrong.", detail: null, setup: null };
  switch (error.kind) {
    case "not_configured":
      return { title: "Metrics are not configured on this console.", detail: error.detail, setup: SETUP };
    case "disabled":
      return { title: "The engine does not serve metrics.", detail: error.detail, setup: SETUP };
    case "token_rejected":
      return { title: "The engine rejected the console's metrics token.", detail: error.detail, setup: SETUP };
    case "network":
      return { title: "The console server did not answer. Check that it is running and try again.", detail: null, setup: null };
    case "unauthorized":
      return { title: "Your session ended. Sign in again.", detail: null, setup: null };
    case "unreachable":
      return { title: "The console cannot reach the engine.", detail: error.detail, setup: null };
    case "malformed":
      return { title: "The engine sent a response the console does not understand.", detail: null, setup: null };
    case "engine":
      return { title: `The engine answered HTTP ${error.status ?? "error"}.`, detail: error.detail, setup: null };
  }
}

function histogramLabel(key: string): string {
  return (HISTOGRAM_LABELS as Record<string, string>)[key] ?? key;
}

const INTEGER = new Intl.NumberFormat("en-US", { maximumFractionDigits: 0 });
const DECIMAL = new Intl.NumberFormat("en-US", { maximumFractionDigits: 3 });

function count(value: number | null): string {
  return value === null ? "—" : INTEGER.format(value);
}

function decimal(value: number): string {
  return DECIMAL.format(value);
}

function percent(share: number): string {
  const value = share * 100;
  return `${value < 10 ? value.toFixed(1) : value.toFixed(0)} %`;
}

/** A latency in milliseconds: `0.42 ms`, `12.5 ms`, `1.25 s`. */
function millis(ms: number | null): string {
  if (ms === null) return "—";
  if (ms < 1) return `${ms.toFixed(2)} ms`;
  if (ms < 100) return `${ms.toFixed(1)} ms`;
  if (ms < 1000) return `${ms.toFixed(0)} ms`;
  return `${(ms / 1000).toFixed(2)} s`;
}

/** A total time in milliseconds: `850 ms`, `12.3 s`, `4 min 5 s`, `2 h 10 min`. */
function duration(ms: number): string {
  if (ms < 1000) return `${ms.toFixed(0)} ms`;
  return age(ms, true);
}

/** An age in milliseconds: `0 s`, `42 s`, `3 min 5 s`, `2 h 10 min`, `3 d 4 h`. */
function age(ms: number, fractional = false): string {
  const seconds = ms / 1000;
  if (seconds < 60) return fractional ? `${seconds.toFixed(1)} s` : `${Math.floor(seconds)} s`;
  const whole = Math.floor(seconds);
  const minutes = Math.floor(whole / 60);
  if (minutes < 60) return `${minutes} min ${whole % 60} s`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `${hours} h ${minutes % 60} min`;
  return `${Math.floor(hours / 24)} d ${hours % 24} h`;
}

/** The `metrics` capability, mounted at `/metrics`. */
export function metricsModule(options: MetricsPageOptions = {}): ConsoleModule {
  return {
    id: "metrics",
    title: "Metrics",
    path: "/metrics",
    render: (context) => <MetricsPage context={context} {...options} />,
  };
}
