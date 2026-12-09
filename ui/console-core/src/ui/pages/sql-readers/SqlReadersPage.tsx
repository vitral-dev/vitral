import { useEffect, useMemo, useState, type FormEvent } from "react";
import type { FetchLike } from "../../../client/http";
import {
  createSqlReadersClient,
  splitList,
  SQL_READER_DEFAULT_CONNECTIONS,
  SQL_READER_MAX_ALLOWED_IPS,
  SQL_READER_MAX_CONNECTIONS,
  SQL_READER_NAME_MAX_LENGTH,
  SQL_READER_NAME_PATTERN,
  SQL_READER_RESERVED_NAME,
  sqlReaderReference,
  SqlReadersRequestError,
  type CreatedSqlReader,
  type SqlHardening,
  type SqlReaderEntry,
  type SqlReaderList,
  type SqlReadersClient,
} from "../../../client/sql-readers";
import { en } from "../../../i18n/en";
import { format, rich, SectionMessages, useConsoleMessages } from "../../../i18n/context";
import type { ConsoleMessages, DeepPartial, SqlReadersMessages } from "../../../i18n/messages";
import type { ConsoleModule, ModuleRenderContext } from "../../../registry";
import { useConsoleRuntime } from "../../shell/runtime";

/** Where the Copy button writes. Default: `navigator.clipboard`. */
export interface SqlReaderClipboard {
  writeText(text: string): Promise<void>;
}

export interface SqlReadersPageOptions {
  /** Same-origin proxy prefix. Default `/api/engine`. */
  engineBase?: string;
  /** Transport for the default client (tests). */
  fetch?: FetchLike;
  /** Replace the SQL readers client (tests, or a host with its own transport). */
  client?: SqlReadersClient;
  /** Replace the clipboard (tests, or a host without `navigator.clipboard`). */
  clipboard?: SqlReaderClipboard;
  /** Text for this page only, over the `sqlReaders` section of `ConsoleMessagesProvider`. */
  messages?: DeepPartial<SqlReadersMessages>;
  /**
   * Create every reader with these tenants and hide the tenants field. A UI
   * convenience; the host's server still decides what is allowed. An empty
   * list sends no tenants, which the engine reads as every tenant.
   */
  fixedTenants?: string[];
  /**
   * List readers only: no create form, no allowed-IPs editor, no revoke, and
   * those endpoints are never called. A note says readers are managed
   * elsewhere. A UI convenience; the host's server still decides what is
   * allowed. Default `false`.
   */
  readOnly?: boolean;
}

export interface SqlReadersPageProps extends SqlReadersPageOptions {
  context: ModuleRenderContext;
}

type Notice = { kind: "ok"; text: string } | { kind: "error"; title: string; error: unknown };

interface ListState {
  data: SqlReaderList | null;
  loading: boolean;
  error: unknown;
}

interface Draft {
  name: string;
  /** One tenant per line (or comma-separated). */
  tenants: string;
  /** Networks separated by lines, commas, or spaces. */
  allowedIps: string;
  connections: string;
}

interface IpEditor {
  role: string;
  text: string;
  error: string | null;
}

const EMPTY_DRAFT: Draft = { name: "", tenants: "", allowedIps: "", connections: String(SQL_READER_DEFAULT_CONNECTIONS) };
/** Tenant ids are written one per line or separated by commas; spaces stay part of an id. */
const TENANT_SEPARATORS = /[\n,]+/;

/** Load the list on mount and whenever `reload` changes. A newer load aborts the one before. */
function useReaderList(client: SqlReadersClient, reload: number): ListState {
  const [state, setState] = useState<ListState>({ data: null, loading: true, error: null });
  useEffect(() => {
    const controller = new AbortController();
    setState((previous) => ({ ...previous, loading: true, error: null }));
    client.list(controller.signal).then(
      (data) => {
        if (!controller.signal.aborted) setState({ data, loading: false, error: null });
      },
      (error: unknown) => {
        if (!controller.signal.aborted) setState({ data: null, loading: false, error });
      },
    );
    return () => controller.abort();
  }, [client, reload]);
  return state;
}

