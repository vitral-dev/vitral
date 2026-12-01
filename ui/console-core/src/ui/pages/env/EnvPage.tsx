import { useEffect, useMemo, useRef, useState, type FormEvent } from "react";
import type { FetchLike } from "../../../client/http";
import {
  createEnvClient,
  ENV_NAME_MAX_LENGTH,
  ENV_VALUE_MAX_BYTES,
  EnvRequestError,
  isTableSource,
  isValidEnvName,
  type EnvClient,
  type EnvVarEntry,
} from "../../../client/env";
import type { ConsoleModule, ModuleRenderContext } from "../../../registry";
import { useConsoleRuntime } from "../../shell/runtime";

export interface EnvPageOptions {
  /** Same-origin proxy prefix. Default `/api/engine`. */
  engineBase?: string;
  /** Transport for the default client (tests). */
  fetch?: FetchLike;
  /** Replace the env client (tests, or a host with its own transport). */
  client?: EnvClient;
}

export interface EnvPageProps extends EnvPageOptions {
  context: ModuleRenderContext;
}

/** A value on screen. It lives only in this component's state: never in the URL or in storage. */
type Reveal = { status: "loading" } | { status: "shown"; value: string } | { status: "error"; error: unknown };

type Notice = { kind: "ok"; text: string } | { kind: "error"; title: string; error: unknown };

interface Draft {
  name: string;
  value: string;
}

const EMPTY_DRAFT: Draft = { name: "", value: "" };

/**
 * The environment variables scene functions read. The list carries names,
 * sources, and update times only; a value is fetched when the operator
 * reveals that one variable, and dropped when it is hidden, changed, or
 * removed. Writes go to the engine's encrypted table.
 */
