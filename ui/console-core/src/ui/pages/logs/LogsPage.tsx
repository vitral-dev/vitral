import { useEffect, useMemo, useRef, useState, type FormEvent } from "react";
import type { FetchLike } from "../../../client/http";
import {
  createLogsClient,
  LOG_LEVELS,
  LogsRequestError,
  logsParams,
  logsQueryFromSearch,
  type LogEntry,
  type LogsClient,
  type LogsQuery,
} from "../../../client/logs";
import type { ConsoleModule, ModuleRenderContext } from "../../../registry";
import { useConsoleRuntime } from "../../shell/runtime";

/** Rows kept on screen while following. Older ones scroll out. */
export const DEFAULT_MAX_LIVE_ROWS = 5000;

export interface LogsPageOptions {
  /** Same-origin proxy prefix. Default `/api/engine`. */
  engineBase?: string;
  /** Transport for the default client (tests). */
  fetch?: FetchLike;
  /** Replace the logs client (tests, or a host with its own transport). */
  client?: LogsClient;
  /** Rows kept while following. Default 5000. */
  maxLiveRows?: number;
}

export interface LogsPageProps extends LogsPageOptions {
  context: ModuleRenderContext;
}

type LiveState = "off" | "connecting" | "following" | "stopped" | "ended" | "failed";

/**
 * Read-only view of the engine's function logs (`console.*` lines and call
 * failures). Filters live in the URL; `after` pages forward with the
 * engine's own `id` cursor; Live follows new lines over NDJSON.
 */
