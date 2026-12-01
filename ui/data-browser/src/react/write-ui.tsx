/**
 * Write controls for the data browser. They render only when a write adapter
 * is set and `deriveCapabilities` allows the mode. Pending state lives in
 * `useWriteSession`. This file paints it.
 */

import { useEffect, useRef, useState, type ReactNode } from "react";
import type { EditScalar, FieldDiff, FormField, LiteralValue } from "../core";
import { isEmailColumn, isSecretColumn, parseAuditPage, type AuditPage, type DataBrowserWriteAdapter } from "../core";
import type { Translate } from "./cells";
import type { DataBrowserUI } from "./slots";
import { diffText, type WriteSession } from "./useWriteSession";

export function EditActions(props: {
  ui: DataBrowserUI;
  tx: Translate;
  canInsert: boolean;
  canDelete: boolean;
  onNew: () => void;
  onDuplicate: () => void;
  onDelete: () => void;
  duplicateDisabled?: boolean;
  deleteDisabled?: boolean;
}) {
  const { ui, tx } = props;
  return (
    <div className="vdb-write-actions">
      {props.canInsert ? (
        <ui.Button variant="outline" onClick={props.onNew}>
          {tx("write.newDocument")}
        </ui.Button>
      ) : null}
      {props.canInsert ? (
        <ui.Button variant="outline" onClick={props.onDuplicate} disabled={props.duplicateDisabled}>
          {tx("write.duplicate")}
        </ui.Button>
      ) : null}
      {props.canDelete ? (
        <ui.Button variant="outline" onClick={props.onDelete} disabled={props.deleteDisabled}>
          {tx("write.delete")}
        </ui.Button>
      ) : null}
    </div>
  );
}

export function EditableCell(props: {
  ui: DataBrowserUI;
  tx: Translate;
  column: string;
  field?: FormField;
  editing: boolean;
  editMode: boolean;
  seed: string | boolean;
  masked: boolean;
  diff: FieldDiff | null;
  deleted: boolean;
  onCommit: (value: EditScalar) => void;
  onCancel: () => void;
  onBegin: () => void;
  children: ReactNode;
}) {
  const inline = props.field && isInlineControl(props.field);
  const showEditor = props.editing && inline && props.field;
  return (
    <div
      className={props.diff ? "vdb-dirty" : undefined}
      onDoubleClick={(event) => {
        if (!props.editMode || !inline) return;
        event.stopPropagation();
        props.onBegin();
      }}
    >
      {showEditor && props.field ? (
        <InlineCellEditor
          ui={props.ui}
          tx={props.tx}
          column={props.column}
          field={props.field}
          seed={props.seed}
          masked={props.masked}
          onCommit={props.onCommit}
          onCancel={props.onCancel}
        />
      ) : (
        props.children
      )}
      {props.diff ? <span className="vdb-diff-text">{diffText(props.diff)}</span> : null}
      {props.deleted ? <span className="vdb-delete-tag">{props.tx("write.markedDelete")}</span> : null}
    </div>
  );
}

function isInlineControl(field: FormField): boolean {
  return field.surface === "inline" && (field.control === "text" || field.control === "decimal" || field.control === "boolean" || field.control === "select");
}

export function InlineCellEditor(props: {
  ui: DataBrowserUI;
  tx: Translate;
  column: string;
  field: FormField;
  seed: string | boolean;
  masked: boolean;
  onCommit: (value: EditScalar) => void;
  onCancel: () => void;
}) {
  const label = props.tx("keyboard.enterEdit");
  const name = `${label} ${props.column}`;
  if (props.field.control === "boolean" && props.ui.Checkbox) {
    const checked = props.seed === true;
    return (
      <props.ui.Checkbox
        checked={checked}
        aria-label={name}
        onChange={(next) => props.onCommit({ t: "boolean", v: next })}
      />
    );
  }
  if (props.field.control === "select") {
    const literals = props.field.literals ?? [];
    const current = typeof props.seed === "string" ? props.seed : props.seed ? "true" : "false";
    return (
      <props.ui.Select
        aria-label={name}
        value={current}
        options={literals.map(literalOption)}
        onChange={(value) => props.onCommit(literalScalar(value, literals))}
      />
    );
  }
  return (
    <ScalarInput
      ui={props.ui}
      label={name}
      seed={typeof props.seed === "string" ? props.seed : ""}
      placeholder={props.masked ? props.tx("write.maskedReplace") : undefined}
      autoFocus
      onCommit={(text) => props.onCommit(textScalar(props.field, text))}
      onCancel={props.onCancel}
    />
  );
}