/**
 * SQL readers: read-only Postgres logins for reporting tools. A list, a
 * create form, the allowed networks of each reader, and revoke. The list
 * never carries a password; a new reader's password is shown once, in its
 * own panel, and dropped when that panel goes.
 */
export function SqlReadersPage({ messages, ...props }: SqlReadersPageProps) {
  return (
    <SectionMessages section="sqlReaders" messages={messages}>
      <SqlReadersView {...props} />
    </SectionMessages>
  );
}

function SqlReadersView({ engineBase, fetch: transport, client, clipboard, fixedTenants, readOnly = false }: SqlReadersPageProps) {
  const t = useConsoleMessages();
  const m = t.sqlReaders;
  const runtime = useConsoleRuntime();
  const readers = useMemo(
    () => client ?? createSqlReadersClient({ base: engineBase, fetch: transport, onUnauthorized: () => runtime.onUnauthorized() }),
    [client, engineBase, transport, runtime],
  );
  const copy = clipboard ?? defaultClipboard();

  const [reload, setReload] = useState(0);
  const list = useReaderList(readers, reload);
  const rows = list.data?.readers ?? [];
  const roles = rows.map((row) => row.role);

  const [pending, setPending] = useState(false);
  const [notice, setNotice] = useState<Notice | null>(null);
  const [confirming, setConfirming] = useState<string | null>(null);
  const [editor, setEditor] = useState<IpEditor | null>(null);
  /**
   * The reader just created. Its password lives only here, in this
   * component's state: never in the URL, in storage, or in a table row.
   * Dismiss, Refresh, another create, revoking that reader, or leaving the
   * page drops it.
   */
  const [issued, setIssued] = useState<CreatedSqlReader | null>(null);
  const [draft, setDraft] = useState<Draft>(EMPTY_DRAFT);
  const [draftError, setDraftError] = useState<string | null>(null);

  async function run(action: () => Promise<string>, failed: string): Promise<boolean> {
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
      setReload((count) => count + 1);
    }
    return ok;
  }

  function refresh() {
    setIssued(null);
    setReload((count) => count + 1);
  }

  async function create(event: FormEvent) {
    event.preventDefault();
    if (readOnly) return;
    const name = draft.name.trim();
    const problem = draftProblem(m, name, draft);
    if (problem) {
      setDraftError(problem);
      return;
    }
    setDraftError(null);
    setIssued(null);
    const tenants = fixedTenants ? [...fixedTenants] : splitList(draft.tenants, TENANT_SEPARATORS);
    const allowedIps = splitList(draft.allowedIps);
    const connections = Number(draft.connections.trim());
    const ok = await run(async () => {
      const created = await readers.create({ name, tenants, allowedIps, connections });
      setIssued(created);
      return format(m.created, { role: created.role });
    }, format(m.notCreated, { name }));
    if (ok) setDraft(EMPTY_DRAFT);
  }

  async function saveIps(event: FormEvent, row: SqlReaderEntry) {
    event.preventDefault();
    if (readOnly || !editor || editor.role !== row.role) return;
    const allowedIps = splitList(editor.text);
    if (allowedIps.length > SQL_READER_MAX_ALLOWED_IPS) {
      setEditor({ ...editor, error: format(m.problems.tooManyIps, { max: SQL_READER_MAX_ALLOWED_IPS }) });
      return;
    }
    const ok = await run(async () => {
      await readers.setAllowedIps(sqlReaderReference(row.role, roles), allowedIps);
      return format(allowedIps.length === 0 ? m.ipsCleared : m.ipsSaved, { role: row.role });
    }, format(m.ipsNotSaved, { role: row.role }));
    if (ok) setEditor(null);
  }

  async function revoke(row: SqlReaderEntry) {
    if (readOnly) return;
    setIssued((previous) => (previous?.role === row.role ? null : previous));
    if (editor?.role === row.role) setEditor(null);
    await run(async () => {
      await readers.revoke(sqlReaderReference(row.role, roles));
      return format(m.revoked, { role: row.role });
    }, format(m.notRevoked, { role: row.role }));
  }

  return (
    <div className="vc-page vc-page-sql-readers">
      <header className="vc-keys-head">
        <h1>{m.title}</h1>
        <p className="vc-hint">{rich(m.intro)}</p>
        {readOnly && (
          <p className="vc-hint vc-page-read-only" role="note">
            {rich(m.readOnly)}
          </p>
        )}
        <div className="vc-keys-toolbar">
          <button type="button" className="vc-button" disabled={list.loading} onClick={refresh}>
            {t.common.refresh}
          </button>
        </div>
      </header>

      {list.data?.hardening && list.data.hardening.status !== "ok" && <HardeningWarning hardening={list.data.hardening} />}

      {!readOnly && (
        <section className="vc-keys-section" aria-labelledby="vc-sql-create-title">
          <h2 id="vc-sql-create-title">{m.create.heading}</h2>
          {/* noValidate: the page checks the fields itself and says what is wrong in its own words. */}
          <form className="vc-keys-form" aria-label={m.create.formLabel} noValidate onSubmit={create}>
            <label className="vc-keys-field">
              <span className="vc-label">{m.create.name}</span>
              <input
                className="vc-input"
                name="name"
                autoComplete="off"
                spellCheck={false}
                placeholder={m.create.namePlaceholder}
                maxLength={SQL_READER_NAME_MAX_LENGTH}
                value={draft.name}
                onChange={(event) => setDraft((previous) => ({ ...previous, name: event.target.value }))}
              />
            </label>
            <label className="vc-keys-field vc-sql-connections">
              <span className="vc-label">{m.create.connections}</span>
              <input
                className="vc-input"
                name="connections"
                type="number"
                inputMode="numeric"
                min={1}
                max={SQL_READER_MAX_CONNECTIONS}
                step={1}
                value={draft.connections}
                onChange={(event) => setDraft((previous) => ({ ...previous, connections: event.target.value }))}
              />
            </label>
            {fixedTenants === undefined && (
              <label className="vc-keys-field vc-sql-list-field">
                <span className="vc-label">{m.create.tenants}</span>
                <textarea
                  className="vc-input vc-sql-textarea"
                  name="tenants"
                  rows={2}
                  spellCheck={false}
                  placeholder={m.create.tenantsPlaceholder}
                  value={draft.tenants}
                  onChange={(event) => setDraft((previous) => ({ ...previous, tenants: event.target.value }))}
                />
              </label>
            )}
            <label className="vc-keys-field vc-sql-list-field">
              <span className="vc-label">{m.create.allowedIps}</span>
              <textarea
                className="vc-input vc-sql-textarea"
                name="allowedIps"
                rows={2}
                spellCheck={false}
                placeholder={m.create.allowedIpsPlaceholder}
                value={draft.allowedIps}
                onChange={(event) => setDraft((previous) => ({ ...previous, allowedIps: event.target.value }))}
              />
            </label>
            <div className="vc-keys-actions">
              <button type="submit" className="vc-button vc-button-primary" disabled={pending}>
                {m.create.submit}
              </button>
            </div>
            {draftError && (
              <p className="vc-error vc-keys-invalid" role="alert">
                {draftError}
              </p>
            )}
            <p className="vc-hint vc-keys-form-hint">
              {rich(fixedTenants === undefined ? m.create.hint : m.create.hintFixedTenants, {
                maxName: SQL_READER_NAME_MAX_LENGTH,
                maxConnections: SQL_READER_MAX_CONNECTIONS,
                maxIps: SQL_READER_MAX_ALLOWED_IPS,
                tenants: fixedTenants?.length ? fixedTenants.join(", ") : m.allTenants,
              })}
            </p>
          </form>

          {issued && <IssuedPanel key={issued.role} created={issued} clipboard={copy} onDismiss={() => setIssued(null)} />}
        </section>
      )}

      <section className="vc-keys-section" aria-labelledby="vc-sql-list-title">
        <h2 id="vc-sql-list-title">{m.list.heading}</h2>
        <p className="vc-hint">{rich(m.list.hint)}</p>

        <p className="vc-keys-status" role="status" aria-label={m.list.statusLabel} aria-live="polite">
          {notice?.kind === "ok" ? notice.text : pending ? t.common.working : ""}
        </p>
        {notice?.kind === "error" && <ErrorNotice title={notice.title} error={notice.error} />}

        <ReaderTable
          list={list}
          rows={rows}
          readOnly={readOnly}
          pending={pending}
          confirming={confirming}
          editor={editor}
          onAskRevoke={(role) => setConfirming(role)}
          onCancelRevoke={() => setConfirming(null)}
          onRevoke={(row) => void revoke(row)}
          onEdit={(row) => setEditor({ role: row.role, text: row.allowedIps.join("\n"), error: null })}
          onEditText={(text) => setEditor((previous) => (previous ? { ...previous, text, error: null } : previous))}
          onCancelEdit={() => setEditor(null)}
          onSaveIps={(event, row) => void saveIps(event, row)}
        />
      </section>
    </div>
  );
}