export function LogsPage({ context, engineBase, fetch: transport, client, maxLiveRows = DEFAULT_MAX_LIVE_ROWS }: LogsPageProps) {
  const runtime = useConsoleRuntime();
  const logs = useMemo(
    () => client ?? createLogsClient({ base: engineBase, fetch: transport, onUnauthorized: () => runtime.onUnauthorized() }),
    [client, engineBase, transport, runtime],
  );
  const { pathname, navigate } = context;
  const query = useMemo(() => logsQueryFromSearch(context.search), [context.search]);
  const queryKey = logsParams(query).toString();

  const [rows, setRows] = useState<LogEntry[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<unknown>(null);
  const [live, setLive] = useState<LiveState>("off");
  const [reload, setReload] = useState(0);
  const following = live === "connecting" || live === "following";
  const followingRef = useRef(following);
  followingRef.current = following;
  const listAbort = useRef<AbortController | null>(null);

  // One page, on a filter change or Refresh. Not while following: the stream owns the rows then.
  useEffect(() => {
    if (followingRef.current) return;
    const controller = new AbortController();
    listAbort.current = controller;
    setLoading(true);
    setError(null);
    logs.list(query, controller.signal).then(
      (next) => {
        if (controller.signal.aborted) return;
        setRows(next);
        setLoading(false);
      },
      (caught: unknown) => {
        if (controller.signal.aborted) return;
        setRows([]);
        setError(caught);
        setLoading(false);
      },
    );
    return () => controller.abort();
    // `query` is derived from `queryKey`, so the key stands in for it.
  }, [logs, queryKey, reload]);

  // Live: the last `limit` rows, then each new line. Turning it off, a filter change, or leaving the page aborts it.
  useEffect(() => {
    if (!following) return;
    listAbort.current?.abort();
    const controller = new AbortController();
    setLive("connecting");
    setRows([]);
    setError(null);
    setLoading(false);
    logs
      .follow(query, {
        signal: controller.signal,
        onOpen: () => setLive("following"),
        onRows: (batch) => setRows((previous) => keepLast([...previous, ...batch], maxLiveRows)),
      })
      .then(
        () => {
          if (!controller.signal.aborted) setLive("ended");
        },
        (caught: unknown) => {
          if (controller.signal.aborted) return;
          setError(caught);
          setLive("failed");
        },
      );
    return () => controller.abort();
  }, [logs, queryKey, following, maxLiveRows]);

  function go(next: LogsQuery, history: "push" | "replace" = "push") {
    const search = logsParams(next).toString();
    const to = `${pathname}${search ? `?${search}` : ""}`;
    if (search === queryKey) setReload((count) => count + 1);
    else navigate(to, { replace: history === "replace" });
  }

  const lastId = rows.at(-1)?.id;
  const paged = query.after !== undefined;
  const busy = loading || following;

  return (
    <div className="vc-page vc-page-logs">
      <header className="vc-logs-head">
        <h1>Logs</h1>
        <p className="vc-hint">Function output from <code>console.*</code> and call failures, as the engine stored it. Read-only.</p>
      </header>

      <FilterForm key={queryKey} query={query} onApply={(next) => go({ ...next, after: undefined })} onReset={() => go({})} />

      <div className="vc-logs-toolbar">
        <button
          type="button"
          className={following ? "vc-button vc-button-primary vc-logs-live" : "vc-button vc-logs-live"}
          aria-pressed={following}
          onClick={() => setLive(following ? "stopped" : "connecting")}
        >
          <span className="vc-logs-live-dot" aria-hidden="true" />
          Live
        </button>
        <button type="button" className="vc-button" disabled={busy} onClick={() => setReload((count) => count + 1)}>
          Refresh
        </button>
        <button
          type="button"
          className="vc-button"
          disabled={busy || lastId === undefined}
          title="Show the lines after the last one on this page"
          onClick={() => lastId !== undefined && go({ ...query, after: String(lastId) })}
        >
          Newer lines
        </button>
        {paged && (
          <button type="button" className="vc-button vc-button-ghost" disabled={following} onClick={() => go({ ...query, after: undefined })}>
            Latest
          </button>
        )}
        <p className="vc-logs-status" role="status" aria-live="polite">
          {statusText(live, rows.length, maxLiveRows, query)}
        </p>
      </div>

      {error !== null && <ErrorNotice error={error} />}

      {loading && rows.length === 0 ? (
        <p className="vc-logs-empty">Loading…</p>
      ) : rows.length === 0 && error === null ? (
        <EmptyNotice query={query} following={following} />
      ) : rows.length > 0 ? (
        <LogTable rows={rows} />
      ) : null}
    </div>
  );
}

function keepLast(rows: LogEntry[], max: number): LogEntry[] {
  return rows.length > max ? rows.slice(rows.length - max) : rows;
}

function statusText(live: LiveState, count: number, max: number, query: LogsQuery): string {
  switch (live) {
    case "connecting":
      return "Live: connecting…";
    case "following":
      return count >= max
        ? `Live: following new lines (showing the latest ${max}).`
        : "Live: following new lines. A line shows up about 2 seconds after it is written.";
    case "stopped":
      return "Live stopped.";
    case "ended":
      return "The live stream ended. Turn Live on again to resume.";
    case "failed":
      return "Live stopped after an error.";
    case "off":
      return query.after !== undefined ? `Lines after #${query.after}.` : "";
  }
}

function FilterForm({ query, onApply, onReset }: { query: LogsQuery; onApply: (next: LogsQuery) => void; onReset: () => void }) {
  const [draft, setDraft] = useState<LogsQuery>(query);
  const [invalid, setInvalid] = useState<string | null>(null);
  const field = (name: keyof LogsQuery) => ({
    value: draft[name] ?? "",
    onChange: (event: { target: { value: string } }) => setDraft((previous) => ({ ...previous, [name]: event.target.value })),
  });

  function submit(event: FormEvent) {
    event.preventDefault();
    const limit = draft.limit?.trim();
    if (limit && !/^\d+$/.test(limit)) {
      setInvalid("Limit is a whole number. The engine keeps it between 1 and 5000.");
      return;
    }
    setInvalid(null);
    onApply(draft);
  }

  return (
    <form className="vc-logs-filters" role="search" aria-label="Log filters" onSubmit={submit}>
      <label className="vc-logs-field">
        <span className="vc-label">Function</span>
        <input className="vc-input" name="function" autoComplete="off" spellCheck={false} placeholder="any" {...field("function")} />
      </label>
      <label className="vc-logs-field">
        <span className="vc-label">Tenant</span>
        <input className="vc-input" name="tenant" autoComplete="off" spellCheck={false} placeholder="any" {...field("tenant")} />
      </label>
      <label className="vc-logs-field vc-logs-field-narrow">
        <span className="vc-label">Level</span>
        <select className="vc-input" name="level" {...field("level")}>
          <option value="">Any level</option>
          {LOG_LEVELS.map((level) => (
            <option key={level} value={level}>
              {level === "error" ? "error" : `${level} and above`}
            </option>
          ))}
        </select>
      </label>
      <label className="vc-logs-field vc-logs-field-narrow">
        <span className="vc-label">Since</span>
        <input className="vc-input" name="since" autoComplete="off" spellCheck={false} placeholder="30m, 2h, 7d" {...field("since")} />
      </label>
      <label className="vc-logs-field vc-logs-field-narrow">
        <span className="vc-label">Limit</span>
        <input className="vc-input" name="limit" inputMode="numeric" autoComplete="off" placeholder="100" {...field("limit")} />
      </label>
      <div className="vc-logs-actions">
        <button type="submit" className="vc-button vc-button-primary">
          Apply
        </button>
        <button type="button" className="vc-button vc-button-ghost" onClick={onReset}>
          Reset
        </button>
      </div>
      {invalid && (
        <p className="vc-error vc-logs-invalid" role="alert">
          {invalid}
        </p>
      )}
      <p className="vc-hint vc-logs-hint">
        A level includes the more severe ones. Since takes <code>30s</code>, <code>30m</code>, <code>2h</code>, <code>7d</code>, or an
        RFC 3339 time.
      </p>
    </form>
  );
}

function LogTable({ rows }: { rows: LogEntry[] }) {
  return (
    <div className="vc-logs-table-wrap">
      <table className="vc-logs-table">
        <thead>
          <tr>
            <th scope="col">Time (UTC)</th>
            <th scope="col">Level</th>
            <th scope="col">Function</th>
            <th scope="col">Kind</th>
            <th scope="col">Tenant</th>
            <th scope="col">Call</th>
            <th scope="col">Result</th>
            <th scope="col">Message</th>
          </tr>
        </thead>
        <tbody>
          {rows.map((row) => (
            <tr key={row.id} className={`vc-log-row vc-log-${levelClass(row.level)}`} data-log-id={row.id}>
              <td className="vc-log-time">
                <time dateTime={row.ts}>{displayTime(row.ts)}</time>
              </td>
              <td>
                <span className={`vc-log-level vc-log-level-${levelClass(row.level)}`}>{row.level}</span>
              </td>
              <td className="vc-log-function">{row.function}</td>
              <td className="vc-log-kind">{row.kind}</td>
              <td className="vc-log-tenant">{row.tenant ?? <span className="vc-log-none">none</span>}</td>
              <td className="vc-log-exec" title={`Call ${row.execId}: lines of one call share it`}>
                {row.execId}
              </td>
              <td>{row.ok ? <span className="vc-log-ok">ok</span> : <span className="vc-log-failed">failed</span>}</td>
              <td className="vc-log-message">
                <pre>{row.message}</pre>
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

function levelClass(level: string): string {
  return (LOG_LEVELS as readonly string[]).includes(level) ? level : "other";
}

/** `2026-12-01T10:00:00.123Z` → `2026-12-01 10:00:00.123`. Anything else is shown as sent. */
function displayTime(ts: string): string {
  const match = /^(\d{4}-\d{2}-\d{2})T(\d{2}:\d{2}:\d{2}(?:\.\d+)?)(?:Z|\+00:00)$/.exec(ts);
  return match ? `${match[1]} ${match[2]}` : ts;
}

function EmptyNotice({ query, following }: { query: LogsQuery; following: boolean }) {
  const filtered = Boolean(query.function || query.tenant || query.level || query.since);
  let text: string;
  if (following) text = "No lines yet. New lines appear here while Live is on.";
  else if (query.after !== undefined) text = `No lines after #${query.after} yet. Refresh to check again, or go back to the latest lines.`;
  else if (filtered) text = "No log lines match these filters.";
  else text = "No log lines yet. A line is stored when a function calls console.log (or another console method) or fails.";
  return <p className="vc-logs-empty">{text}</p>;
}

function ErrorNotice({ error }: { error: unknown }) {
  const { title, detail } = describeError(error);
  return (
    <div className="vc-logs-error" role="alert">
      <p className="vc-logs-error-title">{title}</p>
      {detail && <pre className="vc-logs-error-detail">{detail}</pre>}
    </div>
  );
}

function describeError(error: unknown): { title: string; detail: string | null } {
  if (!(error instanceof LogsRequestError)) return { title: "The logs could not be loaded.", detail: null };
  switch (error.kind) {
    case "network":
      return { title: "The console server did not answer. Check that it is running and try again.", detail: null };
    case "unauthorized":
      return { title: "Your session ended. Sign in again.", detail: null };
    case "bad_request":
      return { title: "The engine rejected these filters.", detail: error.detail };
    case "unreachable":
      return { title: "The console cannot reach the engine.", detail: error.detail };
    case "stream":
      return { title: "The engine stopped the live stream after an error.", detail: error.detail };
    case "malformed":
      return { title: "The engine sent a response the console does not understand.", detail: null };
    case "engine":
      return { title: `The engine could not read the logs (HTTP ${error.status ?? "error"}).`, detail: error.detail };
  }
}

/** The `logs` capability, mounted at `/logs`. */
export function logsModule(options: LogsPageOptions = {}): ConsoleModule {
  return {
    id: "logs",
    title: "Logs",
    path: "/logs",
    render: (context) => <LogsPage context={context} {...options} />,
  };
}
