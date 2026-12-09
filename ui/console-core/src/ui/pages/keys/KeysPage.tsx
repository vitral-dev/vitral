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
import { en } from "../../../i18n/en";
import { format, rich, SectionMessages, useConsoleMessages } from "../../../i18n/context";
import type { ConsoleMessages, DeepPartial, KeysMessages } from "../../../i18n/messages";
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
  /** Text for this page only, over the `keys` section of `ConsoleMessagesProvider`. */
  messages?: DeepPartial<KeysMessages>;
  /**
   * Scope the API keys to this tenant: the tenant field is hidden, every new
   * key is created with this tenant, and only this tenant's keys are listed.
   * A UI convenience; the host's server still decides what is allowed.
   */
  fixedTenant?: string;
  /** Show the data-browser key section and call its endpoints. Default `true`. */
  dataBrowserKeys?: boolean;
  /**
   * A reason when a key name is reserved, else `null`. A reserved key's row
   * is read-only (no revoke) and shows the reason; creating a key with that
   * name is refused before any request.
   */
  reservedNames?: (name: string) => string | null;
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

/**
 * API keys (`vtk_`) and data-browser keys (`vak_`): two lists, a create
 * form for each, and revoke. The lists never carry a key text; a new key's
 * plaintext is shown once, in its own panel, and dropped when that panel goes.
 */
export function KeysPage({ messages, ...props }: KeysPageProps) {
  return (
    <SectionMessages section="keys" messages={messages}>
      <KeysView {...props} />
    </SectionMessages>
  );
}