function ScalarInput(props: {
  ui: DataBrowserUI;
  label: string;
  seed: string;
  placeholder?: string;
  autoFocus?: boolean;
  onCommit: (text: string) => void;
  onCancel: () => void;
}) {
  const [text, setText] = useState(props.seed);
  const skip = useRef(false);
  // Follow a new seed only. The mount effect can run after the first
  // keystroke (the editor opens from an async hydrate), and resetting to the
  // same seed there would drop what the user already typed.
  const seedRef = useRef(props.seed);
  useEffect(() => {
    if (seedRef.current === props.seed) return;
    seedRef.current = props.seed;
    setText(props.seed);
  }, [props.seed]);
  // Unchanged text is not a write. A hidden secret starts empty, so a blur
  // stays empty and does not stage "". A draft the form is showing has that
  // text as its seed; clearing it commits "" and the session drops the draft.
  function commitIfChanged() {
    if (text === props.seed) {
      props.onCancel();
      return;
    }
    props.onCommit(text);
  }
  return (
    <props.ui.Input
      aria-label={props.label}
      value={text}
      placeholder={props.placeholder}
      autoFocus={props.autoFocus}
      onChange={(value) => {
        skip.current = false;
        setText(value);
      }}
      onBlur={() => {
        if (skip.current) {
          skip.current = false;
          return;
        }
        commitIfChanged();
      }}
      onKeyDown={(event) => {
        if (event.key === "Escape") {
          skip.current = true;
          event.preventDefault();
          event.stopPropagation();
          props.onCancel();
          return;
        }
        if (event.key === "Enter" && (event.metaKey || event.ctrlKey)) {
          skip.current = true;
          commitIfChanged();
          return;
        }
        if (event.key === "Enter") {
          skip.current = true;
          event.preventDefault();
          event.stopPropagation();
          commitIfChanged();
        }
      }}
    />
  );
}

function textScalar(field: FormField, text: string): EditScalar {
  if (field.control === "decimal") return { t: "decimal", v: text, kind: field.numberKind ?? "number" };
  return { t: "string", v: text };
}

function literalOption(value: LiteralValue): { value: string; label: string } {
  if (value === null) return { value: "", label: "null" };
  if (typeof value === "boolean") return { value: value ? "true" : "false", label: value ? "true" : "false" };
  if (typeof value === "number") return { value: String(value), label: String(value) };
  return { value, label: value };
}

function literalScalar(raw: string, literals: readonly LiteralValue[]): EditScalar {
  const match = literals.find((item) => literalOption(item).value === raw);
  if (typeof match === "boolean") return { t: "boolean", v: match };
  if (typeof match === "number") return { t: "decimal", v: raw, kind: Number.isSafeInteger(match) ? "int64" : "number" };
  if (match === null) return { t: "null" };
  return { t: "string", v: raw };
}

