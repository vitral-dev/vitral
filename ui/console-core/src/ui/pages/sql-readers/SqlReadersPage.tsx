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
export function SqlReadersPage({ engineBase, fetch: transport, client, clipboard }: SqlReadersPageProps) {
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
    const name = draft.name.trim();
    const problem = draftProblem(name, draft);
    if (problem) {
      setDraftError(problem);
      return;
    }
    setDraftError(null);
    setIssued(null);
    const tenants = splitList(draft.tenants, TENANT_SEPARATORS);
    const allowedIps = splitList(draft.allowedIps);
    const connections = Number(draft.connections.trim());
    const ok = await run(async () => {
      const created = await readers.create({ name, tenants, allowedIps, connections });
      setIssued(created);
      return `Created the SQL reader ${created.role}.`;
    }, `The SQL reader ${name} was not created.`);
    if (ok) setDraft(EMPTY_DRAFT);
  }

  async function saveIps(event: FormEvent, row: SqlReaderEntry) {
    event.preventDefault();
    if (!editor || editor.role !== row.role) return;
    const allowedIps = splitList(editor.text);
    if (allowedIps.length > SQL_READER_MAX_ALLOWED_IPS) {
      setEditor({ ...editor, error: `At most ${SQL_READER_MAX_ALLOWED_IPS} networks per reader.` });
      return;
    }
    const ok = await run(async () => {
      await readers.setAllowedIps(sqlReaderReference(row.role, roles), allowedIps);
      return allowedIps.length === 0 ? `Cleared the allowed IPs of ${row.role}.` : `Saved the allowed IPs of ${row.role}.`;
    }, `The allowed IPs of ${row.role} were not saved.`);
    if (ok) setEditor(null);
  }

  async function revoke(row: SqlReaderEntry) {
    setIssued((previous) => (previous?.role === row.role ? null : previous));
    if (editor?.role === row.role) setEditor(null);
    await run(async () => {
      await readers.revoke(sqlReaderReference(row.role, roles));
      return `Revoked the SQL reader ${row.role}. Its role is dropped and its sessions are closed.`;
    }, `The SQL reader ${row.role} was not revoked.`);
  }

  return (
    <div className="vc-page vc-page-sql-readers">
      <header className="vc-keys-head">
        <h1>SQL readers</h1>
        <p className="vc-hint">
          Read-only Postgres logins for reporting tools such as Metabase or Looker. A reader sees the <code>vitral_read</code> views of
          this deployment and cannot write: writes still go through mutations. The password is shown only once, when the reader is
          created. Only the admin token creates, changes, or revokes readers.
        </p>
        <div className="vc-keys-toolbar">
          <button type="button" className="vc-button" disabled={list.loading} onClick={refresh}>
            Refresh
          </button>
        </div>
      </header>

      {list.data?.hardening && list.data.hardening.status !== "ok" && <HardeningWarning hardening={list.data.hardening} />}

      <section className="vc-keys-section" aria-labelledby="vc-sql-create-title">
        <h2 id="vc-sql-create-title">Create a reader</h2>
        {/* noValidate: the page checks the fields itself and says what is wrong in its own words. */}
        <form className="vc-keys-form" aria-label="Create a SQL reader" noValidate onSubmit={create}>
          <label className="vc-keys-field">
            <span className="vc-label">Name</span>
            <input
              className="vc-input"
              name="name"
              autoComplete="off"
              spellCheck={false}
              placeholder="metabase"
              maxLength={SQL_READER_NAME_MAX_LENGTH}
              value={draft.name}
              onChange={(event) => setDraft((previous) => ({ ...previous, name: event.target.value }))}
            />
          </label>
          <label className="vc-keys-field vc-sql-connections">
            <span className="vc-label">Connections</span>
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
          <label className="vc-keys-field vc-sql-list-field">
            <span className="vc-label">Tenants (optional)</span>
            <textarea
              className="vc-input vc-sql-textarea"
              name="tenants"
              rows={2}
              spellCheck={false}
              placeholder="All tenants. One per line."
              value={draft.tenants}
              onChange={(event) => setDraft((previous) => ({ ...previous, tenants: event.target.value }))}
            />
          </label>
          <label className="vc-keys-field vc-sql-list-field">
            <span className="vc-label">Allowed IPs (optional)</span>
            <textarea
              className="vc-input vc-sql-textarea"
              name="allowedIps"
              rows={2}
              spellCheck={false}
              placeholder="203.0.113.0/24, 198.51.100.7"
              value={draft.allowedIps}
              onChange={(event) => setDraft((previous) => ({ ...previous, allowedIps: event.target.value }))}
            />
          </label>
          <div className="vc-keys-actions">
            <button type="submit" className="vc-button vc-button-primary" disabled={pending}>
              Create reader
            </button>
          </div>
          {draftError && (
            <p className="vc-error vc-keys-invalid" role="alert">
              {draftError}
            </p>
          )}
          <p className="vc-hint vc-keys-form-hint">
            Name: 1 to {SQL_READER_NAME_MAX_LENGTH} lowercase letters, digits, or <code>_</code>, starting with a letter; the Postgres
            user is <code>&lt;database&gt;_&lt;name&gt;</code>. Without tenants the reader sees every tenant, including the{" "}
            <code>members</code> table. Connections: 1 to {SQL_READER_MAX_CONNECTIONS} at once. Allowed IPs: up to{" "}
            {SQL_READER_MAX_ALLOWED_IPS} networks (<code>1.2.3.4</code> counts as <code>/32</code>). To change the password or the tenants,
            revoke the reader and create it again.
          </p>
        </form>

        {issued && <IssuedPanel key={issued.role} created={issued} clipboard={copy} onDismiss={() => setIssued(null)} />}
      </section>

      <section className="vc-keys-section" aria-labelledby="vc-sql-list-title">
        <h2 id="vc-sql-list-title">Readers</h2>
        <p className="vc-hint">
          The engine stores the allowed IPs of each reader. If you use <code>vitral sql-door</code>, it only admits a reader from the
          networks in its list, and an empty list admits none. On a self-hosted install, a direct connection to Postgres is decided by{" "}
          <code>pg_hba.conf</code>, not by this list. Changing the list does not change the password.
        </p>

        <p className="vc-keys-status" role="status" aria-label="Status of SQL readers" aria-live="polite">
          {notice?.kind === "ok" ? notice.text : pending ? "Working…" : ""}
        </p>
        {notice?.kind === "error" && <ErrorNotice title={notice.title} error={notice.error} />}

        <ReaderTable
          list={list}
          rows={rows}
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
function draftProblem(name: string, draft: Draft): string | null {
  if (name === "") return "Enter a name for the reader.";
  if (name === SQL_READER_RESERVED_NAME) return `${SQL_READER_RESERVED_NAME} is reserved for the data browser. Choose another name.`;
  if (!SQL_READER_NAME_PATTERN.test(name)) {
    return `Use 1 to ${SQL_READER_NAME_MAX_LENGTH} lowercase letters, digits, or _, starting with a letter.`;
  }
  const connections = draft.connections.trim();
  if (!/^\d+$/.test(connections) || Number(connections) < 1 || Number(connections) > SQL_READER_MAX_CONNECTIONS) {
    return `Connections must be a whole number from 1 to ${SQL_READER_MAX_CONNECTIONS}.`;
  }
  if (splitList(draft.allowedIps).length > SQL_READER_MAX_ALLOWED_IPS) {
    return `At most ${SQL_READER_MAX_ALLOWED_IPS} networks per reader.`;
  }
  return null;
}

function HardeningWarning({ hardening }: { hardening: SqlHardening }) {
  return (
    <div className="vc-sql-hardening" role="note" aria-label="Database hardening">
      <p className="vc-sql-hardening-title">This database is not hardened yet (status: {hardening.status}).</p>
      <p>
        Creating a reader can fail with a conflict (409) until a Postgres superuser runs{" "}
        <code>vitral sql harden --print | psql -v ON_ERROR_STOP=1 -d "$DATABASE"</code> on this database. When the engine's role is not
        a superuser, the superuser must also run it on <code>template1</code>. <code>vitral sql harden --check</code> tells you when it
        is done. Existing readers stay up. See <code>docs/operations/sql-read.md</code>.
      </p>
      {hardening.missing.length > 0 && (
        <>
          <p>Still missing:</p>
          <ul className="vc-sql-missing" aria-label="Missing hardening steps">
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
    <div className="vc-keys-issued" role="region" aria-label="New SQL reader">
      <p className="vc-keys-issued-title">
        New SQL reader <span className="vc-keys-mono">{created.role}</span>
      </p>
      <p className="vc-keys-issued-warning" role="note">
        Copy the password now. It will not be shown again: the engine does not store it. If you lose it, revoke the reader and create
        another.
      </p>
      <dl className="vc-sql-details" aria-label="Connection details">
        <div>
          <dt>User</dt>
          <dd className="vc-keys-mono">{created.role}</dd>
        </div>
        <div>
          <dt>Database</dt>
          <dd className="vc-keys-mono">{created.database}</dd>
        </div>
        <div>
          <dt>Schema</dt>
          <dd className="vc-keys-mono">{created.schema}</dd>
        </div>
        <div>
          <dt>Password</dt>
          <dd>
            <pre className="vc-keys-secret" aria-label={`The password of ${created.role}`}>
              {created.password}
            </pre>
          </dd>
        </div>
        <div>
          <dt>Tenants</dt>
          <dd>{created.tenants === null ? "All tenants" : created.tenants.join(", ")}</dd>
        </div>
        <div>
          <dt>Allowed IPs</dt>
          <dd>{created.allowedIps.length === 0 ? "None" : created.allowedIps.join(", ")}</dd>
        </div>
        <div>
          <dt>Connections</dt>
          <dd>{created.connections}</dd>
        </div>
      </dl>
      <p className="vc-hint">
        Host and port are those of your Postgres server; the engine does not return them. The user already has the schema as its{" "}
        <code>search_path</code>.
      </p>
      {created.skipped.length > 0 && (
        <div className="vc-sql-skipped">
          <p className="vc-hint">Not exposed as views (as the engine reported):</p>
          <ul aria-label="Skipped tables and fields">
            {created.skipped.map((item) => (
              <li key={item}>{item}</li>
            ))}
          </ul>
        </div>
      )}
      <div className="vc-keys-issued-actions">
        <button type="button" className="vc-button vc-button-primary" onClick={() => void copy()}>
          Copy password
        </button>
        <button type="button" className="vc-button" onClick={onDismiss}>
          Dismiss
        </button>
        <span className="vc-keys-status" role="status" aria-live="polite">
          {copied === "copied" ? "Copied to the clipboard." : copied === "failed" ? "Could not copy. Select the password and copy it by hand." : ""}
        </span>
      </div>
    </div>
  );
}

interface ReaderTableProps {
  list: ListState;
  rows: SqlReaderEntry[];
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
  const { list, rows } = props;
  if (list.error !== null) return <ErrorNotice title="The SQL readers could not be loaded." error={list.error} />;
  if (list.loading && list.data === null) return <p className="vc-keys-empty">Loading…</p>;
  if (rows.length === 0) return <p className="vc-keys-empty">No SQL readers yet. Create one above, or run vitral sql readers create NAME.</p>;
  return (
    <div className="vc-keys-table-wrap">
      <table className="vc-keys-table" aria-label="SQL readers">
        <thead>
          <tr>
            {["Role", "Tenants", "Allowed IPs", "Created (UTC)", "Status", "Actions"].map((header) => (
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
  const editing = editor?.role === row.role ? editor : null;
  return (
    <tr className="vc-keys-row" data-role={row.role}>
      <td className="vc-keys-mono vc-keys-name">{row.role}</td>
      <td>
        {row.tenants === null ? (
          <span className="vc-keys-none">All tenants</span>
        ) : row.tenants.length === 0 ? (
          <span className="vc-keys-none">None</span>
        ) : (
          <Chips items={row.tenants} />
        )}
      </td>
      <td>
        {editing ? (
          <form className="vc-sql-ip-editor" aria-label={`Allowed IPs of ${row.role}`} onSubmit={(event) => onSaveIps(event, row)}>
            <label>
              <span className="vc-label">Allowed IPs</span>
              <textarea
                className="vc-input vc-sql-textarea"
                rows={3}
                spellCheck={false}
                value={editing.text}
                onChange={(event) => onEditText(event.target.value)}
              />
            </label>
            <span className="vc-hint">One per line, or separated by commas. An empty list saves no networks, and <code>vitral sql-door</code> then admits this reader from none.</span>
            {editing.error && (
              <span className="vc-error" role="alert">
                {editing.error}
              </span>
            )}
            <div className="vc-sql-ip-actions">
              <button type="submit" className="vc-button vc-button-primary" disabled={pending}>
                Save
              </button>
              <button type="button" className="vc-button vc-button-ghost" onClick={onCancelEdit}>
                Cancel
              </button>
            </div>
          </form>
        ) : row.allowedIps.length === 0 ? (
          <span className="vc-keys-none">None</span>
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
      <td className="vc-keys-row-actions">
        {confirming === row.role ? (
          <div className="vc-keys-confirm" role="group" aria-label={`Confirm revoking ${row.role}`}>
            <span>Revoke this reader? Its role is dropped and its sessions are closed. This cannot be undone.</span>
            <button type="button" className="vc-button vc-keys-danger" disabled={pending} onClick={() => onRevoke(row)}>
              Revoke
            </button>
            <button type="button" className="vc-button vc-button-ghost" onClick={onCancelRevoke}>
              Cancel
            </button>
          </div>
        ) : (
          <div className="vc-sql-row-actions">
            {!editing && (
              <button type="button" className="vc-button" aria-label={`Edit allowed IPs of ${row.role}`} disabled={pending} onClick={() => onEdit(row)}>
                Edit IPs
              </button>
            )}
            <button type="button" className="vc-button" aria-label={`Revoke ${row.role}`} disabled={pending} onClick={() => onAskRevoke(row.role)}>
              Revoke
            </button>
          </div>
        )}
      </td>
    </tr>
  );
}

function ReaderStatus({ row }: { row: SqlReaderEntry }) {
  if (!row.roleExists) {
    return (
      <span className="vc-keys-badge vc-keys-badge-revoked" title="The role is not on this Postgres server (for example after a restore elsewhere). Revoke it and create it again.">
        Role missing
      </span>
    );
  }
  if (row.login === false) {
    return (
      <span className="vc-keys-badge vc-keys-badge-revoked" title="The role cannot log in (the engine disables a reader that took an advisory lock). Revoke it and create another.">
        Login disabled
      </span>
    );
  }
  return <span className="vc-keys-badge vc-keys-badge-active">Active</span>;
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
  if (!(error instanceof SqlReadersRequestError)) return { title: "Something went wrong.", detail: null };
  switch (error.kind) {
    case "invalid_reference":
      return { title: "That is not a reader name or role.", detail: null };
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

function defaultClipboard(): SqlReaderClipboard | null {
  const clipboard = typeof navigator === "undefined" ? undefined : navigator.clipboard;
  return clipboard ? { writeText: (text) => clipboard.writeText(text) } : null;
}

/** The `sql-readers` capability, mounted at `/sql-readers`. */
export function sqlReadersModule(options: SqlReadersPageOptions = {}): ConsoleModule {
  return {
    id: "sql-readers",
    title: "SQL readers",
    path: "/sql-readers",
    render: (context) => <SqlReadersPage context={context} {...options} />,
  };
}
