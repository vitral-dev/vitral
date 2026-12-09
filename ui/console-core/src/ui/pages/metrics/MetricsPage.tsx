import { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import type { FetchLike } from "../../../client/http";
import {
  createMetricsClient,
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
import { en } from "../../../i18n/en";
import { format, plural, rich, SectionMessages, useConsoleLocale, useConsoleMessages } from "../../../i18n/context";
import type { ConsoleMessages, DeepPartial, MetricsMessages } from "../../../i18n/messages";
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
  /** Text for this page only, over the `metrics` section of `ConsoleMessagesProvider`. */
  messages?: DeepPartial<MetricsMessages>;
  /**
   * Show only this tenant's row in Busiest tenants and only its firing
   * alerts, and mark the other sections as engine-wide. The snapshot itself
   * is the engine's; the host's server decides who may read it.
   */
  tenant?: string;
}

export interface MetricsPageProps extends MetricsPageOptions {
  context: ModuleRenderContext;
}

/** Histograms shown in the main latency table; the rest are under "More histograms". */
const MAIN_HISTOGRAMS = new Set(["mutation_total", "isolate_exec", "isolate_wait", "db_acquire", "tx_hold", "commit_lock_wait", "delivery"]);

/**
 * A read-only dashboard of the engine's `GET /metrics` snapshot. The console
 * server adds the metrics token; this page never sees it. There is no reset
 * here: that call is not allowed through the console.
 */
export function MetricsPage({ messages, ...props }: MetricsPageProps) {
  return (
    <SectionMessages section="metrics" messages={messages}>
      <MetricsView {...props} />
    </SectionMessages>
  );
}

function MetricsView({ engineBase, fetch: transport, client, refreshIntervalMs, tenant }: MetricsPageProps) {
  const t = useConsoleMessages();
  const m = t.metrics;
  const f = useMetricsFormat();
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
        <h1>{m.title}</h1>
        <p className="vc-hint">{rich(m.intro)}</p>
        {tenant !== undefined && (
          <p className="vc-hint vc-metrics-tenant-scope" role="note">
            {rich(m.tenantScope, { tenant })}
          </p>
        )}
        <div className="vc-metrics-toolbar">
          <button type="button" className="vc-button" disabled={loading} onClick={load}>
            {t.common.refresh}
          </button>
          <label className="vc-metrics-auto">
            <input type="checkbox" checked={auto} onChange={(event) => setAuto(event.target.checked)} />
            {rich(m.autoRefresh, { seconds: f.integer(seconds) })}
          </label>
          <p className="vc-keys-status" role="status" aria-live="polite">
            {loading ? t.common.loading : updatedAt ? format(m.updatedAt, { time: f.time(updatedAt) }) : ""}
          </p>
        </div>
      </header>

      {error !== null && <MetricsError error={error} stale={snapshot !== null} />}

      {snapshot === null ? (
        loading && error === null ? <p className="vc-keys-empty">{t.common.loading}</p> : null
      ) : (
        <>
          <EngineWideContext.Provider value={tenant !== undefined}>
            <div className="vc-metrics-overview">
              <JobsSection jobs={snapshot.jobs} />
              <PressureSection pressure={snapshot.pressure} cpu={snapshot.cpu} />
            </div>
            <AlertsSection alerts={snapshot.alerts} tenant={tenant} />
            <LatencySection rows={snapshot.histograms} />
            <TenantsSection tenants={snapshot.tenants} tenant={tenant} />
            <LimitsSection limits={snapshot.limits} />
            <CountersSection counters={snapshot.counters} />
          </EngineWideContext.Provider>
        </>
      )}
    </div>
  );
}

/** `true` when the page shows one tenant: sections that cover every tenant say so. */
const EngineWideContext = createContext(false);