export function WriteInspector(props: { ui: DataBrowserUI; tx: Translate; session: WriteSession; rowId: string; serverRowId?: string }) {
  const { ui, tx, session } = props;
  const form = session.form;
  if (!form || !props.rowId) return null;
  const jsonBlocked = session.jsonBlockKey;
  return (
    <form
      className="vdb-fields"
      onSubmit={(event) => {
        event.preventDefault();
        session.apply();
      }}
    >
      {session.typeMismatch.length > 0 ? <p role="status">{tx("write.typeMismatch")}</p> : null}
      {form.fields.map((field) => {
        if (field.surface === "none" || field.control === "none") return null;
        return (
          <FieldRow
            key={field.name}
            ui={ui}
            tx={tx}
            session={session}
            field={field}
            rowId={props.rowId}
            autoFocus={session.focusField === field.name}
          />
        );
      })}
      {props.serverRowId ? (
        <div className="vdb-inspector-actions">
          {session.jsonOpen ? (
            <>
              {ui.Textarea ? (
                <ui.Textarea
                  aria-label={tx("write.jsonLabel")}
                  value={session.jsonText}
                  onChange={session.setJsonText}
                  aria-invalid={session.jsonError !== null}
                />
              ) : null}
              {session.jsonError ? (
                <p role="alert" className="vdb-field-error">
                  {tx(session.jsonError.key, session.jsonError.vars)}
                </p>
              ) : null}
              <ui.Button type="button" onClick={session.stageJson}>
                {tx("write.stageJson")}
              </ui.Button>
              <ui.Button type="button" variant="outline" onClick={session.closeJson}>
                {tx("write.cancel")}
              </ui.Button>
            </>
          ) : (
            <>
              <ui.Button type="button" onClick={() => session.openJson(props.serverRowId ?? "")} disabled={jsonBlocked !== null} title={jsonBlocked ? tx(jsonBlocked) : undefined}>
                {tx("write.editJson")}
              </ui.Button>
              {jsonBlocked ? <p>{tx(jsonBlocked)}</p> : null}
            </>
          )}
        </div>
      ) : null}
    </form>
  );
}

function FieldRow(props: {
  ui: DataBrowserUI;
  tx: Translate;
  session: WriteSession;
  field: FormField;
  rowId: string;
  autoFocus: boolean;
}) {
  const { ui, tx, session, field } = props;
  const value = session.fieldValue(props.rowId, field.name);
  const issue = session.fieldNotice?.field === field.name ? session.fieldNotice.key : null;
  const revealed = session.hydrated(props.rowId)?.revealed.includes(field.name) === true;
  const masked = (isSecretColumn(field.name) || isEmailColumn(field.name)) && !revealed;
  const secretPending = masked && session.fieldDiff(props.rowId, field.name) !== null;
  // A secret already on the server stays blank. A draft typed before the
  // tenant is staged is shown, so clearing it removes what Apply would write.
  const draftText = masked && !secretPending && typeof value === "string" && value !== "" ? value : null;
  const label = field.name;
  const control =
    field.name === "tenantId" && session.composerId ? (
      <ui.Input
        aria-label={label}
        value={session.draftTenant}
        disabled={!session.tenantEditable}
        autoFocus={props.autoFocus}
        onChange={session.setDraftTenant}
        onBlur={() => session.commitDraftTenant()}
        onKeyDown={(event) => {
          if (event.key !== "Enter" || event.metaKey || event.ctrlKey) return;
          event.preventDefault();
          event.stopPropagation();
          session.commitDraftTenant();
        }}
      />
    ) : field.control === "readonly" ? (
      <ui.Input aria-label={label} value={value === null ? "" : String(value)} disabled onChange={() => undefined} />
    ) : field.control === "boolean" && ui.Checkbox ? (
      <ui.Checkbox
        aria-label={label}
        checked={value === true}
        disabled={session.jsonOpen}
        onChange={(next) => session.commitField(props.rowId, field.name, { t: "boolean", v: next })}
      />
    ) : field.control === "select" ? (
      <ui.Select
        aria-label={label}
        value={value === null ? "" : String(value)}
        disabled={session.jsonOpen}
        options={(field.literals ?? []).map(literalOption)}
        onChange={(next) => session.commitField(props.rowId, field.name, literalScalar(next, field.literals ?? []))}
      />
    ) : field.control === "json" && ui.Textarea ? (
      <JsonField ui={ui} label={label} seed={value === null ? "" : String(value)} disabled={session.jsonOpen} onCommit={(text) => session.commitField(props.rowId, field.name, { t: "json", text })} />
    ) : (
      <ScalarInput
        key={secretPending ? "secret-set" : "secret-open"}
        ui={ui}
        label={label}
        seed={draftText !== null ? draftText : masked || value === null || typeof value === "boolean" ? "" : String(value)}
        placeholder={masked ? tx("write.maskedReplace") : undefined}
        autoFocus={props.autoFocus}
        onCommit={(text) => {
          if (session.jsonOpen || secretPending) return;
          session.commitField(props.rowId, field.name, textScalar(field, text));
        }}
        onCancel={() => undefined}
      />
    );
  return (
    <div>
      <label>
        <span>{field.name}</span>
        {control}
      </label>
      {field.canUnset && !session.composerId ? (
        <ui.Button type="button" variant="ghost" onClick={() => session.unsetField(props.rowId, field.name)}>
          {tx("write.unset")}
        </ui.Button>
      ) : null}
      {issue ? (
        <p role="alert" className="vdb-field-error">
          {tx(issue, { field: field.name })}
        </p>
      ) : null}
    </div>
  );
}