function KeysView({ engineBase, fetch: transport, client, clipboard, fixedTenant, dataBrowserKeys = true, reservedNames }: KeysPageProps) {
  const t = useConsoleMessages();
  const m = t.keys;
  const runtime = useConsoleRuntime();
  const keys = useMemo(
    () => client ?? createKeysClient({ base: engineBase, fetch: transport, onUnauthorized: () => runtime.onUnauthorized() }),
    [client, engineBase, transport, runtime],
  );
  const copy = clipboard ?? defaultClipboard();

  const [apiReload, setApiReload] = useState(0);
  const [dataBrowserReload, setDataBrowserReload] = useState(0);
  const loadApi = useCallback(
    async (signal: AbortSignal) => {
      const rows = await keys.listApiKeys(signal);
      return fixedTenant === undefined ? rows : rows.filter((row) => row.tenant === fixedTenant);
    },
    [keys, fixedTenant],
  );
  const loadDataBrowser = useCallback(
    (signal: AbortSignal) => (dataBrowserKeys ? keys.listDataBrowserKeys(signal) : Promise.resolve<DataBrowserKeyEntry[]>([])),
    [keys, dataBrowserKeys],
  );
  const api = useKeyList(loadApi, apiReload);
  const dataBrowser = useKeyList(loadDataBrowser, dataBrowserReload);
  const apiWrites = useWrites();
  const dataBrowserWrites = useWrites();

  const [issued, setIssued] = useState<Issued | null>(null);
  const [apiDraft, setApiDraft] = useState<ApiDraft>(EMPTY_API_DRAFT);
  const [apiDraftError, setApiDraftError] = useState<string | null>(null);
  const [dataBrowserDraft, setDataBrowserDraft] = useState<DataBrowserDraft>(EMPTY_DATA_BROWSER_DRAFT);
  const [dataBrowserDraftError, setDataBrowserDraftError] = useState<string | null>(null);

  const reserved = (name: string): string | null => reservedNames?.(name) ?? null;

  function refresh() {
    setIssued(null);
    setApiReload((count) => count + 1);
    setDataBrowserReload((count) => count + 1);
  }

  async function createApiKey(event: FormEvent) {
    event.preventDefault();
    const name = apiDraft.name.trim();
    const tenant = fixedTenant ?? apiDraft.tenant.trim();
    if (name === "") {
      setApiDraftError(m.nameRequired);
      return;
    }
    const apiReason = reserved(name);
    if (apiReason !== null) {
      setApiDraftError(apiReason);
      return;
    }
    setApiDraftError(null);
    setIssued(null);
    const ok = await apiWrites.run(
      async () => {
        const created = await keys.createApiKey(tenant === "" ? { name } : { name, tenant });
        setIssued({ family: "api", created });
        return format(m.api.created, { name: created.name });
      },
      format(m.api.notCreated, { name }),
      () => setApiReload((count) => count + 1),
    );
    if (ok) setApiDraft(EMPTY_API_DRAFT);
  }

  async function createDataBrowserKey(event: FormEvent) {
    event.preventDefault();
    const name = dataBrowserDraft.name.trim();
    const scope = dataBrowserDraft.scope;
    if (name === "") {
      setDataBrowserDraftError(m.nameRequired);
      return;
    }
    const dataBrowserReason = reserved(name);
    if (dataBrowserReason !== null) {
      setDataBrowserDraftError(dataBrowserReason);
      return;
    }
    if (scope === "") {
      setDataBrowserDraftError(m.dataBrowser.scopeRequired);
      return;
    }
    setDataBrowserDraftError(null);
    setIssued(null);
    const ok = await dataBrowserWrites.run(
      async () => {
        const created = await keys.createDataBrowserKey({ name, scope });
        setIssued({ family: "data-browser", created });
        return format(m.dataBrowser.created, { name: created.name });
      },
      format(m.dataBrowser.notCreated, { name }),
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
        return format(m.api.revoked, { name: row.name });
      },
      format(m.api.notRevoked, { name: row.name }),
      () => setApiReload((count) => count + 1),
    );
  }

  async function revokeDataBrowserKey(row: DataBrowserKeyEntry) {
    dropIssued(row.id);
    await dataBrowserWrites.run(
      async () => {
        await keys.revokeDataBrowserKey(row.id);
        return format(m.dataBrowser.revoked, { name: row.name });
      },
      format(m.dataBrowser.notRevoked, { name: row.name }),
      () => setDataBrowserReload((count) => count + 1),
    );
  }

  const loading = api.loading || dataBrowser.loading;

  return (
    <div className="vc-page vc-page-keys">
      <header className="vc-keys-head">
        <h1>{m.title}</h1>
        <p className="vc-hint">{rich(dataBrowserKeys ? m.intro : m.introApiOnly)}</p>
        <div className="vc-keys-toolbar">
          <button type="button" className="vc-button" disabled={loading} onClick={refresh}>
            {t.common.refresh}
          </button>
        </div>
      </header>

      <section className="vc-keys-section" aria-labelledby="vc-keys-api-title">
        <h2 id="vc-keys-api-title">{m.api.heading}</h2>
        <p className="vc-hint">{rich(m.api.intro)}</p>

        <form className="vc-keys-form" aria-label={m.api.formLabel} onSubmit={createApiKey}>
          <label className="vc-keys-field">
            <span className="vc-label">{m.name}</span>
            <input
              className="vc-input"
              name="name"
              autoComplete="off"
              spellCheck={false}
              placeholder={m.api.namePlaceholder}
              maxLength={KEY_NAME_MAX_LENGTH}
              value={apiDraft.name}
              onChange={(event) => setApiDraft((previous) => ({ ...previous, name: event.target.value }))}
            />
          </label>
          {fixedTenant === undefined && (
            <label className="vc-keys-field">
              <span className="vc-label">{m.api.tenant}</span>
              <input
                className="vc-input"
                name="tenant"
                autoComplete="off"
                spellCheck={false}
                placeholder={m.api.tenantPlaceholder}
                maxLength={KEY_NAME_MAX_LENGTH}
                value={apiDraft.tenant}
                onChange={(event) => setApiDraft((previous) => ({ ...previous, tenant: event.target.value }))}
              />
            </label>
          )}
          <div className="vc-keys-actions">
            <button type="submit" className="vc-button vc-button-primary" disabled={apiWrites.pending}>
              {m.api.create}
            </button>
          </div>
          {apiDraftError && (
            <p className="vc-error vc-keys-invalid" role="alert">
              {apiDraftError}
            </p>
          )}
          <p className="vc-hint vc-keys-form-hint">
            {fixedTenant === undefined
              ? rich(m.api.formHint, { max: KEY_NAME_MAX_LENGTH })
              : rich(m.api.formHintTenant, { max: KEY_NAME_MAX_LENGTH, tenant: fixedTenant })}
          </p>
        </form>

        {issued?.family === "api" && (
          <OneTimeKeyPanel text={m.api} created={issued.created} clipboard={copy} onDismiss={() => setIssued(null)} />
        )}

        <WriteStatus label={m.api.statusLabel} pending={apiWrites.pending} notice={apiWrites.notice} />

        <KeyTable
          label={m.api.tableLabel}
          list={api}
          loadError={m.api.loadFailed}
          empty={fixedTenant === undefined ? m.api.empty : format(m.api.emptyTenant, { tenant: fixedTenant })}
          headers={[
            m.api.columns.name,
            m.api.columns.prefix,
            m.api.columns.tenant,
            m.api.columns.created,
            m.api.columns.lastUsed,
            m.api.columns.status,
            m.api.columns.actions,
          ]}
          renderRow={(row) => (
            <KeyRow
              key={row.id}
              row={row}
              confirmRevoke={m.api.confirmRevoke}
              readOnly={reserved(row.name)}
              pending={apiWrites.pending}
              confirming={apiWrites.confirming === row.id}
              onAskRevoke={() => apiWrites.setConfirming(row.id)}
              onCancelRevoke={() => apiWrites.setConfirming(null)}
              onRevoke={() => void revokeApiKey(row)}
              cells={
                <>
                  <td className="vc-keys-mono">
                    {row.tenant ?? <span className="vc-keys-none">{m.api.allTenants}</span>}
                  </td>
                  <td className="vc-keys-time">
                    <TimeText value={row.createdAt} />
                  </td>
                  <td className="vc-keys-time">{row.lastUsedAt ? <TimeText value={row.lastUsedAt} /> : <span className="vc-keys-none">{m.api.never}</span>}</td>
                </>
              }
            />
          )}
        />
      </section>

      {dataBrowserKeys && (
        <section className="vc-keys-section" aria-labelledby="vc-keys-data-browser-title">
          <h2 id="vc-keys-data-browser-title">{m.dataBrowser.heading}</h2>
          <p className="vc-hint">{rich(m.dataBrowser.intro)}</p>

          <form className="vc-keys-form" aria-label={m.dataBrowser.formLabel} onSubmit={createDataBrowserKey}>
            <label className="vc-keys-field">
              <span className="vc-label">{m.name}</span>
              <input
                className="vc-input"
                name="name"
                autoComplete="off"
                spellCheck={false}
                placeholder={m.dataBrowser.namePlaceholder}
                maxLength={KEY_NAME_MAX_LENGTH}
                value={dataBrowserDraft.name}
                onChange={(event) => setDataBrowserDraft((previous) => ({ ...previous, name: event.target.value }))}
              />
            </label>
            <label className="vc-keys-field">
              <span className="vc-label">{m.dataBrowser.scope}</span>
              <select
                className="vc-input"
                name="scope"
                value={dataBrowserDraft.scope}
                onChange={(event) => setDataBrowserDraft((previous) => ({ ...previous, scope: event.target.value as DataBrowserKeyScope | "" }))}
              >
                <option value="">{m.dataBrowser.chooseScope}</option>
                {DATA_BROWSER_KEY_SCOPES.map((scope) => (
                  <option key={scope} value={scope}>
                    {scope}
                  </option>
                ))}
              </select>
            </label>
            <div className="vc-keys-actions">
              <button type="submit" className="vc-button vc-button-primary" disabled={dataBrowserWrites.pending}>
                {m.dataBrowser.create}
              </button>
            </div>
            {dataBrowserDraftError && (
              <p className="vc-error vc-keys-invalid" role="alert">
                {dataBrowserDraftError}
              </p>
            )}
            <dl className="vc-keys-scopes vc-keys-form-hint" aria-label={m.dataBrowser.scopesLabel}>
              {DATA_BROWSER_KEY_SCOPES.map((scope) => (
                <div key={scope}>
                  <dt>
                    <code>{scope}</code>
                  </dt>
                  <dd>{m.dataBrowser.scopeHints[scope]}</dd>
                </div>
              ))}
            </dl>
          </form>

          {issued?.family === "data-browser" && (
            <OneTimeKeyPanel text={m.dataBrowser} created={issued.created} clipboard={copy} onDismiss={() => setIssued(null)} />
          )}

          <WriteStatus label={m.dataBrowser.statusLabel} pending={dataBrowserWrites.pending} notice={dataBrowserWrites.notice} />

          <KeyTable
            label={m.dataBrowser.tableLabel}
            list={dataBrowser}
            loadError={m.dataBrowser.loadFailed}
            empty={m.dataBrowser.empty}
            headers={[
              m.dataBrowser.columns.name,
              m.dataBrowser.columns.prefix,
              m.dataBrowser.columns.scope,
              m.dataBrowser.columns.created,
              m.dataBrowser.columns.status,
              m.dataBrowser.columns.actions,
            ]}
            renderRow={(row) => (
              <KeyRow
                key={row.id}
                row={row}
                confirmRevoke={m.dataBrowser.confirmRevoke}
                readOnly={reserved(row.name)}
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
      )}
    </div>
  );
}

function OneTimeKeyPanel({
  text,
  created,
  clipboard,
  onDismiss,
}: {
  text: { issuedRegion: string; issuedTitle: string; secretLabel: string };
  created: CreatedApiKey | CreatedDataBrowserKey;
  clipboard: KeyClipboard | null;
  onDismiss: () => void;
}) {
  const t = useConsoleMessages();
  const m = t.keys;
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
    <div className="vc-keys-issued" role="region" aria-label={text.issuedRegion}>
      <p className="vc-keys-issued-title">{rich(text.issuedTitle, { name: <span className="vc-keys-mono">{created.name}</span> })}</p>
      <p className="vc-keys-issued-warning" role="note">
        {m.issuedWarning}
      </p>
      <pre className="vc-keys-secret" aria-label={format(text.secretLabel, { name: created.name })}>
        {created.key}
      </pre>
      <div className="vc-keys-issued-actions">
        <button type="button" className="vc-button vc-button-primary" onClick={() => void copy()}>
          {m.copyKey}
        </button>
        <button type="button" className="vc-button" onClick={onDismiss}>
          {t.common.dismiss}
        </button>
        <span className="vc-keys-status" role="status" aria-live="polite">
          {copied === "copied" ? t.common.copied : copied === "failed" ? m.copyFailed : ""}
        </span>
      </div>
    </div>
  );
}

