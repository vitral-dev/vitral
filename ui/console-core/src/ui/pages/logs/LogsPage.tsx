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
import { en } from "../../../i18n/en";
import { format, rich, SectionMessages, useConsoleMessages } from "../../../i18n/context";
import type { ConsoleMessages, DeepPartial, LogsMessages } from "../../../i18n/messages";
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
  /** Text for this page only, over the `logs` section of `ConsoleMessagesProvider`. */
  messages?: DeepPartial<LogsMessages>;
  /**
   * Show only this tenant's lines: every request carries `tenant`, the
   * tenant filter and column are hidden, and `tenant` is never written to
   * the URL. A UI convenience; the host's server still decides what is read.
   */
  fixedTenant?: string;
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
export function LogsPage({ messages, ...props }: LogsPageProps) {
  return (
    <SectionMessages section="logs" messages={messages}>
      <LogsView {...props} />
    </SectionMessages>
  );
}

function LogsView({ context, engineBase, fetch: transport, client, maxLiveRows = DEFAULT_MAX_LIVE_ROWS, fixedTenant }: LogsPageProps) {
  const t = useConsoleMessages();
  const m = t.logs;
  const runtime = useConsoleRuntime();
  const logs = useMemo(
    () => client ?? createLogsClient({ base: engineBase, fetch: transport, onUnauthorized: () => runtime.onUnauthorized() }),
    [client, engineBase, transport, runtime],
  );
  const { pathname, navigate } = context;
  // `urlQuery` is what the URL and the form hold; `query` is what the engine is asked.
  const urlQuery = useMemo(() => withoutFixedTenant(logsQueryFromSearch(context.search), fixedTenant), [context.search, fixedTenant]);
  const urlKey = logsParams(urlQuery).toString();
  const query = useMemo(() => (fixedTenant === undefined ? urlQuery : { ...urlQuery, tenant: fixedTenant }), [urlQuery, fixedTenant]);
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
    const search = logsParams(withoutFixedTenant(next, fixedTenant)).toString();
    const to = `${pathname}${search ? `?${search}` : ""}`;
    if (search === urlKey) setReload((count) => count + 1);
    else navigate(to, { replace: history === "replace" });
  }

  const lastId = rows.at(-1)?.id;
  const paged = query.after !== undefined;
  const busy = loading || following;

  return (
    <div className="vc-page vc-page-logs">
      <header className="vc-logs-head">
        <h1>{m.title}</h1>
        <p className="vc-hint">{rich(m.intro)}</p>
        {fixedTenant !== undefined && (
          <p className="vc-hint vc-logs-fixed-tenant" role="note">
            {rich(m.fixedTenant, { tenant: fixedTenant })}
          </p>
        )}
      </header>

      <FilterForm
        key={urlKey}
        query={urlQuery}
        showTenant={fixedTenant === undefined}
        onApply={(next) => go({ ...next, after: undefined })}
        onReset={() => go({})}
      />

      <div className="vc-logs-toolbar">
        <button
          type="button"
          className={following ? "vc-button vc-button-primary vc-logs-live" : "vc-button vc-logs-live"}
          aria-pressed={following}
          onClick={() => setLive(following ? "stopped" : "connecting")}
        >
          <span className="vc-logs-live-dot" aria-hidden="true" />
          {m.live}
        </button>
        <button type="button" className="vc-button" disabled={busy} onClick={() => setReload((count) => count + 1)}>
          {t.common.refresh}
        </button>
        <button
          type="button"
          className="vc-button"
          disabled={busy || lastId === undefined}
          title={m.newerLinesTitle}
          onClick={() => lastId !== undefined && go({ ...query, after: String(lastId) })}
        >
          {m.newerLines}
        </button>
        {paged && (
          <button type="button" className="vc-button vc-button-ghost" disabled={following} onClick={() => go({ ...query, after: undefined })}>
            {m.latest}
          </button>
        )}
        <p className="vc-logs-status" role="status" aria-live="polite">
          {statusText(m, live, rows.length, maxLiveRows, query)}
        </p>
      </div>

      {error !== null && <ErrorNotice error={error} />}

      {loading && rows.length === 0 ? (
        <p className="vc-logs-empty">{t.common.loading}</p>
      ) : rows.length === 0 && error === null ? (
        <EmptyNotice query={urlQuery} following={following} fixedTenant={fixedTenant} />
      ) : rows.length > 0 ? (
        <LogTable rows={rows} showTenant={fixedTenant === undefined} />
      ) : null}
    </div>
  );
}

/** The query without `tenant` when the page is fixed to one tenant: the URL and the form never carry it then. */
function withoutFixedTenant(query: LogsQuery, fixedTenant: string | undefined): LogsQuery {
  if (fixedTenant === undefined) return query;
  const { tenant: _ignored, ...rest } = query;
  return rest;
}

function keepLast(rows: LogEntry[], max: number): LogEntry[] {
  return rows.length > max ? rows.slice(rows.length - max) : rows;
}

function statusText(m: LogsMessages, live: LiveState, count: number, max: number, query: LogsQuery): string {
  switch (live) {
    case "connecting":
      return m.status.connecting;
    case "following":
      return count >= max ? format(m.status.followingCapped, { max }) : m.status.following;
    case "stopped":
      return m.status.stopped;
    case "ended":
      return m.status.ended;
    case "failed":
      return m.status.failed;
    case "off":
      return query.after !== undefined ? format(m.status.after, { after: query.after }) : "";
  }
}