function JsonField(props: { ui: DataBrowserUI; label: string; seed: string; disabled?: boolean; onCommit: (text: string) => void }) {
  const [text, setText] = useState(props.seed);
  const skip = useRef(false);
  useEffect(() => setText(props.seed), [props.seed]);
  if (!props.ui.Textarea) return null;
  return (
    <props.ui.Textarea
      aria-label={props.label}
      value={text}
      disabled={props.disabled}
      onChange={setText}
      onBlur={() => {
        if (skip.current || props.disabled) return;
        if (text === props.seed) return;
        props.onCommit(text);
      }}
    />
  );
}

export function TrayBody(props: { ui: DataBrowserUI; tx: Translate; session: WriteSession; table: string }) {
  const { ui, tx, session } = props;
  const applyLabel = session.decision.kind === "apply" ? tx("write.apply") : tx("write.review");
  return (
    <div className="vdb-tray-slot">
      <div className="vdb-tray-main">
        {session.pendingCount > 0 ? (
          <p>{tx("tray.summary", { count: session.pendingCount, table: props.table })}</p>
        ) : (
          <p>{tx("write.undoReload")}</p>
        )}
        <p>
          {tx("tray.edits", { count: session.counts.edits })}
          {" · "}
          {tx("tray.inserts", { count: session.counts.inserts })}
          {" · "}
          {tx("tray.deletes", { count: session.counts.deletes })}
        </p>
        {session.pendingCount > 0
          ? session.decision.notices.map((key) => (
              <p key={key}>{tx(key)}</p>
            ))
          : null}
        <ul>
          {session.diffs.map((diff) => (
            <li key={diff.id}>
              <strong>{diff.local ? tx("write.newDocument") : diff.id}</strong>
              <span>
                {" "}
                {diff.op === "delete" ? tx("write.markedDelete") : tx("write.changed")}
              </span>
              <ul>
                {diff.fields.map((field) => (
                  <li key={field.field}>
                    {field.field}: {diffText(field)}
                  </li>
                ))}
              </ul>
            </li>
          ))}
        </ul>
        {session.sessionPlan.skippedDeletes.length > 0 ? <p>{tx("write.deleteUndoOff")}</p> : null}
        {session.sessionPlan.unrestored.length > 0 ? <p>{tx("write.partialUndo")}</p> : null}
      </div>
      <div className="vdb-tray-actions">
        <ui.Button variant="ghost" onClick={session.undoLocal} disabled={!session.canUndoLocal}>
          {tx("write.undo")}
        </ui.Button>
        <ui.Button variant="ghost" onClick={session.redoLocal} disabled={!session.canRedoLocal}>
          {tx("write.redo")}
        </ui.Button>
        {session.pendingCount > 0 ? (
          <ui.Button variant="outline" onClick={session.discard}>
            {tx("write.discard")}
          </ui.Button>
        ) : null}
        {session.pendingCount > 0 ? (
          <ui.Button onClick={session.apply} disabled={session.busy || session.applyHeld}>
            {applyLabel}
          </ui.Button>
        ) : null}
        <ui.Button variant="outline" onClick={session.sessionUndo} disabled={!session.sessionPlan.enabled || session.busy}>
          {tx("write.sessionUndo")}
        </ui.Button>
      </div>
    </div>
  );
}

export function WriteNotice(props: { ui: DataBrowserUI; tx: Translate; session: WriteSession }) {
  const { session, tx, ui } = props;
  if (!session.notice) return null;
  return (
    <p role="alert" className="vdb-alert">
      {tx(session.notice.key, session.notice.vars)}
      {session.canRetry ? (
        <ui.Button variant="outline" onClick={session.retry}>
          {tx("write.retry")}
        </ui.Button>
      ) : null}
    </p>
  );
}

