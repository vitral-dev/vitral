import { useCallback, useEffect, useMemo, useState, type FormEvent, type ReactNode } from "react";
import type { FetchLike } from "../../../client/http";
import {
  createKeysClient,
  DATA_BROWSER_KEY_SCOPES,
  KEY_NAME_MAX_LENGTH,
  KeysRequestError,
  type ApiKeyEntry,
  type CreatedApiKey,
  type CreatedDataBrowserKey,
  type DataBrowserKeyEntry,
  type DataBrowserKeyScope,
  type KeysClient,
} from "../../../client/keys";
import type { ConsoleModule, ModuleRenderContext } from "../../../registry";
import { useConsoleRuntime } from "../../shell/runtime";

/** Where the Copy button writes. Default: `navigator.clipboard`. */
export interface KeyClipboard {
  writeText(text: string): Promise<void>;
}

export interface KeysPageOptions {
  /** Same-origin proxy prefix. Default `/api/engine`. */
  engineBase?: string;
  /** Transport for the default client (tests). */
  fetch?: FetchLike;
  /** Replace the keys client (tests, or a host with its own transport). */
  client?: KeysClient;
  /** Replace the clipboard (tests, or a host without `navigator.clipboard`). */
  clipboard?: KeyClipboard;
}

export interface KeysPageProps extends KeysPageOptions {
  context: ModuleRenderContext;
}

/**
 * A key just created. Its plaintext lives only here, in this component's
 * state: never in the URL, in storage, or in a table row. Dismiss, Refresh,
 * another create, revoking that key, or leaving the page drops it.
 */
type Issued = { family: "api"; created: CreatedApiKey } | { family: "data-browser"; created: CreatedDataBrowserKey };

type Notice = { kind: "ok"; text: string } | { kind: "error"; title: string; error: unknown };

interface ListState<Row> {
  rows: Row[];
  loading: boolean;
  error: unknown;
}

/** Load a list on mount and whenever `reload` changes. A newer load aborts the one before. */
function useKeyList<Row>(load: (signal: AbortSignal) => Promise<Row[]>, reload: number): ListState<Row> {
  const [state, setState] = useState<ListState<Row>>({ rows: [], loading: true, error: null });
  useEffect(() => {
    const controller = new AbortController();
    setState((previous) => ({ ...previous, loading: true, error: null }));
    load(controller.signal).then(
      (rows) => {
        if (!controller.signal.aborted) setState({ rows, loading: false, error: null });
      },
      (error: unknown) => {
        if (!controller.signal.aborted) setState({ rows: [], loading: false, error });
      },
    );
    return () => controller.abort();
  }, [load, reload]);
  return state;
}

/** Pending flag, last outcome, and the row awaiting a revoke confirmation, for one family. */
function useWrites() {
  const [pending, setPending] = useState(false);
  const [notice, setNotice] = useState<Notice | null>(null);
  const [confirming, setConfirming] = useState<string | null>(null);

  async function run(action: () => Promise<string>, failed: string, after: () => void): Promise<boolean> {
    setPending(true);
    setNotice(null);
    setConfirming(null);
    let ok = false;
    try {
      setNotice({ kind: "ok", text: await action() });
      ok = true;
    } catch (error) {
      setNotice({ kind: "error", title: failed, error });
    } finally {
      setPending(false);
      after();
    }
    return ok;
  }

  return { pending, notice, confirming, setConfirming, run };
}

interface ApiDraft {
  name: string;
  tenant: string;
}

interface DataBrowserDraft {
  name: string;
  scope: DataBrowserKeyScope | "";
}

const EMPTY_API_DRAFT: ApiDraft = { name: "", tenant: "" };
const EMPTY_DATA_BROWSER_DRAFT: DataBrowserDraft = { name: "", scope: "" };

const SCOPE_HINTS: Record<DataBrowserKeyScope, string> = {
  "data:read": "reads documents in /admin/data/*.",
  "data:write": "reads and writes documents in /admin/data/* (writes need VITRAL_DATA_BROWSER_WRITES on the engine).",
  "auth:admin": "calls /admin/auth/* and sees the redacted auth tables; no document tables.",
};