export function EnvPage({ engineBase, fetch: transport, client }: EnvPageProps) {
  const runtime = useConsoleRuntime();
  const env = useMemo(
    () => client ?? createEnvClient({ base: engineBase, fetch: transport, onUnauthorized: () => runtime.onUnauthorized() }),
    [client, engineBase, transport, runtime],
  );

  const [rows, setRows] = useState<EnvVarEntry[]>([]);
  const [loading, setLoading] = useState(true);
  const [listError, setListError] = useState<unknown>(null);
  const [reload, setReload] = useState(0);
  // A Map, not an object: a variable may be named `constructor` or `toString`.
  const [revealed, setRevealed] = useState<ReadonlyMap<string, Reveal>>(() => new Map());
  const reveals = useRef(new Map<string, AbortController>());
  const [draft, setDraft] = useState<Draft>(EMPTY_DRAFT);
  const [draftError, setDraftError] = useState<string | null>(null);
  const [notice, setNotice] = useState<Notice | null>(null);
  const [pending, setPending] = useState(false);
  const [confirming, setConfirming] = useState<string | null>(null);
  const valueField = useRef<HTMLTextAreaElement>(null);

  function hide(name: string) {
    reveals.current.get(name)?.abort();
    reveals.current.delete(name);
    setRevealed((previous) => {
      if (!previous.has(name)) return previous;
      const next = new Map(previous);
      next.delete(name);
      return next;
    });
  }

  function hideAll() {
    for (const controller of reveals.current.values()) controller.abort();
    reveals.current.clear();
    setRevealed(new Map());
  }

  function reveal(name: string) {
    reveals.current.get(name)?.abort();
    const controller = new AbortController();
    reveals.current.set(name, controller);
    const put = (state: Reveal) => setRevealed((previous) => new Map(previous).set(name, state));
    put({ status: "loading" });
    env.get(name, controller.signal).then(
      (result) => {
        if (controller.signal.aborted) return;
        reveals.current.delete(name);
        put({ status: "shown", value: result.value });
      },
      (error: unknown) => {
        if (controller.signal.aborted) return;
        reveals.current.delete(name);
        put({ status: "error", error });
      },
    );
  }

  // Leaving the page drops every pending reveal.
  useEffect(() => {
    const pendingReveals = reveals.current;
    return () => {
      for (const controller of pendingReveals.values()) controller.abort();
      pendingReveals.clear();
    };
  }, []);

  useEffect(() => {
    const controller = new AbortController();
    setLoading(true);
    setListError(null);
    env.list(controller.signal).then(
      (next) => {
        if (controller.signal.aborted) return;
        setRows(next);
        setLoading(false);
        // A variable that is gone takes its revealed value with it.
        const names = new Set(next.map((row) => row.name));
        for (const [name, pendingReveal] of reveals.current) {
          if (!names.has(name)) {
            pendingReveal.abort();
            reveals.current.delete(name);
          }
        }
        setRevealed((previous) => {
          const kept = [...previous].filter(([name]) => names.has(name));
          return kept.length === previous.size ? previous : new Map(kept);
        });
      },
      (error: unknown) => {
        if (controller.signal.aborted) return;
        setRows([]);
        setListError(error);
        setLoading(false);
      },
    );
    return () => controller.abort();
  }, [env, reload]);

  function refresh() {
    hideAll();
    setReload((count) => count + 1);
  }

  /** Run a write; afterwards the list is read again and that name's value leaves the screen, whatever the outcome. */
  async function write(name: string, run: () => Promise<void>, done: string, failed: string): Promise<boolean> {
    setPending(true);
    setNotice(null);
    let ok = false;
    try {
      await run();
      ok = true;
      setNotice({ kind: "ok", text: done });
    } catch (error) {
      setNotice({ kind: "error", title: failed, error });
    } finally {
      hide(name);
      setPending(false);
      setReload((count) => count + 1);
    }
    return ok;
  }

  async function save(event: FormEvent) {
    event.preventDefault();
    const name = draft.name.trim();
    if (!isValidEnvName(name)) {
      setDraftError(`A name starts with a letter and has only letters, digits, and _ (up to ${ENV_NAME_MAX_LENGTH} characters).`);
      return;
    }
    setDraftError(null);
    const overrides = rows.some((row) => row.name === name && row.source === "container");
    const ok = await write(
      name,
      () => env.set(name, draft.value),
      overrides ? `Saved ${name} to the table. It now overrides the container value.` : `Saved ${name} to the table.`,
      `${name} was not saved.`,
    );
    if (ok) setDraft(EMPTY_DRAFT);
  }

  async function remove(row: EnvVarEntry) {
    setConfirming(null);
    await write(
      row.name,
      () => env.remove(row.name),
      row.source === "table (overrides container)"
        ? `Removed ${row.name} from the table. Scenes see the container value again.`
        : `Removed ${row.name} from the table. Scenes now see it as unset.`,
      `${row.name} was not removed.`,
    );
  }

  function edit(name: string) {
    setDraft({ name, value: "" });
    setDraftError(null);
    valueField.current?.focus();
  }

  const valueBytes = new TextEncoder().encode(draft.value).length;

  return (
    <div className="vc-page vc-page-env">
      <header className="vc-env-head">
        <h1>Env vars</h1>
        <p className="vc-hint">
          The environment variables your scene functions read. The list shows names only; reveal one value when you need it. A change
          applies without restarting the engine, and every live subscription runs again.
        </p>
      </header>

      <form className="vc-env-form" aria-label="Set a variable" onSubmit={save}>
        <label className="vc-env-field vc-env-field-name">
          <span className="vc-label">Name</span>
          <input
            className="vc-input"
            name="name"
            autoComplete="off"
            spellCheck={false}
            placeholder="API_URL"
            maxLength={ENV_NAME_MAX_LENGTH}
            value={draft.name}
            onChange={(event) => setDraft((previous) => ({ ...previous, name: event.target.value }))}
          />
        </label>
        <label className="vc-env-field vc-env-field-value">
          <span className="vc-label">Value</span>
          <textarea
            ref={valueField}
            className="vc-input vc-env-value-input"
            name="value"
            rows={2}
            autoComplete="off"
            autoCorrect="off"
            autoCapitalize="off"
            spellCheck={false}
            value={draft.value}
            onChange={(event) => setDraft((previous) => ({ ...previous, value: event.target.value }))}
          />
        </label>
        <div className="vc-env-actions">
          <button type="submit" className="vc-button vc-button-primary" disabled={pending}>
            Save to table
          </button>
          {(draft.name !== "" || draft.value !== "") && (
            <button
              type="button"
              className="vc-button vc-button-ghost"
              disabled={pending}
              onClick={() => {
                setDraft(EMPTY_DRAFT);
                setDraftError(null);
              }}
            >
              Clear
            </button>
          )}
        </div>
        {draftError && (
          <p className="vc-error vc-env-invalid" role="alert">
            {draftError}
          </p>
        )}
        <p className="vc-hint vc-env-hint">
          Saving creates the variable, replaces its table value, or overrides a container variable with the same name. The value is saved
          exactly as typed, spaces and line breaks included ({valueBytes} of {ENV_VALUE_MAX_BYTES} bytes).
        </p>
      </form>

      <div className="vc-env-toolbar">
        <button type="button" className="vc-button" disabled={loading} onClick={refresh}>
          Refresh
        </button>
        <p className="vc-env-status" role="status" aria-live="polite">
          {notice?.kind === "ok" ? notice.text : pending ? "Saving…" : ""}
        </p>
      </div>

      {notice?.kind === "error" && <ErrorNotice title={notice.title} error={notice.error} />}
      {listError !== null && <ErrorNotice title="The variables could not be loaded." error={listError} />}

      {loading && rows.length === 0 ? (
        <p className="vc-env-empty">Loading…</p>
      ) : rows.length === 0 && listError === null ? (
        <p className="vc-env-empty">
          No variables yet. Save one above, or set <code>{"VITRAL_ENV_<NAME>"}</code> in the container.
        </p>
      ) : rows.length > 0 ? (
        <div className="vc-env-table-wrap">
          <table className="vc-env-table">
            <thead>
              <tr>
                <th scope="col">Name</th>
                <th scope="col">Source</th>
                <th scope="col">Updated (UTC)</th>
                <th scope="col">Value</th>
                <th scope="col">Actions</th>
              </tr>
            </thead>
            <tbody>
              {rows.map((row) => (
                <EnvRow
                  key={row.name}
                  row={row}
                  reveal={revealed.get(row.name)}
                  pending={pending}
                  confirming={confirming === row.name}
                  onReveal={() => reveal(row.name)}
                  onHide={() => hide(row.name)}
                  onEdit={() => edit(row.name)}
                  onAskRemove={() => setConfirming(row.name)}
                  onCancelRemove={() => setConfirming(null)}
                  onRemove={() => void remove(row)}
                />
              ))}
            </tbody>
          </table>
        </div>
      ) : null}

      <SourceLegend />
    </div>
  );
}