export function WriteDialogs(props: { ui: DataBrowserUI; tx: Translate; session: WriteSession }) {
  const { ui, tx, session } = props;
  if (!ui.Dialog) return null;
  const Dialog = ui.Dialog;
  return (
    <>
      <ReviewDialog Dialog={Dialog} ui={ui} tx={tx} session={session} />
      <ConflictDialog Dialog={Dialog} ui={ui} tx={tx} session={session} />
      <LeaveDialog Dialog={Dialog} ui={ui} tx={tx} session={session} />
    </>
  );
}

function ReviewDialog(props: {
  Dialog: NonNullable<DataBrowserUI["Dialog"]>;
  ui: DataBrowserUI;
  tx: Translate;
  session: WriteSession;
}) {
  const { Dialog, ui, tx, session } = props;
  // New key each time the review opens, so the typed table name resets even
  // when a host Dialog keeps its children mounted while closed.
  const confirm = useRef<() => void>(() => undefined);
  const [bodyKey, setBodyKey] = useState(0);
  const [wasOpen, setWasOpen] = useState(false);
  if (session.reviewOpen !== wasOpen) {
    setWasOpen(session.reviewOpen);
    if (session.reviewOpen) setBodyKey((key) => key + 1);
  }
  return (
    <Dialog
      open={session.reviewOpen}
      title={tx("write.confirmTitle")}
      onOpenChange={(open) => {
        if (!open) session.closeReview();
      }}
      onConfirm={() => confirm.current()}
    >
      <ReviewDialogBody key={bodyKey} ui={ui} tx={tx} session={session} confirm={confirm} />
    </Dialog>
  );
}

function ReviewDialogBody(props: {
  ui: DataBrowserUI;
  tx: Translate;
  session: WriteSession;
  confirm: { current: () => void };
}) {
  const { ui, tx, session } = props;
  const [typed, setTyped] = useState<Record<string, string>>({});
  const ready = session.decision.typeTables.every((table) => typed[table] === table);
  props.confirm.current = () => {
    if (ready) session.confirmReview();
  };
  return (
    <>
      {session.decision.messageKey ? <p>{tx(session.decision.messageKey, { table: session.decision.typeTables[0] ?? "", count: session.decision.deleteCount })}</p> : null}
      {session.decision.typeTables.map((table) => (
        <ui.Input
          key={table}
          aria-label={tx("write.typeTable", { table })}
          value={typed[table] ?? ""}
          autoFocus
          onChange={(value) => setTyped((current) => ({ ...current, [table]: value }))}
        />
      ))}
      {session.decision.notices.map((key) => (
        <p key={key}>{tx(key)}</p>
      ))}
      <ul>
        {session.diffs.map((diff) => (
          <li key={diff.id}>
            {diff.local ? tx("write.newDocument") : diff.id}
            {diff.fields.map((field) => (
              <span key={field.field}>
                {" "}
                {field.field}: {diffText(field)}
              </span>
            ))}
          </li>
        ))}
      </ul>
      <ui.Button variant="outline" onClick={session.closeReview}>
        {tx("write.cancel")}
      </ui.Button>
      <ui.Button onClick={() => { if (ready) session.confirmReview(); }} disabled={!ready || session.busy}>
        {tx("write.apply")}
      </ui.Button>
    </>
  );
}