function WriteStatus({ label, pending, notice }: { label: string; pending: boolean; notice: Notice | null }) {
  const t = useConsoleMessages();
  return (
    <>
      <p className="vc-keys-status" role="status" aria-label={label} aria-live="polite">
        {notice?.kind === "ok" ? notice.text : pending ? t.common.working : ""}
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
  const t = useConsoleMessages();
  if (list.error !== null) return <ErrorNotice title={loadError} error={list.error} />;
  if (list.loading && list.rows.length === 0) return <p className="vc-keys-empty">{t.common.loading}</p>;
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
  /** The question shown before a revoke. */
  confirmRevoke: string;
  /** The cells between Prefix and Status. */
  cells: ReactNode;
  /** Why the host made this key read-only, or `null`. A read-only row has no revoke. */
  readOnly: string | null;
  pending: boolean;
  confirming: boolean;
  onAskRevoke: () => void;
  onCancelRevoke: () => void;
  onRevoke: () => void;
}

function KeyRow({ row, confirmRevoke, cells, readOnly, pending, confirming, onAskRevoke, onCancelRevoke, onRevoke }: KeyRowProps) {
  const t = useConsoleMessages();
  const m = t.keys;
  const revoked = row.revokedAt !== null;
  return (
    <tr className={revoked ? "vc-keys-row vc-keys-row-revoked" : "vc-keys-row"} data-key-id={row.id} data-revoked={revoked ? "true" : "false"}>
      <td className="vc-keys-mono vc-keys-name">{row.name}</td>
      <td className="vc-keys-mono">{row.prefix}…</td>
      {cells}
      <td>
        {revoked && row.revokedAt ? (
          <span className="vc-keys-badge vc-keys-badge-revoked">{rich(m.revokedAt, { time: <TimeText value={row.revokedAt} /> })}</span>
        ) : (
          <span className="vc-keys-badge vc-keys-badge-active">{t.common.active}</span>
        )}
      </td>
      <td className="vc-keys-row-actions">
        {readOnly !== null ? (
          <span className="vc-keys-none vc-keys-read-only" role="note" aria-label={format(m.readOnlyLabel, { reason: readOnly })}>
            {readOnly}
          </span>
        ) : revoked ? null : confirming ? (
          <div className="vc-keys-confirm" role="group" aria-label={format(m.confirmLabel, { name: row.name })}>
            <span>{confirmRevoke}</span>
            <button type="button" className="vc-button vc-keys-danger" disabled={pending} onClick={onRevoke}>
              {t.common.revoke}
            </button>
            <button type="button" className="vc-button vc-button-ghost" onClick={onCancelRevoke}>
              {t.common.cancel}
            </button>
          </div>
        ) : (
          <button type="button" className="vc-button" aria-label={format(m.revokeLabel, { name: row.name })} disabled={pending} onClick={onAskRevoke}>
            {t.common.revoke}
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
  const described = describeError(useConsoleMessages(), error);
  return (
    <div className="vc-keys-error" role="alert">
      <p className="vc-keys-error-title">{title}</p>
      <p className="vc-keys-error-reason">{described.title}</p>
      {described.detail && <pre className="vc-keys-error-detail">{described.detail}</pre>}
    </div>
  );
}

/** A short reason from the catalog, plus the engine's text exactly as it returned it. */
function describeError(t: ConsoleMessages, error: unknown): { title: string; detail: string | null } {
  const m = t.common.errors;
  if (!(error instanceof KeysRequestError)) return { title: m.unknown, detail: null };
  switch (error.kind) {
    case "invalid_reference":
      return { title: t.keys.invalidReference, detail: null };
    case "network":
      return { title: m.network, detail: null };
    case "unauthorized":
      return { title: m.unauthorized, detail: null };
    case "bad_request":
      return { title: m.badRequest, detail: error.detail };
    case "not_found":
      return { title: m.notFound, detail: error.detail };
    case "conflict":
      return { title: m.conflict, detail: error.detail };
    case "too_large":
      return { title: m.tooLarge, detail: error.detail };
    case "unreachable":
      return { title: m.unreachable, detail: error.detail };
    case "malformed":
      return { title: m.malformed, detail: null };
    case "engine":
      return { title: format(m.engineStatus, { status: error.status ?? m.statusUnknown }), detail: error.detail };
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
    title: options.messages?.title ?? en.keys.title,
    path: "/keys",
    render: (context) => <KeysPage context={context} {...options} />,
  };
}