/**
 * API keys (`vtk_`) and data-browser keys (`vak_`): two lists, a create
 * form for each, and revoke. The lists never carry a key text; a new key's
 * plaintext is shown once, in its own panel, and dropped when that panel goes.
 */
export function KeysPage({ engineBase, fetch: transport, client, clipboard }: KeysPageProps) {
  const runtime = useConsoleRuntime();
  const keys = useMemo(
    () => client ?? createKeysClient({ base: engineBase, fetch: transport, onUnauthorized: () => runtime.onUnauthorized() }),
    [client, engineBase, transport, runtime],
  );
  const copy = clipboard ?? defaultClipboard();

  const [apiReload, setApiReload] = useState(0);
  const [dataBrowserReload, setDataBrowserReload] = useState(0);
  const loadApi = useCallback((signal: AbortSignal) => keys.listApiKeys(signal), [keys]);
  const loadDataBrowser = useCallback((signal: AbortSignal) => keys.listDataBrowserKeys(signal), [keys]);
  const api = useKeyList(loadApi, apiReload);
  const dataBrowser = useKeyList(loadDataBrowser, dataBrowserReload);
  const apiWrites = useWrites();
  const dataBrowserWrites = useWrites();

  const [issued, setIssued] = useState<Issued | null>(null);
  const [apiDraft, setApiDraft] = useState<ApiDraft>(EMPTY_API_DRAFT);
  const [apiDraftError, setApiDraftError] = useState<string | null>(null);
  const [dataBrowserDraft, setDataBrowserDraft] = useState<DataBrowserDraft>(EMPTY_DATA_BROWSER_DRAFT);
  const [dataBrowserDraftError, setDataBrowserDraftError] = useState<string | null>(null);

  function refresh() {
    setIssued(null);
    setApiReload((count) => count + 1);
    setDataBrowserReload((count) => count + 1);
  }

  async function createApiKey(event: FormEvent) {
    event.preventDefault();
    const name = apiDraft.name.trim();
    const tenant = apiDraft.tenant.trim();
    if (name === "") {
      setApiDraftError("Enter a name for the key.");
      return;
    }
    setApiDraftError(null);
    setIssued(null);
    const ok = await apiWrites.run(
      async () => {
        const created = await keys.createApiKey(tenant === "" ? { name } : { name, tenant });
        setIssued({ family: "api", created });
        return `Created the API key ${created.name}.`;
      },
      `The API key ${name} was not created.`,
      () => setApiReload((count) => count + 1),
    );
    if (ok) setApiDraft(EMPTY_API_DRAFT);
  }

  async function createDataBrowserKey(event: FormEvent) {
    event.preventDefault();
    const name = dataBrowserDraft.name.trim();
    const scope = dataBrowserDraft.scope;
    if (name === "") {
      setDataBrowserDraftError("Enter a name for the key.");
      return;
    }
    if (scope === "") {
      setDataBrowserDraftError("Choose a scope.");
      return;
    }
    setDataBrowserDraftError(null);
    setIssued(null);
    const ok = await dataBrowserWrites.run(
      async () => {
        const created = await keys.createDataBrowserKey({ name, scope });
        setIssued({ family: "data-browser", created });
        return `Created the data-browser key ${created.name}.`;
      },
      `The data-browser key ${name} was not created.`,
      () => setDataBrowserReload((count) => count + 1),
    );
    if (ok) setDataBrowserDraft(EMPTY_DATA_BROWSER_DRAFT);
  }

  function dropIssued(id: string) {
    setIssued((previous) => (previous?.created.id === id ? null : previous));
  }

  async function revokeApiKey(row: ApiKeyEntry) {
    dropIssued(row.id);
    await apiWrites.run(
      async () => {
        await keys.revokeApiKey(row.id);
        return `Revoked the API key ${row.name}. Calls with it fail from now on.`;
      },
      `The API key ${row.name} was not revoked.`,
      () => setApiReload((count) => count + 1),
    );
  }

  async function revokeDataBrowserKey(row: DataBrowserKeyEntry) {
    dropIssued(row.id);
    await dataBrowserWrites.run(
      async () => {
        await keys.revokeDataBrowserKey(row.id);
        return `Revoked the data-browser key ${row.name}. Calls with it fail from now on.`;
      },
      `The data-browser key ${row.name} was not revoked.`,
      () => setDataBrowserReload((count) => count + 1),
    );
  }

  const loading = api.loading || dataBrowser.loading;

  return (
    <div className="vc-page vc-page-keys">
      <header className="vc-keys-head">
        <h1>Keys</h1>
        <p className="vc-hint">
          Two kinds of credentials for this deployment. They are not interchangeable: an API key (<code>vtk_</code>) calls{" "}
          <code>/api/query</code> and <code>/api/mutation</code> from your server; a data-browser key (<code>vak_</code>) calls{" "}
          <code>/admin/data/*</code> and, with <code>auth:admin</code>, <code>/admin/auth/*</code>. Only the admin token creates, lists,
          or revokes them.
        </p>
        <div className="vc-keys-toolbar">
          <button type="button" className="vc-button" disabled={loading} onClick={refresh}>
            Refresh
          </button>
        </div>
      </header>

      <section className="vc-keys-section" aria-labelledby="vc-keys-api-title">
        <h2 id="vc-keys-api-title">API keys</h2>
        <p className="vc-hint">
          Server keys (<code>vtk_</code>) for <code>POST /api/query</code> and <code>POST /api/mutation</code>. Keep them on your server;
          never send one to a browser. A key scoped to a tenant only passes <code>ctx.auth.requireMember</code> in that tenant.
        </p>

        <form className="vc-keys-form" aria-label="Create an API key" onSubmit={createApiKey}>
          <label className="vc-keys-field">
            <span className="vc-label">Name</span>
            <input
              className="vc-input"
              name="name"
              autoComplete="off"
              spellCheck={false}
              placeholder="backend"
              maxLength={KEY_NAME_MAX_LENGTH}
              value={apiDraft.name}
              onChange={(event) => setApiDraft((previous) => ({ ...previous, name: event.target.value }))}
            />
          </label>
          <label className="vc-keys-field">
            <span className="vc-label">Tenant (optional)</span>
            <input
              className="vc-input"
              name="tenant"
              autoComplete="off"
              spellCheck={false}
              placeholder="all tenants"
              maxLength={KEY_NAME_MAX_LENGTH}
              value={apiDraft.tenant}
              onChange={(event) => setApiDraft((previous) => ({ ...previous, tenant: event.target.value }))}
            />
          </label>
          <div className="vc-keys-actions">
            <button type="submit" className="vc-button vc-button-primary" disabled={apiWrites.pending}>
              Create API key
            </button>
          </div>
          {apiDraftError && (
            <p className="vc-error vc-keys-invalid" role="alert">
              {apiDraftError}
            </p>
          )}
          <p className="vc-hint vc-keys-form-hint">
            Name and tenant: 1 to {KEY_NAME_MAX_LENGTH} letters, digits, <code>_</code>, <code>.</code>, or <code>-</code>. Without a
            tenant the key is project-wide.
          </p>
        </form>

        {issued?.family === "api" && (
          <OneTimeKeyPanel label="API key" created={issued.created} clipboard={copy} onDismiss={() => setIssued(null)} />
        )}

        <WriteStatus label="API keys" pending={apiWrites.pending} notice={apiWrites.notice} />

        <KeyTable
          label="API keys"
          list={api}
          loadError="The API keys could not be loaded."
          empty="No API keys yet. Create one above, or run vitral keys create NAME."
          headers={["Name", "Prefix", "Tenant", "Created (UTC)", "Last used (UTC)", "Status", "Actions"]}
          renderRow={(row) => (
            <KeyRow
              key={row.id}
              row={row}
              family="API key"
              pending={apiWrites.pending}
              confirming={apiWrites.confirming === row.id}
              onAskRevoke={() => apiWrites.setConfirming(row.id)}
              onCancelRevoke={() => apiWrites.setConfirming(null)}
              onRevoke={() => void revokeApiKey(row)}
              cells={
                <>
                  <td className="vc-keys-mono">
                    {row.tenant ?? <span className="vc-keys-none">All tenants</span>}
                  </td>
                  <td className="vc-keys-time">
                    <TimeText value={row.createdAt} />
                  </td>
                  <td className="vc-keys-time">{row.lastUsedAt ? <TimeText value={row.lastUsedAt} /> : <span className="vc-keys-none">Never</span>}</td>
                </>
              }
            />
          )}
        />
      </section>

      <section className="vc-keys-section" aria-labelledby="vc-keys-data-browser-title">
        <h2 id="vc-keys-data-browser-title">Data-browser keys</h2>
        <p className="vc-hint">
          Keys (<code>vak_</code>) for <code>/admin/data/*</code>, and with <code>auth:admin</code> for <code>/admin/auth/*</code>. They
          never pass <code>/api/query</code> or <code>/api/mutation</code>, nor other admin routes such as env vars, logs, or keys. One
          scope per key.
        </p>

        <form className="vc-keys-form" aria-label="Create a data-browser key" onSubmit={createDataBrowserKey}>
          <label className="vc-keys-field">
            <span className="vc-label">Name</span>
            <input
              className="vc-input"
              name="name"
              autoComplete="off"
              spellCheck={false}
              placeholder="browser-read"
              maxLength={KEY_NAME_MAX_LENGTH}
              value={dataBrowserDraft.name}
              onChange={(event) => setDataBrowserDraft((previous) => ({ ...previous, name: event.target.value }))}
            />
          </label>
          <label className="vc-keys-field">
            <span className="vc-label">Scope</span>
            <select
              className="vc-input"
              name="scope"
              value={dataBrowserDraft.scope}
              onChange={(event) => setDataBrowserDraft((previous) => ({ ...previous, scope: event.target.value as DataBrowserKeyScope | "" }))}
            >
              <option value="">Choose a scope</option>
              {DATA_BROWSER_KEY_SCOPES.map((scope) => (
                <option key={scope} value={scope}>
                  {scope}
                </option>
              ))}
            </select>
          </label>
          <div className="vc-keys-actions">
            <button type="submit" className="vc-button vc-button-primary" disabled={dataBrowserWrites.pending}>
              Create data-browser key
            </button>
          </div>
          {dataBrowserDraftError && (
            <p className="vc-error vc-keys-invalid" role="alert">
              {dataBrowserDraftError}
            </p>
          )}
          <dl className="vc-keys-scopes vc-keys-form-hint" aria-label="Scopes">
            {DATA_BROWSER_KEY_SCOPES.map((scope) => (
              <div key={scope}>
                <dt>
                  <code>{scope}</code>
                </dt>
                <dd>{SCOPE_HINTS[scope]}</dd>
              </div>
            ))}
          </dl>
        </form>

        {issued?.family === "data-browser" && (
          <OneTimeKeyPanel label="data-browser key" created={issued.created} clipboard={copy} onDismiss={() => setIssued(null)} />
        )}

        <WriteStatus label="data-browser keys" pending={dataBrowserWrites.pending} notice={dataBrowserWrites.notice} />

        <KeyTable
          label="Data-browser keys"
          list={dataBrowser}
          loadError="The data-browser keys could not be loaded."
          empty="No data-browser keys yet. Create one above, or run vitral admin-keys create NAME --scope SCOPE."
          headers={["Name", "Prefix", "Scope", "Created (UTC)", "Status", "Actions"]}
          renderRow={(row) => (
            <KeyRow
              key={row.id}
              row={row}
              family="data-browser key"
              pending={dataBrowserWrites.pending}
              confirming={dataBrowserWrites.confirming === row.id}
              onAskRevoke={() => dataBrowserWrites.setConfirming(row.id)}
              onCancelRevoke={() => dataBrowserWrites.setConfirming(null)}
              onRevoke={() => void revokeDataBrowserKey(row)}
              cells={
                <>
                  <td>
                    {row.scopes.map((scope) => (
                      <span key={scope} className="vc-keys-scope">
                        {scope}
                      </span>
                    ))}
                  </td>
                  <td className="vc-keys-time">
                    <TimeText value={row.createdAt} />
                  </td>
                </>
              }
            />
          )}
        />
      </section>
    </div>
  );
}

function OneTimeKeyPanel({
  label,
  created,
  clipboard,
  onDismiss,
}: {
  label: string;
  created: CreatedApiKey | CreatedDataBrowserKey;
  clipboard: KeyClipboard | null;
  onDismiss: () => void;
}) {
  const [copied, setCopied] = useState<"idle" | "copied" | "failed">("idle");

  async function copy() {
    if (!clipboard) {
      setCopied("failed");
      return;
    }
    try {
      await clipboard.writeText(created.key);
      setCopied("copied");
    } catch {
      setCopied("failed");
    }
  }

  return (
    <div className="vc-keys-issued" role="region" aria-label={`New ${label}`}>
      <p className="vc-keys-issued-title">
        New {label} <span className="vc-keys-mono">{created.name}</span>
      </p>
      <p className="vc-keys-issued-warning" role="note">
        Copy this key now. It will not be shown again: the engine keeps only its hash. If you lose it, revoke it and create another.
      </p>
      <pre className="vc-keys-secret" aria-label={`The ${label} ${created.name}`}>
        {created.key}
      </pre>
      <div className="vc-keys-issued-actions">
        <button type="button" className="vc-button vc-button-primary" onClick={() => void copy()}>
          Copy key
        </button>
        <button type="button" className="vc-button" onClick={onDismiss}>
          Dismiss
        </button>
        <span className="vc-keys-status" role="status" aria-live="polite">
          {copied === "copied" ? "Copied to the clipboard." : copied === "failed" ? "Could not copy. Select the key and copy it by hand." : ""}
        </span>
      </div>
    </div>
  );
}

function WriteStatus({ label, pending, notice }: { label: string; pending: boolean; notice: Notice | null }) {
  return (
    <>
      <p className="vc-keys-status" role="status" aria-label={`Status of ${label}`} aria-live="polite">
        {notice?.kind === "ok" ? notice.text : pending ? "Working…" : ""}
      </p>
      {notice?.kind === "error" && <ErrorNotice title={notice.title} error={notice.error} />}
    </>
  );
}

function KeyTable<Row extends { id: string }>({
  label,
  list,
  loadError,
  empty,
  headers,
  renderRow,
}: {
  label: string;
  list: ListState<Row>;
  loadError: string;
  empty: string;
  headers: string[];
  renderRow: (row: Row) => ReactNode;
}) {
  if (list.error !== null) return <ErrorNotice title={loadError} error={list.error} />;
  if (list.loading && list.rows.length === 0) return <p className="vc-keys-empty">Loading…</p>;
  if (list.rows.length === 0) return <p className="vc-keys-empty">{empty}</p>;
  return (
    <div className="vc-keys-table-wrap">
      <table className="vc-keys-table" aria-label={label}>
        <thead>
          <tr>
            {headers.map((header) => (
              <th key={header} scope="col">
                {header}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>{list.rows.map(renderRow)}</tbody>
      </table>
    </div>
  );
}

interface KeyRowProps {
  row: { id: string; name: string; prefix: string; revokedAt: string | null };
  family: string;
  /** The cells between Prefix and Status. */
  cells: ReactNode;
  pending: boolean;
  confirming: boolean;
  onAskRevoke: () => void;
  onCancelRevoke: () => void;
  onRevoke: () => void;
}

function KeyRow({ row, family, cells, pending, confirming, onAskRevoke, onCancelRevoke, onRevoke }: KeyRowProps) {
  const revoked = row.revokedAt !== null;
  return (
    <tr className={revoked ? "vc-keys-row vc-keys-row-revoked" : "vc-keys-row"} data-key-id={row.id} data-revoked={revoked ? "true" : "false"}>
      <td className="vc-keys-mono vc-keys-name">{row.name}</td>
      <td className="vc-keys-mono">{row.prefix}…</td>
      {cells}
      <td>
        {revoked && row.revokedAt ? (
          <span className="vc-keys-badge vc-keys-badge-revoked">
            Revoked <TimeText value={row.revokedAt} />
          </span>
        ) : (
          <span className="vc-keys-badge vc-keys-badge-active">Active</span>
        )}
      </td>
      <td className="vc-keys-row-actions">
        {revoked ? null : confirming ? (
          <div className="vc-keys-confirm" role="group" aria-label={`Confirm revoking ${row.name}`}>
            <span>Revoke this {family}? Calls with it fail from now on. This cannot be undone.</span>
            <button type="button" className="vc-button vc-keys-danger" disabled={pending} onClick={onRevoke}>
              Revoke
            </button>
            <button type="button" className="vc-button vc-button-ghost" onClick={onCancelRevoke}>
              Cancel
            </button>
          </div>
        ) : (
          <button type="button" className="vc-button" aria-label={`Revoke ${row.name}`} disabled={pending} onClick={onAskRevoke}>
            Revoke
          </button>
        )}
      </td>
    </tr>
  );
}

function TimeText({ value }: { value: string }) {
  return (
    <time dateTime={value} title={value}>
      {displayTime(value)}
    </time>
  );
}

/** `2026-12-01T10:00:00.123456+00:00` → `2026-12-01 10:00:00`. Anything else is shown as sent. */
function displayTime(ts: string): string {
  const match = /^(\d{4}-\d{2}-\d{2})T(\d{2}:\d{2}:\d{2})(?:\.\d+)?(?:Z|\+00:00)$/.exec(ts);
  return match ? `${match[1]} ${match[2]}` : ts;
}

function ErrorNotice({ title, error }: { title: string; error: unknown }) {
  const described = describeError(error);
  return (
    <div className="vc-keys-error" role="alert">
      <p className="vc-keys-error-title">{title}</p>
      <p className="vc-keys-error-reason">{described.title}</p>
      {described.detail && <pre className="vc-keys-error-detail">{described.detail}</pre>}
    </div>
  );
}

/** A short English reason, plus the engine's text exactly as it returned it. */
function describeError(error: unknown): { title: string; detail: string | null } {
  if (!(error instanceof KeysRequestError)) return { title: "Something went wrong.", detail: null };
  switch (error.kind) {
    case "invalid_reference":
      return { title: "That is not a key name or id.", detail: null };
    case "network":
      return { title: "The console server did not answer. Check that it is running and try again.", detail: null };
    case "unauthorized":
      return { title: "Your session ended. Sign in again.", detail: null };
    case "bad_request":
      return { title: "The engine rejected the request.", detail: error.detail };
    case "not_found":
      return { title: "The engine did not find it.", detail: error.detail };
    case "conflict":
      return { title: "The engine refused it because of a conflict.", detail: error.detail };
    case "too_large":
      return { title: "The request was too large.", detail: error.detail };
    case "unreachable":
      return { title: "The console cannot reach the engine.", detail: error.detail };
    case "malformed":
      return { title: "The engine sent a response the console does not understand.", detail: null };
    case "engine":
      return { title: `The engine answered HTTP ${error.status ?? "error"}.`, detail: error.detail };
  }
}

function defaultClipboard(): KeyClipboard | null {
  const clipboard = typeof navigator === "undefined" ? undefined : navigator.clipboard;
  return clipboard ? { writeText: (text) => clipboard.writeText(text) } : null;
}

/** The `keys` capability, mounted at `/keys`. */
export function keysModule(options: KeysPageOptions = {}): ConsoleModule {
  return {
    id: "keys",
    title: "Keys",
    path: "/keys",
    render: (context) => <KeysPage context={context} {...options} />,
  };
}
