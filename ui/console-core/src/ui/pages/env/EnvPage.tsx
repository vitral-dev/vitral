import { useEffect, useMemo, useRef, useState, type FormEvent, type ReactNode } from "react";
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
import { en } from "../../../i18n/en";
import { format, rich, SectionMessages, useConsoleMessages } from "../../../i18n/context";
import type { ConsoleMessages, DeepPartial, EnvMessages } from "../../../i18n/messages";
import type { ConsoleModule, ModuleRenderContext } from "../../../registry";
import { useConsoleRuntime } from "../../shell/runtime";

export interface EnvPageOptions {
  /** Same-origin proxy prefix. Default `/api/engine`. */
  engineBase?: string;
  /** Transport for the default client (tests). */
  fetch?: FetchLike;
  /** Replace the env client (tests, or a host with its own transport). */
  client?: EnvClient;
  /** Text for this page only, over the `env` section of `ConsoleMessagesProvider`. */
  messages?: DeepPartial<EnvMessages>;
  /**
   * A reason when a variable is locked, else `null`. A locked row is
   * read-only (no reveal, set, or remove) and shows the reason; saving a
   * variable with that name is refused before any request. A UI
   * convenience; the host's server still decides what is allowed.
   */
  lockedNames?: (name: string) => string | null;
  /** A banner at the top of the page. */
  notice?: ReactNode;
  /**
   * List names and sources only: no reveal, no set form, no edit or remove,
   * and those endpoints are never called. A note says variables are managed
   * elsewhere. A UI convenience; the host's server still decides what is
   * allowed. Default `false`.
   */
  readOnly?: boolean;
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
export function EnvPage({ messages, ...props }: EnvPageProps) {
  return (
    <SectionMessages section="env" messages={messages}>
      <EnvView {...props} />
    </SectionMessages>
  );
}

function EnvView({ engineBase, fetch: transport, client, lockedNames, notice: banner, readOnly = false }: EnvPageProps) {
  const t = useConsoleMessages();
  const m = t.env;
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

  const locked = (name: string): string | null => lockedNames?.(name) ?? null;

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
    if (readOnly) return;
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
    if (readOnly) return;
    const name = draft.name.trim();
    if (!isValidEnvName(name)) {
      setDraftError(format(m.invalidName, { max: ENV_NAME_MAX_LENGTH }));
      return;
    }
    const reason = locked(name);
    if (reason !== null) {
      setDraftError(reason);
      return;
    }
    setDraftError(null);
    const overrides = rows.some((row) => row.name === name && row.source === "container");
    const ok = await write(
      name,
      () => env.set(name, draft.value),
      format(overrides ? m.savedOverride : m.saved, { name }),
      format(m.notSaved, { name }),
    );
    if (ok) setDraft(EMPTY_DRAFT);
  }

  async function remove(row: EnvVarEntry) {
    if (readOnly) return;
    setConfirming(null);
    await write(
      row.name,
      () => env.remove(row.name),
      format(row.source === "table (overrides container)" ? m.removedOverride : m.removed, { name: row.name }),
      format(m.notRemoved, { name: row.name }),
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
      {banner !== undefined && banner !== null && (
        <div className="vc-page-notice" role="note" aria-label={m.noticeLabel}>
          {banner}
        </div>
      )}
      <header className="vc-env-head">
        <h1>{m.title}</h1>
        <p className="vc-hint">{rich(m.intro)}</p>
        {readOnly && (
          <p className="vc-hint vc-page-read-only" role="note">
            {rich(m.readOnly)}
          </p>
        )}
      </header>

      {!readOnly && (
        <form className="vc-env-form" aria-label={m.formLabel} onSubmit={save}>
          <label className="vc-env-field vc-env-field-name">
            <span className="vc-label">{m.name}</span>
            <input
              className="vc-input"
              name="name"
              autoComplete="off"
              spellCheck={false}
              placeholder={m.namePlaceholder}
              maxLength={ENV_NAME_MAX_LENGTH}
              value={draft.name}
              onChange={(event) => setDraft((previous) => ({ ...previous, name: event.target.value }))}
            />
          </label>
          <label className="vc-env-field vc-env-field-value">
            <span className="vc-label">{m.value}</span>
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
              {m.save}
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
                {m.clear}
              </button>
            )}
          </div>
          {draftError && (
            <p className="vc-error vc-env-invalid" role="alert">
              {draftError}
            </p>
          )}
          <p className="vc-hint vc-env-hint">{rich(m.formHint, { bytes: valueBytes, max: ENV_VALUE_MAX_BYTES })}</p>
        </form>
      )}

      <div className="vc-env-toolbar">
        <button type="button" className="vc-button" disabled={loading} onClick={refresh}>
          {t.common.refresh}
        </button>
        <p className="vc-env-status" role="status" aria-live="polite">
          {notice?.kind === "ok" ? notice.text : pending ? m.saving : ""}
        </p>
      </div>

      {notice?.kind === "error" && <ErrorNotice title={notice.title} error={notice.error} />}
      {listError !== null && <ErrorNotice title={m.loadFailed} error={listError} />}