/** A reason to refuse the create form before any request, or `null`. The engine checks everything again. */
function draftProblem(m: SqlReadersMessages, name: string, draft: Draft): string | null {
  const p = m.problems;
  if (name === "") return p.nameRequired;
  if (name === SQL_READER_RESERVED_NAME) return format(p.nameReserved, { name: SQL_READER_RESERVED_NAME });
  if (!SQL_READER_NAME_PATTERN.test(name)) {
    return format(p.nameInvalid, { max: SQL_READER_NAME_MAX_LENGTH });
  }
  const connections = draft.connections.trim();
  if (!/^\d+$/.test(connections) || Number(connections) < 1 || Number(connections) > SQL_READER_MAX_CONNECTIONS) {
    return format(p.connections, { max: SQL_READER_MAX_CONNECTIONS });
  }
  if (splitList(draft.allowedIps).length > SQL_READER_MAX_ALLOWED_IPS) {
    return format(p.tooManyIps, { max: SQL_READER_MAX_ALLOWED_IPS });
  }
  return null;
}

function HardeningWarning({ hardening }: { hardening: SqlHardening }) {
  const m = useConsoleMessages().sqlReaders.hardening;
  return (
    <div className="vc-sql-hardening" role="note" aria-label={m.label}>
      <p className="vc-sql-hardening-title">{rich(m.title, { status: hardening.status })}</p>
      <p>{rich(m.body)}</p>
      {hardening.missing.length > 0 && (
        <>
          <p>{m.stillMissing}</p>
          <ul className="vc-sql-missing" aria-label={m.missingLabel}>
            {hardening.missing.map((item) => (
              <li key={item}>
                <code>{item}</code>
              </li>
            ))}
          </ul>
        </>
      )}
    </div>
  );
}