function FilterForm({
  query,
  showTenant,
  onApply,
  onReset,
}: {
  query: LogsQuery;
  showTenant: boolean;
  onApply: (next: LogsQuery) => void;
  onReset: () => void;
}) {
  const m = useConsoleMessages().logs.filters;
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
      setInvalid(m.invalidLimit);
      return;
    }
    setInvalid(null);
    onApply(draft);
  }

  return (
    <form className="vc-logs-filters" role="search" aria-label={m.label} onSubmit={submit}>
      <label className="vc-logs-field">
        <span className="vc-label">{m.function}</span>
        <input className="vc-input" name="function" autoComplete="off" spellCheck={false} placeholder={m.anyPlaceholder} {...field("function")} />
      </label>
      {showTenant && (
        <label className="vc-logs-field">
          <span className="vc-label">{m.tenant}</span>
          <input className="vc-input" name="tenant" autoComplete="off" spellCheck={false} placeholder={m.anyPlaceholder} {...field("tenant")} />
        </label>
      )}
      <label className="vc-logs-field vc-logs-field-narrow">
        <span className="vc-label">{m.level}</span>
        <select className="vc-input" name="level" {...field("level")}>
          <option value="">{m.anyLevel}</option>
          {LOG_LEVELS.map((level) => (
            <option key={level} value={level}>
              {level === "error" ? level : format(m.levelAndAbove, { level })}
            </option>
          ))}
        </select>
      </label>
      <label className="vc-logs-field vc-logs-field-narrow">
        <span className="vc-label">{m.since}</span>
        <input className="vc-input" name="since" autoComplete="off" spellCheck={false} placeholder={m.sincePlaceholder} {...field("since")} />
      </label>
      <label className="vc-logs-field vc-logs-field-narrow">
        <span className="vc-label">{m.limit}</span>
        <input className="vc-input" name="limit" inputMode="numeric" autoComplete="off" placeholder={m.limitPlaceholder} {...field("limit")} />
      </label>
      <div className="vc-logs-actions">
        <button type="submit" className="vc-button vc-button-primary">
          {m.apply}
        </button>
        <button type="button" className="vc-button vc-button-ghost" onClick={onReset}>
          {m.reset}
        </button>
      </div>
      {invalid && (
        <p className="vc-error vc-logs-invalid" role="alert">
          {invalid}
        </p>
      )}
      <p className="vc-hint vc-logs-hint">{rich(m.hint)}</p>
    </form>
  );
}

function LogTable({ rows, showTenant }: { rows: LogEntry[]; showTenant: boolean }) {
  const m = useConsoleMessages().logs;
  const c = m.columns;
  return (
    <div className="vc-logs-table-wrap">
      <table className="vc-logs-table">
        <thead>
          <tr>
            <th scope="col">{c.time}</th>
            <th scope="col">{c.level}</th>
            <th scope="col">{c.function}</th>
            <th scope="col">{c.kind}</th>
            {showTenant && <th scope="col">{c.tenant}</th>}
            <th scope="col">{c.call}</th>
            <th scope="col">{c.result}</th>
            <th scope="col">{c.message}</th>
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
              {showTenant && <td className="vc-log-tenant">{row.tenant ?? <span className="vc-log-none">{m.noTenant}</span>}</td>}
              <td className="vc-log-exec" title={format(m.callTitle, { id: row.execId })}>
                {row.execId}
              </td>
              <td>{row.ok ? <span className="vc-log-ok">{m.ok}</span> : <span className="vc-log-failed">{m.failed}</span>}</td>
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

function EmptyNotice({ query, following, fixedTenant }: { query: LogsQuery; following: boolean; fixedTenant: string | undefined }) {
  const m = useConsoleMessages().logs.empty;
  const filtered = Boolean(query.function || query.tenant || query.level || query.since);
  let text: string;
  if (following) text = m.following;
  else if (query.after !== undefined) text = format(m.after, { after: query.after });
  else if (filtered) text = m.filtered;
  else if (fixedTenant !== undefined) text = format(m.noneTenant, { tenant: fixedTenant });
  else text = m.none;
  return <p className="vc-logs-empty">{text}</p>;
}

function ErrorNotice({ error }: { error: unknown }) {
  const t = useConsoleMessages();
  const { title, detail } = describeError(t, error);
  return (
    <div className="vc-logs-error" role="alert">
      <p className="vc-logs-error-title">{title}</p>
      {detail && <pre className="vc-logs-error-detail">{detail}</pre>}
    </div>
  );
}

function describeError(t: ConsoleMessages, error: unknown): { title: string; detail: string | null } {
  const common = t.common.errors;
  const m = t.logs.errors;
  if (!(error instanceof LogsRequestError)) return { title: m.unknown, detail: null };
  switch (error.kind) {
    case "network":
      return { title: common.network, detail: null };
    case "unauthorized":
      return { title: common.unauthorized, detail: null };
    case "bad_request":
      return { title: m.badRequest, detail: error.detail };
    case "unreachable":
      return { title: common.unreachable, detail: error.detail };
    case "stream":
      return { title: m.stream, detail: error.detail };
    case "malformed":
      return { title: common.malformed, detail: null };
    case "engine":
      return { title: format(m.engine, { status: error.status ?? common.statusUnknown }), detail: error.detail };
  }
}

/** The `logs` capability, mounted at `/logs`. */
export function logsModule(options: LogsPageOptions = {}): ConsoleModule {
  return {
    id: "logs",
    title: options.messages?.title ?? en.logs.title,
    path: "/logs",
    render: (context) => <LogsPage context={context} {...options} />,
  };
}