interface EnvRowProps {
  row: EnvVarEntry;
  reveal: Reveal | undefined;
  pending: boolean;
  confirming: boolean;
  onReveal: () => void;
  onHide: () => void;
  onEdit: () => void;
  onAskRemove: () => void;
  onCancelRemove: () => void;
  onRemove: () => void;
}

function EnvRow({ row, reveal, pending, confirming, onReveal, onHide, onEdit, onAskRemove, onCancelRemove, onRemove }: EnvRowProps) {
  const inTable = isTableSource(row.source);
  return (
    <tr className="vc-env-row" data-env-name={row.name}>
      <td className="vc-env-name">{row.name}</td>
      <td>
        <span className={`vc-env-source vc-env-source-${sourceClass(row.source)}`}>{row.source}</span>
      </td>
      <td className="vc-env-time">
        {row.updatedAt ? (
          <time dateTime={row.updatedAt} title={row.updatedAt}>
            {displayTime(row.updatedAt)}
          </time>
        ) : (
          <span className="vc-env-none">from the container</span>
        )}
      </td>
      <td className="vc-env-value">
        <ValueCell name={row.name} reveal={reveal} onReveal={onReveal} onHide={onHide} />
      </td>
      <td className="vc-env-row-actions">
        {confirming ? (
          <div className="vc-env-confirm" role="group" aria-label={`Confirm removing ${row.name}`}>
            <span>
              {row.source === "table (overrides container)" ? "Remove it from the table? The container value applies again." : "Remove it from the table? Scenes then see it as unset."}
            </span>
            <button type="button" className="vc-button vc-env-danger" disabled={pending} onClick={onRemove}>
              Remove
            </button>
            <button type="button" className="vc-button vc-button-ghost" onClick={onCancelRemove}>
              Cancel
            </button>
          </div>
        ) : (
          <div className="vc-env-buttons">
            <button type="button" className="vc-button" aria-label={`${inTable ? "Edit" : "Override"} ${row.name}`} disabled={pending} onClick={onEdit}>
              {inTable ? "Edit" : "Override"}
            </button>
            {inTable ? (
              <button type="button" className="vc-button" aria-label={`Remove ${row.name} from table`} disabled={pending} onClick={onAskRemove}>
                Remove from table
              </button>
            ) : (
              <span className="vc-env-none">Set in the container. Change or remove it in your deployment settings.</span>
            )}
          </div>
        )}
      </td>
    </tr>
  );
}