function IssuedPanel({
  created,
  clipboard,
  onDismiss,
}: {
  created: CreatedSqlReader;
  clipboard: SqlReaderClipboard | null;
  onDismiss: () => void;
}) {
  const t = useConsoleMessages();
  const m = t.sqlReaders.issued;
  const none = t.sqlReaders.none;
  const [copied, setCopied] = useState<"idle" | "copied" | "failed">("idle");

  async function copy() {
    if (!clipboard) {
      setCopied("failed");
      return;
    }
    try {
      await clipboard.writeText(created.password);
      setCopied("copied");
    } catch {
      setCopied("failed");
    }
  }

  return (
    <div className="vc-keys-issued" role="region" aria-label={m.region}>
      <p className="vc-keys-issued-title">{rich(m.title, { role: <span className="vc-keys-mono">{created.role}</span> })}</p>
      <p className="vc-keys-issued-warning" role="note">
        {m.warning}
      </p>
      <dl className="vc-sql-details" aria-label={m.detailsLabel}>
        <div>
          <dt>{m.user}</dt>
          <dd className="vc-keys-mono">{created.role}</dd>
        </div>
        <div>
          <dt>{m.database}</dt>
          <dd className="vc-keys-mono">{created.database}</dd>
        </div>
        <div>
          <dt>{m.schema}</dt>
          <dd className="vc-keys-mono">{created.schema}</dd>
        </div>
        <div>
          <dt>{m.password}</dt>
          <dd>
            <pre className="vc-keys-secret" aria-label={format(m.passwordLabel, { role: created.role })}>
              {created.password}
            </pre>
          </dd>
        </div>
        <div>
          <dt>{m.tenants}</dt>
          <dd>{created.tenants === null ? t.sqlReaders.allTenants : created.tenants.join(", ")}</dd>
        </div>
        <div>
          <dt>{m.allowedIps}</dt>
          <dd>{created.allowedIps.length === 0 ? none : created.allowedIps.join(", ")}</dd>
        </div>
        <div>
          <dt>{m.connections}</dt>
          <dd>{created.connections}</dd>
        </div>
      </dl>
      <p className="vc-hint">{rich(m.hostHint)}</p>
      {created.skipped.length > 0 && (
        <div className="vc-sql-skipped">
          <p className="vc-hint">{m.skipped}</p>
          <ul aria-label={m.skippedLabel}>
            {created.skipped.map((item) => (
              <li key={item}>{item}</li>
            ))}
          </ul>
        </div>
      )}
      <div className="vc-keys-issued-actions">
        <button type="button" className="vc-button vc-button-primary" onClick={() => void copy()}>
          {m.copyPassword}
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

interface ReaderTableProps {
  list: ListState;
  rows: SqlReaderEntry[];
  /** No actions column: no allowed-IPs editor and no revoke. */
  readOnly: boolean;
  pending: boolean;
  confirming: string | null;
  editor: IpEditor | null;
  onAskRevoke: (role: string) => void;
  onCancelRevoke: () => void;
  onRevoke: (row: SqlReaderEntry) => void;
  onEdit: (row: SqlReaderEntry) => void;
  onEditText: (text: string) => void;
  onCancelEdit: () => void;
  onSaveIps: (event: FormEvent, row: SqlReaderEntry) => void;
}

function ReaderTable(props: ReaderTableProps) {
  const { list, rows, readOnly } = props;
  const t = useConsoleMessages();
  const m = t.sqlReaders.list;
  if (list.error !== null) return <ErrorNotice title={m.loadFailed} error={list.error} />;
  if (list.loading && list.data === null) return <p className="vc-keys-empty">{t.common.loading}</p>;
  if (rows.length === 0) return <p className="vc-keys-empty">{readOnly ? m.emptyReadOnly : m.empty}</p>;
  const headers = [m.columns.role, m.columns.tenants, m.columns.allowedIps, m.columns.created, m.columns.status];
  if (!readOnly) headers.push(m.columns.actions);
  return (
    <div className="vc-keys-table-wrap">
      <table className="vc-keys-table" aria-label={m.tableLabel}>
        <thead>
          <tr>
            {headers.map((header) => (
              <th key={header} scope="col">
                {header}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {rows.map((row) => (
            <ReaderRow key={row.role} row={row} {...props} />
          ))}
        </tbody>
      </table>
    </div>
  );
}

function ReaderRow({
  row,
  readOnly,
  pending,
  confirming,
  editor,
  onAskRevoke,
  onCancelRevoke,
  onRevoke,
  onEdit,
  onEditText,
  onCancelEdit,
  onSaveIps,
}: ReaderTableProps & { row: SqlReaderEntry }) {
  const t = useConsoleMessages();
  const m = t.sqlReaders;
  const editing = editor?.role === row.role ? editor : null;
  return (
    <tr className="vc-keys-row" data-role={row.role}>
      <td className="vc-keys-mono vc-keys-name">{row.role}</td>
      <td>
        {row.tenants === null ? (
          <span className="vc-keys-none">{m.allTenants}</span>
        ) : row.tenants.length === 0 ? (
          <span className="vc-keys-none">{m.none}</span>
        ) : (
          <Chips items={row.tenants} />
        )}
      </td>
      <td>
        {editing ? (
          <form className="vc-sql-ip-editor" aria-label={format(m.ipEditor.label, { role: row.role })} onSubmit={(event) => onSaveIps(event, row)}>
            <label>
              <span className="vc-label">{m.ipEditor.field}</span>
              <textarea
                className="vc-input vc-sql-textarea"
                rows={3}
                spellCheck={false}
                value={editing.text}
                onChange={(event) => onEditText(event.target.value)}
              />
            </label>
            <span className="vc-hint">{rich(m.ipEditor.hint)}</span>
            {editing.error && (
              <span className="vc-error" role="alert">
                {editing.error}
              </span>
            )}
            <div className="vc-sql-ip-actions">
              <button type="submit" className="vc-button vc-button-primary" disabled={pending}>
                {m.ipEditor.save}
              </button>
              <button type="button" className="vc-button vc-button-ghost" onClick={onCancelEdit}>
                {t.common.cancel}
              </button>
            </div>
          </form>
        ) : row.allowedIps.length === 0 ? (
          <span className="vc-keys-none">{m.none}</span>
        ) : (
          <Chips items={row.allowedIps} />
        )}
      </td>
      <td className="vc-keys-time">
        <TimeText value={row.createdAt} />
      </td>
      <td>
        <ReaderStatus row={row} />
      </td>
      {!readOnly && (
        <td className="vc-keys-row-actions">
          {confirming === row.role ? (
            <div className="vc-keys-confirm" role="group" aria-label={format(m.confirmLabel, { role: row.role })}>
              <span>{m.confirmRevoke}</span>
              <button type="button" className="vc-button vc-keys-danger" disabled={pending} onClick={() => onRevoke(row)}>
                {t.common.revoke}
              </button>
              <button type="button" className="vc-button vc-button-ghost" onClick={onCancelRevoke}>
                {t.common.cancel}
              </button>
            </div>
          ) : (
            <div className="vc-sql-row-actions">
              {!editing && (
                <button type="button" className="vc-button" aria-label={format(m.ipEditor.editLabel, { role: row.role })} disabled={pending} onClick={() => onEdit(row)}>
                  {m.ipEditor.edit}
                </button>
              )}
              <button type="button" className="vc-button" aria-label={format(m.revokeLabel, { role: row.role })} disabled={pending} onClick={() => onAskRevoke(row.role)}>
                {t.common.revoke}
              </button>
            </div>
          )}
        </td>
      )}
    </tr>
  );
}

function ReaderStatus({ row }: { row: SqlReaderEntry }) {
  const t = useConsoleMessages();
  const m = t.sqlReaders.status;
  if (!row.roleExists) {
    return (
      <span className="vc-keys-badge vc-keys-badge-revoked" title={m.roleMissingTitle}>
        {m.roleMissing}
      </span>
    );
  }
  if (row.login === false) {
    return (
      <span className="vc-keys-badge vc-keys-badge-revoked" title={m.loginDisabledTitle}>
        {m.loginDisabled}
      </span>
    );
  }
  return <span className="vc-keys-badge vc-keys-badge-active">{t.common.active}</span>;
}

function Chips({ items }: { items: string[] }) {
  return (
    <span className="vc-sql-chips">
      {items.map((item) => (
        <span key={item} className="vc-keys-scope">
          {item}
        </span>
      ))}
    </span>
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
  if (!(error instanceof SqlReadersRequestError)) return { title: m.unknown, detail: null };
  switch (error.kind) {
    case "invalid_reference":
      return { title: t.sqlReaders.invalidReference, detail: null };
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

function defaultClipboard(): SqlReaderClipboard | null {
  const clipboard = typeof navigator === "undefined" ? undefined : navigator.clipboard;
  return clipboard ? { writeText: (text) => clipboard.writeText(text) } : null;
}

/** The `sql-readers` capability, mounted at `/sql-readers`. */
export function sqlReadersModule(options: SqlReadersPageOptions = {}): ConsoleModule {
  return {
    id: "sql-readers",
    title: options.messages?.title ?? en.sqlReaders.title,
    path: "/sql-readers",
    render: (context) => <SqlReadersPage context={context} {...options} />,
  };
}