function ConflictDialog(props: {
  Dialog: NonNullable<DataBrowserUI["Dialog"]>;
  ui: DataBrowserUI;
  tx: Translate;
  session: WriteSession;
}) {
  const { Dialog, ui, tx, session } = props;
  const conflict = session.conflict;
  return (
    <Dialog
      open={conflict !== null}
      title={tx("write.conflictTitle")}
      onOpenChange={(open) => {
        if (!open) session.dismissConflict();
      }}
      onConfirm={session.reapply}
    >
      {conflict ? <p>{tx("write.conflict", { id: conflict.id })}</p> : null}
      <p>{tx("write.yours")}</p>
      <ul>
        {conflict?.yours.map((field) => (
          <li key={field.field}>
            {field.field}: {diffText(field)}
          </li>
        ))}
      </ul>
      <p>{tx("write.current")}</p>
      {session.conflictCurrent.length === 0 ? <p>{tx("write.currentRefetch")}</p> : null}
      <ul>
        {session.conflictCurrent.map((line) => (
          <li key={line.field}>
            {line.field}: {line.value}
          </li>
        ))}
      </ul>
      <ui.Button onClick={session.reapply}>{tx("write.reapply")}</ui.Button>
      <ui.Button variant="outline" onClick={session.discardConflict}>
        {tx("write.discardYours")}
      </ui.Button>
    </Dialog>
  );
}

function LeaveDialog(props: {
  Dialog: NonNullable<DataBrowserUI["Dialog"]>;
  ui: DataBrowserUI;
  tx: Translate;
  session: WriteSession;
}) {
  const { Dialog, ui, tx, session } = props;
  return (
    <Dialog
      open={session.leaveOpen}
      title={tx("write.leaveTitle")}
      onOpenChange={(open) => {
        if (!open) session.confirmLeave("stay");
      }}
      onConfirm={() => session.confirmLeave("apply")}
    >
      <p>{tx("write.leaveBody")}</p>
      <ui.Button onClick={() => session.confirmLeave("apply")}>{tx("write.apply")}</ui.Button>
      <ui.Button variant="outline" onClick={() => session.confirmLeave("discard")}>
        {tx("write.discard")}
      </ui.Button>
      <ui.Button variant="ghost" onClick={() => session.confirmLeave("stay")}>
        {tx("write.stay")}
      </ui.Button>
    </Dialog>
  );
}

export function ActivityPanel(props: { adapter: DataBrowserWriteAdapter; table: string; ui: DataBrowserUI; tx: Translate }) {
  const { tx } = props;
  const [phase, setPhase] = useState<"loading" | "error" | "ready">("loading");
  const [page, setPage] = useState<AuditPage | null>(null);
  useEffect(() => {
    const audit = props.adapter.audit;
    if (!audit) return;
    let cancel = false;
    setPhase("loading");
    audit({ table: props.table, limit: 50 }).then(
      (value) => {
        if (cancel) return;
        const parsed = parseAuditPage(value);
        if (!parsed) {
          setPage(null);
          setPhase("error");
          return;
        }
        setPage(parsed);
        setPhase("ready");
      },
      () => {
        if (!cancel) setPhase("error");
      },
    );
    return () => {
      cancel = true;
    };
  }, [props.adapter, props.table]);
  if (phase === "loading") return <p role="status">{tx("activity.loading")}</p>;
  if (phase === "error" || !page) return <p role="alert">{tx("error.generic")}</p>;
  if (page.rows.length === 0) return <p>{tx("activity.none")}</p>;
  return (
    <table className="vdb-activity">
      <caption>{tx("activity.label", { table: props.table })}</caption>
      <thead>
        <tr>
          <th>{tx("activity.when")}</th>
          <th>{tx("activity.action")}</th>
          <th>{tx("activity.document")}</th>
          <th>{tx("activity.fields")}</th>
          <th>{tx("activity.version")}</th>
          <th>{tx("activity.commit")}</th>
          <th>{tx("activity.actor")}</th>
        </tr>
      </thead>
      <tbody>
        {page.rows.map((row) => (
          <tr key={row.id}>
            <td>{row.at}</td>
            <td>{row.action}</td>
            <td>{row.docId}</td>
            <td>{row.fields.join(", ")}</td>
            <td>
              {row.versionBefore ?? ""} → {row.versionAfter ?? ""}
            </td>
            <td>{row.commit}</td>
            <td>{row.actor ?? row.keyName ?? ""}</td>
          </tr>
        ))}
      </tbody>
    </table>
  );
}

export function cellIsMasked(column: string, masked: readonly string[] | undefined, revealed: readonly string[] | undefined): boolean {
  if (isSecretColumn(column) || isEmailColumn(column)) return !revealed?.includes(column);
  return Boolean(masked?.includes(column) && !revealed?.includes(column));
}