function ValueCell({ name, reveal, onReveal, onHide }: { name: string; reveal: Reveal | undefined; onReveal: () => void; onHide: () => void }) {
  if (reveal === undefined) {
    return (
      <button type="button" className="vc-button vc-button-ghost" aria-label={`Reveal ${name}`} onClick={onReveal}>
        Reveal
      </button>
    );
  }
  const hideButton = (
    <button type="button" className="vc-button vc-button-ghost" aria-label={`Hide ${name}`} onClick={onHide}>
      Hide
    </button>
  );
  if (reveal.status === "loading") {
    return (
      <div className="vc-env-revealed">
        <span className="vc-env-none">Loading…</span>
        {hideButton}
      </div>
    );
  }
  if (reveal.status === "error") {
    const { title, detail } = describeError(reveal.error);
    return (
      <div className="vc-env-revealed">
        <div className="vc-env-reveal-error" role="alert">
          <span>{title}</span>
          {detail && <pre>{detail}</pre>}
        </div>
        {hideButton}
      </div>
    );
  }
  return (
    <div className="vc-env-revealed">
      <pre className="vc-env-secret">{reveal.value}</pre>
      {reveal.value === "" && <span className="vc-env-none">(empty string)</span>}
      {hideButton}
    </div>
  );
}

function SourceLegend() {
  return (
    <dl className="vc-env-legend" aria-label="Sources">
      <dt>
        <span className="vc-env-source vc-env-source-container">container</span>
      </dt>
      <dd>
        Set as <code>{"VITRAL_ENV_<NAME>"}</code> in the container. Change or remove it in your deployment settings; that restarts the container.
      </dd>
      <dt>
        <span className="vc-env-source vc-env-source-table">table</span>
      </dt>
      <dd>Saved here (or with <code>vitral env set</code>) in the engine's encrypted table.</dd>
      <dt>
        <span className="vc-env-source vc-env-source-override">table (overrides container)</span>
      </dt>
      <dd>The table value wins over a container variable with the same name. Removing it from the table brings the container value back.</dd>
    </dl>
  );
}

function sourceClass(source: string): string {
  if (source === "container") return "container";
  if (source === "table") return "table";
  if (source === "table (overrides container)") return "override";
  return "other";
}

/** `2026-12-01T10:00:00.123456+00:00` → `2026-12-01 10:00:00`. Anything else is shown as sent. */
function displayTime(ts: string): string {
  const match = /^(\d{4}-\d{2}-\d{2})T(\d{2}:\d{2}:\d{2})(?:\.\d+)?(?:Z|\+00:00)$/.exec(ts);
  return match ? `${match[1]} ${match[2]}` : ts;
}

function ErrorNotice({ title, error }: { title: string; error: unknown }) {
  const described = describeError(error);
  return (
    <div className="vc-env-error" role="alert">
      <p className="vc-env-error-title">{title}</p>
      <p className="vc-env-error-reason">{described.title}</p>
      {described.detail && <pre className="vc-env-error-detail">{described.detail}</pre>}
    </div>
  );
}

/** A short English reason, plus the engine's text exactly as it returned it. */
function describeError(error: unknown): { title: string; detail: string | null } {
  if (!(error instanceof EnvRequestError)) return { title: "Something went wrong.", detail: null };
  switch (error.kind) {
    case "network":
      return { title: "The console server did not answer. Check that it is running and try again.", detail: null };
    case "unauthorized":
      return { title: "Your session ended. Sign in again.", detail: null };
    case "bad_request":
      return { title: "The engine rejected the request.", detail: error.detail };
    case "not_found":
      return { title: "The engine did not find it.", detail: error.detail };
    case "unreachable":
      return { title: "The console cannot reach the engine.", detail: error.detail };
    case "malformed":
      return { title: "The engine sent a response the console does not understand.", detail: null };
    case "engine":
      return { title: `The engine answered HTTP ${error.status ?? "error"}.`, detail: error.detail };
  }
}

/** The `env` capability, mounted at `/env`. */
export function envModule(options: EnvPageOptions = {}): ConsoleModule {
  return {
    id: "env",
    title: "Env vars",
    path: "/env",
    render: (context) => <EnvPage context={context} {...options} />,
  };
}