function Section({
  id,
  title,
  children,
  hint,
  scoped = false,
}: {
  id: string;
  title: string;
  hint?: ReactNode;
  /** The section already shows only the page's tenant: no engine-wide label. */
  scoped?: boolean;
  children: ReactNode;
}) {
  const engineWide = useContext(EngineWideContext) && !scoped;
  const m = useConsoleMessages().metrics;
  return (
    <section className="vc-keys-section vc-metrics-section" aria-labelledby={id} data-engine-wide={engineWide ? "true" : undefined}>
      <h2 id={id}>{title}</h2>
      {engineWide && <p className="vc-keys-badge vc-metrics-engine-wide">{m.engineWide}</p>}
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
  return <span className="vc-keys-none">{useConsoleMessages().metrics.notReported}</span>;
}

function JobsSection({ jobs }: { jobs: MetricsJobs | null }) {
  const m = useConsoleMessages().metrics.jobs;
  const { count, age } = useMetricsFormat();
  return (
    <Section id="vc-metrics-jobs" title={m.title}>
      {jobs === null ? (
        <p className="vc-keys-empty">{m.missing}</p>
      ) : jobs.error !== null ? (
        <div className="vc-keys-error" role="alert">
          <p className="vc-keys-error-title">{m.failed}</p>
          <pre className="vc-keys-error-detail">{jobs.error}</pre>
        </div>
      ) : (
        <Stats
          label={m.title}
          items={[
            [m.pending, count(jobs.pending)],
            [m.due, count(jobs.due)],
            [m.running, count(jobs.running)],
            [m.oldestDue, jobs.oldestDueMs === null ? <Missing /> : age(jobs.oldestDueMs)],
          ]}
        />
      )}
    </Section>
  );
}

function PressureSection({ pressure, cpu }: { pressure: MetricsPressure | null; cpu: MetricsCpu | null }) {
  const m = useConsoleMessages().metrics.pressure;
  const { count, percent, duration } = useMetricsFormat();
  const areas = cpu?.areas.filter((area) => area.ns > 0) ?? [];
  return (
    <Section id="vc-metrics-pressure" title={m.title}>
      {pressure === null && cpu === null ? (
        <p className="vc-keys-empty">{m.missing}</p>
      ) : (
        <>
          <Stats
            label={m.title}
            items={[
              [m.cpu, pressure?.cpu == null ? <Missing /> : percent(pressure.cpu)],
              [m.waiting, count(pressure?.waiting ?? null)],
              [m.processCpu, cpu?.processNs == null ? <Missing /> : duration(cpu.processNs / 1e6)],
            ]}
          />
          {areas.length > 0 && (
            <details className="vc-metrics-more">
              <summary>{m.byArea}</summary>
              <div className="vc-keys-table-wrap">
                <table className="vc-keys-table vc-metrics-table" aria-label={m.byArea}>
                  <thead>
                    <tr>
                      <th scope="col">{m.area}</th>
                      <th scope="col">{m.cpuTime}</th>
                      <th scope="col">{m.count}</th>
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

function AlertsSection({ alerts, tenant }: { alerts: MetricsAlerts | null; tenant: string | undefined }) {
  const t = useConsoleMessages().metrics;
  const m = t.alerts;
  const { count, decimal, age } = useMetricsFormat();
  if (alerts === null) {
    return (
      <Section id="vc-metrics-alerts" title={m.title}>
        <p className="vc-keys-empty">{m.missing}</p>
      </Section>
    );
  }
  if (!alerts.enabled) {
    return (
      <Section id="vc-metrics-alerts" title={m.title}>
        <p className="vc-keys-empty">{rich(m.off)}</p>
      </Section>
    );
  }
  const firing = tenant === undefined ? alerts.firing : alerts.firing.filter((alert) => alert.tenant === tenant);
  return (
    <Section id="vc-metrics-alerts" title={m.title} scoped>
      {firing.length === 0 ? (
        <p className="vc-keys-empty">{tenant === undefined ? m.noneFiring : format(m.noneFiringTenant, { tenant })}</p>
      ) : (
        <div className="vc-keys-table-wrap">
          <table className="vc-keys-table vc-metrics-table" aria-label={m.firingLabel}>
            <thead>
              <tr>
                <th scope="col">{m.rule}</th>
                <th scope="col">{m.tenant}</th>
                <th scope="col">{m.value}</th>
                <th scope="col">{m.firingFor}</th>
              </tr>
            </thead>
            <tbody>
              {firing.map((alert, index) => (
                <tr key={`${alert.rule}:${alert.tenant ?? ""}:${index}`} className="vc-metrics-firing">
                  <td className="vc-keys-mono">{alert.rule}</td>
                  <td className="vc-keys-mono">{alert.tenant ?? <span className="vc-keys-none">{m.deployment}</span>}</td>
                  <td className="vc-metrics-num">{alert.value === null ? "—" : typeof alert.value === "number" ? decimal(alert.value) : alert.value}</td>
                  <td className="vc-metrics-num">{alert.firingSecs === null ? "—" : age(alert.firingSecs * 1000)}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
      {tenant !== undefined && <p className="vc-keys-badge vc-metrics-engine-wide">{t.engineWide}</p>}
      <Stats
        label={m.deliveryLabel}
        items={[
          [m.notifiers, alerts.notifiers.length > 0 ? alerts.notifiers.join(", ") : <span className="vc-keys-none">{t.none}</span>],
          [m.interval, alerts.intervalSecs === null ? <Missing /> : format(t.units.seconds, { value: count(alerts.intervalSecs) })],
          [m.lastEval, alerts.lastEval ?? <span className="vc-keys-none">{m.notYet}</span>],
          [m.sent, count(alerts.sent)],
          [m.sendErrors, count(alerts.sendErrors)],
        ]}
      />
      {alerts.lastError !== null && (
        <div className="vc-keys-error" role="note" aria-label={m.lastErrorLabel}>
          <p className="vc-keys-error-title">{m.lastError}</p>
          <pre className="vc-keys-error-detail">{alerts.lastError}</pre>
        </div>
      )}
    </Section>
  );
}

function LatencySection({ rows }: { rows: MetricsHistogramRow[] }) {
  const m = useConsoleMessages().metrics.latency;
  const [showEmpty, setShowEmpty] = useState(false);
  const visible = showEmpty ? rows : rows.filter((row) => row.histogram.count > 0);
  const main = visible.filter((row) => MAIN_HISTOGRAMS.has(row.key));
  const more = visible.filter((row) => !MAIN_HISTOGRAMS.has(row.key));
  const hidden = rows.length - visible.length;
  return (
    <Section
      id="vc-metrics-latency"
      title={m.title}
      hint={rich(m.hint)}
    >
      <label className="vc-metrics-auto">
        <input type="checkbox" checked={showEmpty} onChange={(event) => setShowEmpty(event.target.checked)} />
        {m.showEmpty}
        {hidden > 0 && !showEmpty ? ` ${plural(hidden, m.hidden)}` : ""}
      </label>
      {rows.length === 0 ? (
        <p className="vc-keys-empty">{m.missing}</p>
      ) : visible.length === 0 ? (
        <p className="vc-keys-empty">{m.noSamples}</p>
      ) : (
        <>
          {main.length > 0 && <HistogramTable label={m.title} rows={main} />}
          {more.length > 0 && (
            <details className="vc-metrics-more">
              <summary>{format(m.more, { count: more.length })}</summary>
              <HistogramTable label={m.moreLabel} rows={more} />
            </details>
          )}
        </>
      )}
    </Section>
  );
}

function HistogramTable({ label, rows }: { label: string; rows: MetricsHistogramRow[] }) {
  const m = useConsoleMessages().metrics.latency;
  const { count, millis } = useMetricsFormat();
  return (
    <div className="vc-keys-table-wrap">
      <table className="vc-keys-table vc-metrics-table" aria-label={label}>
        <thead>
          <tr>
            <th scope="col">{m.measure}</th>
            <th scope="col">{m.path}</th>
            <th scope="col">{m.count}</th>
            <th scope="col">p50</th>
            <th scope="col">p90</th>
            <th scope="col">p99</th>
            <th scope="col">{m.max}</th>
          </tr>
        </thead>
        <tbody>
          {rows.map((row) => {
            const empty = row.histogram.count === 0;
            return (
              <tr key={`${row.key}/${row.part ?? ""}`} data-histogram={row.part ? `${row.key}.${row.part}` : row.key}>
                <td>
                  {histogramLabel(m.histograms, row.key)} <span className="vc-metrics-key">{row.key}</span>
                </td>
                <td className="vc-keys-mono">{row.part ?? <span className="vc-keys-none">{m.allPaths}</span>}</td>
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

function TenantsSection({ tenants, tenant: only }: { tenants: MetricsTenants | null; tenant: string | undefined }) {
  const t = useConsoleMessages().metrics;
  const m = t.tenants;
  const { count, duration } = useMetricsFormat();
  const top = tenants === null ? [] : only === undefined ? tenants.top : tenants.top.filter((row) => row.tenant === only);
  return (
    <Section id="vc-metrics-tenants" title={m.title} hint={only === undefined ? rich(m.hint) : rich(m.hintTenant, { tenant: only })} scoped>
      {tenants === null ? (
        <p className="vc-keys-empty">{m.missing}</p>
      ) : (
        <>
          {only === undefined && <p className="vc-keys-status">{rich(m.tracked, { count: count(tenants.tracked) })}</p>}
          {only !== undefined && top.length === 0 ? (
            <p className="vc-keys-empty vc-metrics-tenant-missing" role="note">
              {format(m.tenantNotReported, { tenant: only })}
            </p>
          ) : top.length === 0 ? (
            <p className="vc-keys-empty">{m.noCalls}</p>
          ) : (
            <div className="vc-keys-table-wrap">
              <table className="vc-keys-table vc-metrics-table" aria-label={m.tableLabel}>
                <thead>
                  <tr>
                    <th scope="col">{m.tenant}</th>
                    <th scope="col">{m.calls}</th>
                    <th scope="col">{m.errors}</th>
                    <th scope="col">{m.busyTime}</th>
                    <th scope="col">{m.queries}</th>
                    <th scope="col">{m.mutations}</th>
                    <th scope="col">{m.subscribes}</th>
                    <th scope="col">{m.http}</th>
                    <th scope="col">{m.subscriptions}</th>
                    <th scope="col">{m.connections}</th>
                    <th scope="col">{m.limited}</th>
                  </tr>
                </thead>
                <tbody>
                  {top.map((tenant) => {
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
                            <span className="vc-keys-none">{t.none}</span>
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
  const m = useConsoleMessages().metrics.limits;
  const { count, decimal } = useMetricsFormat();
  return (
    <Section id="vc-metrics-limits" title={m.title} hint={rich(m.hint)}>
      {limits === null ? (
        <p className="vc-keys-empty">{m.missing}</p>
      ) : (
        <>
          <Stats
            label={m.title}
            items={[
              [m.enforced, limits.enabled === null ? <Missing /> : limits.enabled ? m.yes : m.no],
              [m.overrides, count(limits.overrides)],
            ]}
          />
          {limits.defaults.length > 0 && (
            <details className="vc-metrics-more">
              <summary>{m.defaults}</summary>
              <dl className="vc-metrics-stats" aria-label={m.defaults}>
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
  const m = useConsoleMessages().metrics.counters;
  const { count } = useMetricsFormat();
  const [showZero, setShowZero] = useState(false);
  const visible = showZero ? counters : counters.filter(([, value]) => value !== 0);
  const hidden = counters.length - visible.length;
  return (
    <Section id="vc-metrics-counters" title={m.title}>
      {counters.length === 0 ? (
        <p className="vc-keys-empty">{m.missing}</p>
      ) : (
        <>
          <label className="vc-metrics-auto">
            <input type="checkbox" checked={showZero} onChange={(event) => setShowZero(event.target.checked)} />
            {m.showZero}
            {hidden > 0 && !showZero ? ` ${plural(hidden, m.hidden)}` : ""}
          </label>
          {visible.length === 0 ? (
            <p className="vc-keys-empty">{m.allZero}</p>
          ) : (
            <div className="vc-keys-table-wrap">
              <table className="vc-keys-table vc-metrics-table vc-metrics-counters" aria-label={m.title}>
                <thead>
                  <tr>
                    <th scope="col">{m.counter}</th>
                    <th scope="col">{m.value}</th>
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
  const t = useConsoleMessages();
  const { title, detail, setup } = describeError(t, error);
  return (
    <div className="vc-keys-error" role="alert">
      <p className="vc-keys-error-title">{title}</p>
      {setup && <p className="vc-keys-error-reason">{setup}</p>}
      {stale && <p className="vc-keys-error-reason">{t.metrics.staleData}</p>}
      {detail && <pre className="vc-keys-error-detail">{detail}</pre>}
    </div>
  );
}

/** A short reason from the catalog, plus the console's or engine's text exactly as it returned it. */
function describeError(t: ConsoleMessages, error: unknown): { title: string; detail: string | null; setup: string | null } {
  const common = t.common.errors;
  const m = t.metrics;
  if (!(error instanceof MetricsRequestError)) return { title: common.unknown, detail: null, setup: null };
  switch (error.kind) {
    case "not_configured":
      return { title: m.errors.notConfigured, detail: error.detail, setup: m.setup };
    case "disabled":
      return { title: m.errors.disabled, detail: error.detail, setup: m.setup };
    case "token_rejected":
      return { title: m.errors.tokenRejected, detail: error.detail, setup: m.setup };
    case "network":
      return { title: common.network, detail: null, setup: null };
    case "unauthorized":
      return { title: common.unauthorized, detail: null, setup: null };
    case "unreachable":
      return { title: common.unreachable, detail: error.detail, setup: null };
    case "malformed":
      return { title: common.malformed, detail: null, setup: null };
    case "engine":
      return { title: format(common.engineStatus, { status: error.status ?? common.statusUnknown }), detail: error.detail, setup: null };
  }
}

function histogramLabel(labels: Record<string, string>, key: string): string {
  return Object.prototype.hasOwnProperty.call(labels, key) ? (labels[key] ?? key) : key;
}

interface MetricsFormat {
  integer(value: number): string;
  count(value: number | null): string;
  decimal(value: number): string;
  percent(share: number): string;
  millis(ms: number | null): string;
  duration(ms: number): string;
  age(ms: number, fractional?: boolean): string;
  time(date: Date): string;
}

/**
 * Number and time formats of this page. Without a locale from
 * `ConsoleMessagesProvider`, or with one `Intl` rejects, they are the
 * built-in ones (`en-US` numbers, `en-GB` times, `toFixed` decimals).
 */
function useMetricsFormat(): MetricsFormat {
  const units = useConsoleMessages().metrics.units;
  const locale = useConsoleLocale();
  return useMemo(() => metricsFormat(units, supportedLocale(locale)), [units, locale]);
}

/** `locale` if `Intl` accepts it, else `undefined` (the built-in formats) instead of a render error. */
function supportedLocale(locale: string | undefined): string | undefined {
  if (locale === undefined) return undefined;
  try {
    new Intl.NumberFormat(locale);
    return locale;
  } catch {
    return undefined;
  }
}

function metricsFormat(units: MetricsMessages["units"], locale: string | undefined): MetricsFormat {
  const INTEGER = new Intl.NumberFormat(locale ?? "en-US", { maximumFractionDigits: 0 });
  const DECIMAL = new Intl.NumberFormat(locale ?? "en-US", { maximumFractionDigits: 3 });
  const fixedFormats = new Map<number, Intl.NumberFormat>();
  const fixed = (value: number, digits: number): string => {
    if (locale === undefined) return value.toFixed(digits);
    let formatter = fixedFormats.get(digits);
    if (!formatter) {
      formatter = new Intl.NumberFormat(locale, { minimumFractionDigits: digits, maximumFractionDigits: digits });
      fixedFormats.set(digits, formatter);
    }
    return formatter.format(value);
  };
  const whole = (value: number): string => (locale === undefined ? String(value) : INTEGER.format(value));

  /** An age in milliseconds: `0 s`, `42 s`, `3 min 5 s`, `2 h 10 min`, `3 d 4 h`. */
  const age = (ms: number, fractional = false): string => {
    const seconds = ms / 1000;
    if (seconds < 60) return format(units.seconds, { value: fractional ? fixed(seconds, 1) : whole(Math.floor(seconds)) });
    const total = Math.floor(seconds);
    const minutes = Math.floor(total / 60);
    if (minutes < 60) return format(units.minutesSeconds, { minutes: whole(minutes), seconds: whole(total % 60) });
    const hours = Math.floor(minutes / 60);
    if (hours < 24) return format(units.hoursMinutes, { hours: whole(hours), minutes: whole(minutes % 60) });
    return format(units.daysHours, { days: whole(Math.floor(hours / 24)), hours: whole(hours % 24) });
  };

  return {
    integer: whole,
    count: (value) => (value === null ? "—" : INTEGER.format(value)),
    decimal: (value) => DECIMAL.format(value),
    percent: (share) => {
      const value = share * 100;
      return format(units.percent, { value: fixed(value, value < 10 ? 1 : 0) });
    },
    /** A latency in milliseconds: `0.42 ms`, `12.5 ms`, `1.25 s`. */
    millis: (ms) => {
      if (ms === null) return "—";
      if (ms < 1) return format(units.milliseconds, { value: fixed(ms, 2) });
      if (ms < 100) return format(units.milliseconds, { value: fixed(ms, 1) });
      if (ms < 1000) return format(units.milliseconds, { value: fixed(ms, 0) });
      return format(units.seconds, { value: fixed(ms / 1000, 2) });
    },
    /** A total time in milliseconds: `850 ms`, `12.3 s`, `4 min 5 s`, `2 h 10 min`. */
    duration: (ms) => (ms < 1000 ? format(units.milliseconds, { value: fixed(ms, 0) }) : age(ms, true)),
    age,
    time: (date) => date.toLocaleTimeString(locale ?? "en-GB"),
  };
}

/** The `metrics` capability, mounted at `/metrics`. */
export function metricsModule(options: MetricsPageOptions = {}): ConsoleModule {
  return {
    id: "metrics",
    title: options.messages?.title ?? en.metrics.title,
    path: "/metrics",
    render: (context) => <MetricsPage context={context} {...options} />,
  };
}