      {loading && rows.length === 0 ? (
        <p className="vc-env-empty">{t.common.loading}</p>
      ) : rows.length === 0 && listError === null ? (
        <p className="vc-env-empty">{rich(readOnly ? m.emptyReadOnly : m.empty)}</p>
      ) : rows.length > 0 ? (
        <div className="vc-env-table-wrap">
          <table className="vc-env-table">
            <thead>
              <tr>
                <th scope="col">{m.columns.name}</th>
                <th scope="col">{m.columns.source}</th>
                <th scope="col">{m.columns.updated}</th>
                {!readOnly && <th scope="col">{m.columns.value}</th>}
                {!readOnly && <th scope="col">{m.columns.actions}</th>}
              </tr>
            </thead>
            <tbody>
              {rows.map((row) => (
                <EnvRow
                  key={row.name}
                  row={row}
                  locked={locked(row.name)}
                  readOnly={readOnly}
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
  /** Why the host locked this variable, or `null`. A locked row has no reveal, edit, or remove. */
  locked: string | null;
  /** No value or actions cells. */
  readOnly: boolean;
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

function EnvRow({ row, locked, readOnly, reveal, pending, confirming, onReveal, onHide, onEdit, onAskRemove, onCancelRemove, onRemove }: EnvRowProps) {
  const t = useConsoleMessages();
  const m = t.env;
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
          <span className="vc-env-none">{m.fromContainer}</span>
        )}
      </td>
      {!readOnly && (
        <>
          <td className="vc-env-value">
            {locked === null && <ValueCell name={row.name} reveal={reveal} onReveal={onReveal} onHide={onHide} />}
          </td>
          <td className="vc-env-row-actions">
            {locked !== null ? (
              <span className="vc-env-none vc-env-locked" role="note" aria-label={format(m.lockedLabel, { name: row.name, reason: locked })}>
                {locked}
              </span>
            ) : confirming ? (
              <div className="vc-env-confirm" role="group" aria-label={format(m.confirmLabel, { name: row.name })}>
                <span>{row.source === "table (overrides container)" ? m.confirmRemoveOverride : m.confirmRemove}</span>
                <button type="button" className="vc-button vc-env-danger" disabled={pending} onClick={onRemove}>
                  {m.remove}
                </button>
                <button type="button" className="vc-button vc-button-ghost" onClick={onCancelRemove}>
                  {t.common.cancel}
                </button>
              </div>
            ) : (
              <div className="vc-env-buttons">
                <button type="button" className="vc-button" aria-label={format(inTable ? m.editLabel : m.overrideLabel, { name: row.name })} disabled={pending} onClick={onEdit}>
                  {inTable ? m.edit : m.override}
                </button>
                {inTable ? (
                  <button type="button" className="vc-button" aria-label={format(m.removeFromTableLabel, { name: row.name })} disabled={pending} onClick={onAskRemove}>
                    {m.removeFromTable}
                  </button>
                ) : (
                  <span className="vc-env-none">{m.containerOnly}</span>
                )}
              </div>
            )}
          </td>
        </>
      )}
    </tr>
  );
}

function ValueCell({ name, reveal, onReveal, onHide }: { name: string; reveal: Reveal | undefined; onReveal: () => void; onHide: () => void }) {
  const t = useConsoleMessages();
  const m = t.env;
  if (reveal === undefined) {
    return (
      <button type="button" className="vc-button vc-button-ghost" aria-label={format(m.revealLabel, { name })} onClick={onReveal}>
        {m.reveal}
      </button>
    );
  }
  const hideButton = (
    <button type="button" className="vc-button vc-button-ghost" aria-label={format(m.hideLabel, { name })} onClick={onHide}>
      {m.hide}
    </button>
  );
  if (reveal.status === "loading") {
    return (
      <div className="vc-env-revealed">
        <span className="vc-env-none">{t.common.loading}</span>
        {hideButton}
      </div>
    );
  }
  if (reveal.status === "error") {
    const { title, detail } = describeError(t, reveal.error);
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
      {reveal.value === "" && <span className="vc-env-none">{m.emptyString}</span>}
      {hideButton}
    </div>
  );
}

function SourceLegend() {
  const m = useConsoleMessages().env.legend;
  return (
    <dl className="vc-env-legend" aria-label={m.label}>
      <dt>
        <span className="vc-env-source vc-env-source-container">container</span>
      </dt>
      <dd>{rich(m.container)}</dd>
      <dt>
        <span className="vc-env-source vc-env-source-table">table</span>
      </dt>
      <dd>{rich(m.table)}</dd>
      <dt>
        <span className="vc-env-source vc-env-source-override">table (overrides container)</span>
      </dt>
      <dd>{rich(m.override)}</dd>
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
  const described = describeError(useConsoleMessages(), error);
  return (
    <div className="vc-env-error" role="alert">
      <p className="vc-env-error-title">{title}</p>
      <p className="vc-env-error-reason">{described.title}</p>
      {described.detail && <pre className="vc-env-error-detail">{described.detail}</pre>}
    </div>
  );
}

/** A short reason from the catalog, plus the engine's text exactly as it returned it. */
function describeError(t: ConsoleMessages, error: unknown): { title: string; detail: string | null } {
  const m = t.common.errors;
  if (!(error instanceof EnvRequestError)) return { title: m.unknown, detail: null };
  switch (error.kind) {
    case "network":
      return { title: m.network, detail: null };
    case "unauthorized":
      return { title: m.unauthorized, detail: null };
    case "bad_request":
      return { title: m.badRequest, detail: error.detail };
    case "not_found":
      return { title: m.notFound, detail: error.detail };
    case "unreachable":
      return { title: m.unreachable, detail: error.detail };
    case "malformed":
      return { title: m.malformed, detail: null };
    case "engine":
      return { title: format(m.engineStatus, { status: error.status ?? m.statusUnknown }), detail: error.detail };
  }
}

/** The `env` capability, mounted at `/env`. */
export function envModule(options: EnvPageOptions = {}): ConsoleModule {
  return {
    id: "env",
    title: options.messages?.title ?? en.env.title,
    path: "/env",
    render: (context) => <EnvPage context={context} {...options} />,
  };
}
