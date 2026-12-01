/**
 * Edit session for one screen. Mode stays in memory and is never written
 * to the URL. Pending edits go through `reducePending`. Apply goes through
 * the write adapter. Session undo is a compensating write, also in memory.
 */

import { useEffect, useMemo, useRef, useState } from "react";
import type {
  DocumentDiff,
  EditScalar,
  FieldDiff,
  FormModel,
  HydratedDocument,
  LiteralValue,
  PendingState,
  RowCtx,
  TableCapabilities,
  TableInfo,
  WriteEnvironment,
  WriteRequest,
} from "../core";
import {
  buildForm,
  confirmChanges,
  diffPending,
  discardYours,
  dropUndo,
  emptyPending,
  emptyUndoSession,
  formatFieldDiff,
  interpretWrite,
  isEmailColumn,
  isSecretColumn,
  peekUndo,
  pendingKey,
  reapplyOnTop,
  reducePending,
  rememberWrites,
  SECRET_MASK,
  stableJson,
  statusOf,
  toWriteBatch,
  wireNumber,
  type CapabilityDowngrade,
  type ConfirmDecision,
  type DataBrowserWriteAdapter,
  type DocumentConflict,
  type FormColumn,
  type HydrateInput,
  type RowResponse,
  type UndoPlan,
  type UndoSession,
  type WriteCallOptions,
} from "../core";
import { DataBrowserRequestError, DataBrowserWriteError } from "./adapter";

const TENANT_ID = /^[A-Za-z0-9_.-]{1,64}$/;
const VECTOR_NAME = /vector|embedding/i;
export const EDIT_IDLE_MS = 15 * 60 * 1000;

export interface Notice {
  key: string;
  vars?: Record<string, string | number>;
}

interface ConflictView {
  source: "tray" | "undo";
  conflict: DocumentConflict;
  table: string;
  batch: WriteRequest;
  undoOf?: string;
}

export interface WriteSessionInput {
  /** Write adapter is set and `deriveCapabilities` allows the mode switch. */
  enabled: boolean;
  writeAdapter?: DataBrowserWriteAdapter;
  environment: WriteEnvironment;
  table: TableInfo | null;
  caps: TableCapabilities | null;
  tenantId?: string;
  rowId?: string;
  literals?: Readonly<Record<string, readonly LiteralValue[]>>;
  vectorTables?: readonly string[];
  idleMs: number;
  readRow: (table: string, id: string) => Promise<RowResponse>;
  revealedValues: (rowId: string) => Readonly<Record<string, unknown>>;
  onApplied: () => void;
  onDowngrade: (downgrade: CapabilityDowngrade) => void;
}

export interface WriteSession {
  mode: "view" | "edit";
  setMode: (mode: "view" | "edit") => void;
  /** False after a credential or switch downgrade, even if the catalog still says writes. */
  open: boolean;
  form: FormModel | null;
  ctx: RowCtx | null;
  editing: { rowId: string; column: string } | null;
  isInline: (column: string) => boolean;
  beginEdit: (rowId: string, column: string) => boolean;
  cancelEdit: () => void;
  commitField: (rowId: string, column: string, value: EditScalar) => void;
  unsetField: (rowId: string, field: string) => void;
  editorSeed: (rowId: string, column: string) => string | boolean;
  fieldValue: (rowId: string, column: string) => string | boolean | null;
  isDeleted: (rowId: string) => boolean;
  fieldDiff: (rowId: string, column: string) => FieldDiff | null;
  pendingCount: number;
  diffs: readonly DocumentDiff[];
  decision: ConfirmDecision;
  counts: { edits: number; deletes: number; inserts: number };
  notice: Notice | null;
  fieldNotice: { field: string; key: string } | null;
  clearNotice: () => void;
  apply: () => void;
  discard: () => void;
  undoLocal: () => void;
  redoLocal: () => void;
  canUndoLocal: boolean;
  canRedoLocal: boolean;
  reviewOpen: boolean;
  closeReview: () => void;
  confirmReview: () => void;
  conflict: DocumentConflict | null;
  conflictCurrent: readonly { field: string; value: string }[];
  reapply: () => void;
  discardConflict: () => void;
  dismissConflict: () => void;
  newDocument: () => void;
  duplicate: (rowId: string) => void;
  deleteSelection: (ids: readonly string[]) => void;
  composerId: string | null;
  closeComposer: () => void;
  draftTenant: string;
  /**
   * New document with no tenant in scope. The field stays editable until
   * Apply. A scoped tenant is filled in and locked.
   */
  tenantEditable: boolean;
  setDraftTenant: (value: string) => void;
  /** Stage or update the insert tenant. Invalid values are refused. */
  commitDraftTenant: () => boolean;
  jsonOpen: boolean;
  jsonText: string;
  jsonError: Notice | null;
  jsonBlockKey: string | null;
  openJson: (rowId: string) => void;
  setJsonText: (text: string) => void;
  stageJson: () => void;
  closeJson: () => void;
  focusField: string | null;
  sessionPlan: UndoPlan;
  sessionUndo: () => void;
  showTray: boolean;
  retry: () => void;
  canRetry: boolean;
  applyHeld: boolean;
  busy: boolean;
  vectorBlocked: boolean;
  typeMismatch: readonly string[];
  requestLeave: (run: () => void) => boolean;
  leaveOpen: boolean;
  confirmLeave: (choice: "apply" | "discard" | "stay") => void;
  hydrated: (rowId: string) => HydratedDocument | undefined;
}

export function useWriteSession(input: WriteSessionInput): WriteSession {
  const [mode, setMode] = useState<"view" | "edit">("view");
  const [closed, setClosed] = useState(false);
  const [pending, setPending] = useState<PendingState>(emptyPending);
  const [undoSession, setUndoSession] = useState<UndoSession>(emptyUndoSession);
  const [editing, setEditing] = useState<{ rowId: string; column: string } | null>(null);
  const [composerId, setComposerId] = useState<string | null>(null);
  const [draftTenant, setDraftTenantState] = useState("");
  const [tenantEditable, setTenantEditable] = useState(false);
  const [jsonOpen, setJsonOpen] = useState(false);
  const [jsonText, setJsonText] = useState("");
  const [jsonRowId, setJsonRowId] = useState<string | null>(null);
  const [jsonError, setJsonError] = useState<Notice | null>(null);
  const [reviewOpen, setReviewOpen] = useState(false);
  const [conflict, setConflict] = useState<ConflictView | null>(null);
  const [conflictCurrent, setConflictCurrent] = useState<{ field: string; value: string }[]>([]);
  const [leaveOpen, setLeaveOpen] = useState(false);
  const [notice, setNotice] = useState<Notice | null>(null);
  const [fieldNotice, setFieldNotice] = useState<{ field: string; key: string } | null>(null);
  const [focusField, setFocusField] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [applyHeld, setApplyHeld] = useState(false);
  const [retryBatch, setRetryBatch] = useState<{ table: string; request: WriteRequest; undoOf?: string; source: "tray" | "undo" } | null>(null);

  const pendingRef = useRef(pending);
  const undoRef = useRef(undoSession);
  const busyRef = useRef(false);
  const applyHeldRef = useRef(false);
  const afterRef = useRef<(() => void) | null>(null);
  const leaveRef = useRef<(() => void) | null>(null);
  const seq = useRef(0);
  const mounted = useRef(true);
  const readRowRef = useRef(input.readRow);
  const revealedRef = useRef(input.revealedValues);
  const onAppliedRef = useRef(input.onApplied);
  const onDowngradeRef = useRef(input.onDowngrade);
  const adapterRef = useRef(input.writeAdapter);
  readRowRef.current = input.readRow;
  revealedRef.current = input.revealedValues;
  onAppliedRef.current = input.onApplied;
  onDowngradeRef.current = input.onDowngrade;
  adapterRef.current = input.writeAdapter;

  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);

  const open = input.enabled && !closed;
  const tableName = input.table?.name;
  const vectorBlocked = input.table ? tableHasVector(input.table, input.vectorTables) : false;
  const ctx = useMemo(() => (input.table && input.caps ? toRowCtx(input.table, input.caps, input.vectorTables, input.literals) : null), [input.table, input.caps, input.vectorTables, input.literals]);
  const form = useMemo(() => {
    if (!input.table || !ctx) return null;
    const columns: FormColumn[] = ctx.columns.map((column) => ({
      name: column.name,
      kind: column.kind,
      optional: column.optional,
      system: column.system,
      vector: column.vector,
      literals: column.literals,
      refTable: input.table?.columns.find((item) => item.name === column.name)?.refTable,
    }));
    return buildForm(input.table.name, columns, composerId ? "insert" : "edit");
  }, [input.table, ctx, composerId]);

  const slice = useMemo(() => sliceTable(pending, tableName), [pending, tableName]);
  const diffs = useMemo(() => diffPending(slice), [slice]);
  const decision = useMemo(
    () => confirmChanges(input.environment, diffs.map((item) => ({ op: item.op, table: item.table }))),
    [input.environment, diffs],
  );
  const counts = useMemo(() => countOps(diffs), [diffs]);
  const sessionPlan = useMemo(() => peekUndo(undoSession), [undoSession]);
  const ctxRef = useRef(ctx);
  const tableRef = useRef(tableName);
  const tenantRef = useRef(input.tenantId);
  const vectorRef = useRef(input.vectorTables);
  const formRef = useRef(form);
  const composerRef = useRef<string | null>(null);
  const draftTenantRef = useRef("");
  const tenantEditableRef = useRef(false);
  const extraFieldsRef = useRef<Record<string, EditScalar>>({});
  // Drafts typed before the tenant is valid. State so the form can show them.
  const [extraFields, setExtraFields] = useState<Record<string, EditScalar>>({});
  ctxRef.current = ctx;
  tableRef.current = tableName;
  tenantRef.current = input.tenantId;
  vectorRef.current = input.vectorTables;
  formRef.current = form;
  composerRef.current = composerId;
  draftTenantRef.current = draftTenant;
  tenantEditableRef.current = tenantEditable;

  function commitPending(next: PendingState) {
    pendingRef.current = next;
    setPending(next);
  }

  function commitUndo(next: UndoSession) {
    undoRef.current = next;
    setUndoSession(next);
  }

  useEffect(() => {
    if (!open && mode === "edit") setMode("view");
  }, [open, mode]);

  useEffect(() => {
    if (!open || mode !== "edit") return;
    let timer = window.setTimeout(() => setMode("view"), input.idleMs);
    const bump = () => {
      window.clearTimeout(timer);
      timer = window.setTimeout(() => setMode("view"), input.idleMs);
    };
    document.addEventListener("pointerdown", bump);
    document.addEventListener("keydown", bump);
    return () => {
      window.clearTimeout(timer);
      document.removeEventListener("pointerdown", bump);
      document.removeEventListener("keydown", bump);
    };
  }, [open, mode, input.idleMs]);

  useEffect(() => {
    if (!open || mode !== "edit" || !input.rowId || !tableName) return;
    let cancel = false;
    void hydrate(input.rowId).then(() => {
      if (cancel) return;
    });
    return () => {
      cancel = true;
    };
    // Re-hydrate when the set of revealed columns changes so Edit as JSON can include them.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, mode, input.rowId, tableName, revealedSignature(input.rowId, input.revealedValues)]);

  async function hydrate(rowId: string): Promise<PendingState | null> {
    const table = tableRef.current;
    if (!table) return null;
    try {
      const row = await readRowRef.current(table, rowId);
      if (!mounted.current) return null;
      if (row.id !== rowId) return null;
      const hydrateInput = toHydrateInput(table, row, revealedRef.current(rowId));
      const result = reducePending(pendingRef.current, { type: "hydrate", input: hydrateInput });
      if (result.refusal) {
        setNotice({ key: result.refusal.messageKey, vars: { field: result.refusal.field ?? "" } });
        return null;
      }
      commitPending(result.state);
      return result.state;
    } catch (error) {
      if (!mounted.current) return null;
      const request = error instanceof DataBrowserRequestError ? error : null;
      setNotice({ key: request ? `error.${request.code}` : "error.generic" });
      return null;
    }
  }

  function isInline(column: string): boolean {
    if (mode !== "edit" || !input.caps?.canEdit) return false;
    const field = formRef.current?.fields.find((item) => item.name === column);
    if (!field || field.surface !== "inline") return false;
    if (field.control === "readonly" || field.control === "none" || field.vector) return false;
    return field.control === "text" || field.control === "decimal" || field.control === "boolean" || field.control === "select";
  }

  function beginEdit(rowId: string, column: string): boolean {
    if (!isInline(column)) {
      if (mode === "edit" && input.caps?.canEdit) setFocusField(column);
      return false;
    }
    void hydrate(rowId).then((state) => {
      if (!mounted.current || !state) return;
      setEditing({ rowId, column });
    });
    return true;
  }

  function commitField(rowId: string, column: string, value: EditScalar) {
    const current = ctxRef.current;
    if (!current) return;
    if (rowId === composerRef.current && tenantEditableRef.current && !composerInsertStaged(current.capabilities.name, rowId)) {
      const next = { ...extraFieldsRef.current };
      // Back to the blank new-document value: do not write it later.
      if (isEmptyDraft(value)) delete next[column];
      else next[column] = value;
      replaceExtra(next);
      commitDraftTenant();
      return;
    }
    const result = reducePending(pendingRef.current, { type: "setField", ctx: current, id: rowId, field: column, value });
    if (result.refusal) {
      setNotice({ key: result.refusal.messageKey, vars: { field: result.refusal.field ?? column } });
      setFieldNotice({ field: column, key: result.refusal.messageKey });
      return;
    }
    setFieldNotice(null);
    commitPending(result.state);
    setEditing(null);
  }

  function unsetField(rowId: string, field: string) {
    const current = ctxRef.current;
    if (!current) return;
    const result = reducePending(pendingRef.current, { type: "unsetField", ctx: current, id: rowId, field });
    if (result.refusal) {
      setNotice({ key: result.refusal.messageKey, vars: { field: result.refusal.field ?? field } });
      return;
    }
    commitPending(result.state);
  }

  function editorSeed(rowId: string, column: string): string | boolean {
    const field = formRef.current?.fields.find((item) => item.name === column);
    const doc = pending.hydrated[pendingKey(tableName ?? "", rowId)];
    const masked = Boolean(doc?.masked.includes(column) && !doc.revealed.includes(column)) || isSecretColumn(column) || isEmailColumn(column);
    if (masked && !doc?.revealed.includes(column)) return field?.control === "boolean" ? false : "";
    // A number lives in `decimals`. `values` holds that same text, and also
    // a stored string such as "5", which must stay a string.
    if (doc && doc.decimals[column] !== undefined && field?.control !== "json") return doc.decimals[column] ?? "";
    const raw = doc?.values[column];
    if (field?.control === "boolean") return raw === true;
    if (field?.control === "json") {
      if (typeof raw === "string") return raw;
      if (raw === undefined) return "";
      return stableJson(raw);
    }
    if (typeof raw === "string") return raw;
    if (typeof raw === "boolean") return raw ? "true" : "false";
    return "";
  }

  function fieldValue(rowId: string, column: string): string | boolean | null {
    const entry = pending.entries.find((item) => item.table === tableName && item.id === rowId);
    const staged = entry?.op === "insert" ? entry.fields[column] : entry?.op === "patch" ? entry.set[column] : undefined;
    // Until the insert exists, the form shows the draft that Apply will write.
    const scalar = staged ?? (rowId === composerId ? extraFields[column] : undefined);
    if (scalar?.t === "string" || scalar?.t === "decimal") return scalar.v;
    if (scalar?.t === "boolean") return scalar.v;
    if (scalar?.t === "json") return scalar.text;
    if (scalar?.t === "null") return null;
    const seeded = editorSeed(rowId, column);
    return seeded === "" ? null : seeded;
  }

  function nextClientId(): string {
    seq.current += 1;
    return `new-${seq.current}`;
  }

  function composerInsertStaged(table: string, clientId: string): boolean {
    return pendingRef.current.entries.some((entry) => entry.table === table && entry.id === clientId && entry.op === "insert");
  }

  function rememberDraft(tenant: string) {
    draftTenantRef.current = tenant;
    setDraftTenantState(tenant);
  }

  function replaceExtra(next: Record<string, EditScalar>) {
    extraFieldsRef.current = next;
    setExtraFields(next);
  }

  function armComposer(clientId: string, tenant: string, editable: boolean) {
    replaceExtra({});
    composerRef.current = clientId;
    draftTenantRef.current = tenant;
    tenantEditableRef.current = editable;
    setComposerId(clientId);
    setDraftTenantState(tenant);
    setTenantEditable(editable);
  }

  function closeComposer() {
    composerRef.current = null;
    tenantEditableRef.current = false;
    replaceExtra({});
    setComposerId(null);
    setTenantEditable(false);
  }

  function newDocument() {
    const current = ctxRef.current;
    if (!current?.capabilities.canInsert) return;
    const clientId = nextClientId();
    const tenant = tenantRef.current ?? "";
    if (!TENANT_ID.test(tenant)) {
      // No scope: keep tenantId editable and do not stage on the first keystroke.
      armComposer(clientId, tenant, true);
      return;
    }
    const result = reducePending(pendingRef.current, { type: "insert", ctx: current, clientId, tenantId: tenant });
    if (result.refusal) {
      setNotice({ key: result.refusal.messageKey, vars: { field: result.refusal.field ?? "" } });
      return;
    }
    commitPending(result.state);
    armComposer(clientId, tenant, false);
  }

  function setDraftTenantValue(value: string) {
    rememberDraft(value);
  }

  /**
   * Stage the insert when the tenant field blurs or Apply runs.
   * `tenantId` must match the engine rule (`[A-Za-z0-9_.-]{1,64}`) first.
   * A later edit replaces the pending insert's tenant while the composer is open.
   */
  function commitDraftTenant(): boolean {
    if (!tenantEditableRef.current) return true;
    const current = ctxRef.current;
    const clientId = composerRef.current;
    const tenant = draftTenantRef.current;
    if (!current || !clientId) return true;
    if (!TENANT_ID.test(tenant)) {
      setNotice({ key: "write.tenantInvalid", vars: { field: "tenantId" } });
      setFieldNotice({ field: "tenantId", key: "write.tenantInvalid" });
      return false;
    }
    setFieldNotice((notice) => (notice?.field === "tenantId" ? null : notice));
    const table = current.capabilities.name;
    const existing = pendingRef.current.entries.find((entry) => entry.table === table && entry.id === clientId);
    const stagedFields = existing?.op === "insert" ? existing.fields : {};
    const fields = { ...extraFieldsRef.current, ...stagedFields };
    if (existing?.op === "insert" && existing.tenantId === tenant && Object.keys(extraFieldsRef.current).length === 0) return true;
    let state = pendingRef.current;
    let squashUndo = false;
    if (existing?.op === "insert") {
      const dropped = reducePending(state, { type: "discardOne", table, id: clientId });
      if (!dropped.changed) {
        setNotice({ key: "write.tenantInvalid", vars: { field: "tenantId" } });
        return false;
      }
      state = dropped.state;
      squashUndo = true;
    } else if (existing) {
      setNotice({ key: "write.tenantInvalid", vars: { field: "tenantId" } });
      return false;
    }
    const result = reducePending(state, { type: "insert", ctx: current, clientId, tenantId: tenant, fields });
    if (!result.changed) {
      const key = result.refusal?.messageKey ?? "write.tenantInvalid";
      setNotice({ key, vars: { field: result.refusal?.field ?? "tenantId" } });
      setFieldNotice({ field: result.refusal?.field ?? "tenantId", key });
      return false;
    }
    // discard + insert push two snapshots. Drop the empty one so one undo
    // restores the previous tenant instead of removing the document.
    const undo = squashUndo ? result.state.undo.slice(0, -1) : result.state.undo;
    replaceExtra({});
    commitPending({ ...result.state, undo });
    return true;
  }

  async function duplicate(rowId: string) {
    const current = ctxRef.current;
    if (!current?.capabilities.canInsert) return;
    const state = await hydrate(rowId);
    if (!state || !mounted.current) return;
    const live = ctxRef.current;
    if (!live) return;
    const doc = state.hydrated[pendingKey(live.capabilities.name, rowId)];
    const scoped = tenantRef.current ?? "";
    const fromDoc = typeof doc?.values.tenantId === "string" ? doc.values.tenantId : "";
    const tenant = TENANT_ID.test(scoped) ? scoped : fromDoc;
    const clientId = nextClientId();
    const result = reducePending(pendingRef.current, { type: "duplicate", ctx: live, sourceId: rowId, clientId, tenantId: tenant });
    if (result.refusal) {
      setNotice({ key: result.refusal.messageKey, vars: { field: result.refusal.field ?? "" } });
      return;
    }
    commitPending(result.state);
    armComposer(clientId, tenant, false);
  }

  async function deleteSelection(ids: readonly string[]) {
    const current = ctxRef.current;
    if (!current?.capabilities.canDelete) return;
    if (ids.length > 500) {
      setNotice({ key: "write.tooMany" });
      return;
    }
    let state = pendingRef.current;
    if (ids.length <= 25) {
      for (const id of ids) {
        const next = await hydrate(id);
        if (next) state = pendingRef.current;
      }
    }
    if (!mounted.current) return;
    const live = ctxRef.current;
    if (!live) return;
    const result = reducePending(state, { type: "delete", ctx: live, ids });
    if (result.refusal) {
      setNotice({ key: result.refusal.messageKey, vars: { field: result.refusal.field ?? "" } });
      return;
    }
    commitPending(result.state);
  }

  function discard() {
    const table = tableRef.current;
    if (!table) return;
    let state = pendingRef.current;
    const ids = state.entries.filter((entry) => entry.table === table).map((entry) => entry.id);
    for (const id of ids) state = reducePending(state, { type: "discardOne", table, id }).state;
    commitPending(state);
    closeComposer();
    setEditing(null);
    setJsonOpen(false);
    setReviewOpen(false);
    afterRef.current = null;
  }

  function undoLocal() {
    const result = reducePending(pendingRef.current, { type: "undo" });
    if (result.refusal) setNotice({ key: result.refusal.messageKey });
    else commitPending(result.state);
  }

  function redoLocal() {
    const result = reducePending(pendingRef.current, { type: "redo" });
    if (result.refusal) setNotice({ key: result.refusal.messageKey });
    else commitPending(result.state);
  }

  async function sendSlice(source: PendingState) {
    const adapter = adapterRef.current;
    const table = tableRef.current;
    if (!adapter || !table || busyRef.current || applyHeldRef.current) return;
    const built = toWriteBatch(source, { vectorTables: vectorRef.current });
    if (!built.ok) {
      setNotice({ key: built.messageKey, vars: { field: built.field ?? "", table: built.table ?? table } });
      return;
    }
    busyRef.current = true;
    setBusy(true);
    seq.current += 1;
    const applyId = `apply-${seq.current}`;
    const landed: { table: string; request: WriteRequest; responseAudit: string; responseResults: { id: string; version: number }[]; before: Record<string, HydratedDocument> }[] = [];
    try {
      for (const batch of built.batches) {
        try {
          const response = await adapter.writes(batch.table, batch.request);
          const before: Record<string, HydratedDocument> = {};
          for (const entry of source.entries) {
            if (entry.table !== batch.table || entry.op === "insert") continue;
            const doc = source.hydrated[entry.key];
            if (doc) before[entry.id] = doc;
          }
          landed.push({ table: batch.table, request: batch.request, responseAudit: response.auditId, responseResults: response.results, before });
        } catch (error) {
          if (!mounted.current) return;
          const failure = failureOf(error);
          const interpreted = interpretWrite({ table: batch.table, batch: batch.request, body: failure.body, status: failure.status, pending: source });
          handleInterpreted(interpreted, batch.table, batch.request, "tray");
          return;
        }
      }
    } finally {
      busyRef.current = false;
      if (mounted.current) setBusy(false);
    }
    if (!mounted.current) return;
    const keys = new Set(source.entries.map((entry) => entry.key));
    const hydrated = { ...pendingRef.current.hydrated };
    for (const key of keys) delete hydrated[key];
    commitPending({
      ...pendingRef.current,
      entries: pendingRef.current.entries.filter((entry) => !keys.has(entry.key)),
      hydrated,
      undo: [],
      redo: [],
    });
    commitUndo(
      rememberWrites(
        undoRef.current,
        landed.map((item) => ({
          applyId,
          table: item.table,
          ops: item.request.ops,
          results: item.responseResults,
          auditId: item.responseAudit,
          before: item.before,
        })),
      ),
    );
    setReviewOpen(false);
    closeComposer();
    setJsonOpen(false);
    setEditing(null);
    setRetryBatch(null);
    setNotice({ key: "write.applied" });
    onAppliedRef.current();
    const after = afterRef.current;
    afterRef.current = null;
    after?.();
  }

  function handleInterpreted(
    interpreted: ReturnType<typeof interpretWrite>,
    table: string,
    batch: WriteRequest,
    source: "tray" | "undo",
    undoOf?: string,
  ) {
    if (interpreted.kind === "conflict") {
      setReviewOpen(false);
      setConflict({ source, conflict: interpreted.conflict, table, batch, undoOf });
      setConflictCurrent([]);
      void readRowRef.current(table, interpreted.conflict.id).then(
        (row) => {
          if (mounted.current) setConflictCurrent(currentLines(row));
        },
        () => {
          if (mounted.current) setNotice({ key: "write.currentRefetch" });
        },
      );
      setNotice({ key: interpreted.messageKey, vars: interpreted.messageVars });
      return;
    }
    if (interpreted.kind === "downgrade") {
      setClosed(true);
      setMode("view");
      onDowngradeRef.current(interpreted.downgrade);
      setNotice({ key: interpreted.messageKey, vars: interpreted.messageVars });
      return;
    }
    if (interpreted.kind === "field") {
      setFieldNotice({ field: interpreted.field, key: interpreted.messageKey });
      setNotice({ key: interpreted.messageKey, vars: { field: interpreted.field } });
      return;
    }
    if (interpreted.kind === "retry") {
      setRetryBatch({ table, request: batch, undoOf, source });
      setNotice({ key: interpreted.messageKey });
      return;
    }
    if (interpreted.kind === "maybe_applied") {
      applyHeldRef.current = true;
      setApplyHeld(true);
      setNotice({ key: interpreted.messageKey });
      return;
    }
    setNotice({ key: interpreted.messageKey });
  }

  function apply() {
    if (applyHeldRef.current || busyRef.current) return;
    if (!commitDraftTenant()) return;
    const table = tableRef.current;
    if (!table) return;
    const source = sliceTable(pendingRef.current, table);
    if (source.entries.length === 0) return;
    const next = confirmChanges(
      input.environment,
      source.entries.map((entry) => ({ op: entry.op, table: entry.table })),
    );
    if (next.kind === "none") return;
    if (next.kind === "apply") {
      void sendSlice(source);
      return;
    }
    setReviewOpen(true);
  }

  function confirmReview() {
    const table = tableRef.current;
    if (!table) return;
    void sendSlice(sliceTable(pendingRef.current, table));
  }

  function closeReview() {
    setReviewOpen(false);
    afterRef.current = null;
  }

  async function hydrateVersion(table: string, rowId: string, version: number): Promise<PendingState | null> {
    let row: RowResponse;
    try {
      row = await readRowRef.current(table, rowId);
    } catch {
      if (mounted.current) setNotice({ key: "write.currentRefetch" });
      return null;
    }
    if (!mounted.current) return null;
    // Apply on top is refused until this refetch is the conflict's version.
    // Hydrating some other version would let undo write the stale before.
    if (row.id !== rowId || row.version !== version) {
      setNotice({ key: "write.hydrateFirst" });
      return null;
    }
    const hydrateInput = toHydrateInput(table, row, revealedRef.current(rowId));
    const result = reducePending(pendingRef.current, { type: "hydrate", input: hydrateInput });
    if (result.refusal) {
      setNotice({ key: result.refusal.messageKey, vars: { field: result.refusal.field ?? "" } });
      return null;
    }
    commitPending(result.state);
    return result.state;
  }

  async function reapply() {
    const current = conflict;
    if (!current) return;
    const state = await hydrateVersion(current.table, current.conflict.id, current.conflict.currentVersion);
    if (!state || !mounted.current) return;
    if (current.source !== "tray") {
      // The compensating batch was already built from an older before.
      // Bumping its expectedVersion would write that stale before on top.
      setNotice({ key: "write.partialUndo" });
      return;
    }
    const next = reapplyOnTop(state, current.conflict);
    if (next.refusal) {
      setNotice({ key: next.refusal.messageKey, vars: { field: next.refusal.field ?? "" } });
      return;
    }
    commitPending(next.state);
    setConflict(null);
    setConflictCurrent([]);
    await sendSlice(sliceTable(next.state, current.table));
  }

  function discardConflict() {
    const current = conflict;
    if (!current) return;
    if (current.source === "tray") commitPending(discardYours(pendingRef.current, current.conflict).state);
    else commitUndo(dropUndo(undoRef.current));
    setConflict(null);
    setConflictCurrent([]);
  }

  function dismissConflict() {
    setConflict(null);
    setConflictCurrent([]);
  }

  async function sendDirect(table: string, request: WriteRequest, undoOf: string | undefined, source: "tray" | "undo") {
    const adapter = adapterRef.current;
    if (!adapter || busyRef.current) return;
    busyRef.current = true;
    setBusy(true);
    try {
      const options: WriteCallOptions | undefined = undoOf ? { undoOf } : undefined;
      await adapter.writes(table, request, options);
      if (source === "undo") commitUndo(dropUndo(undoRef.current));
      setNotice({ key: "write.applied" });
      setRetryBatch(null);
      onAppliedRef.current();
    } catch (error) {
      if (!mounted.current) return;
      const failure = failureOf(error);
      const interpreted = interpretWrite({ table, batch: request, body: failure.body, status: failure.status, pending: pendingRef.current });
      handleInterpreted(interpreted, table, request, source, undoOf);
    } finally {
      busyRef.current = false;
      if (mounted.current) setBusy(false);
    }
  }

  async function sessionUndo() {
    const plan = peekUndo(undoRef.current);
    if (!plan.enabled || busyRef.current) return;
    const adapter = adapterRef.current;
    if (!adapter) return;
    busyRef.current = true;
    setBusy(true);
    try {
      for (const batch of plan.batches) {
        try {
          await adapter.writes(batch.table, batch.request, { undoOf: batch.undoOf });
        } catch (error) {
          if (!mounted.current) return;
          const failure = failureOf(error);
          const interpreted = interpretWrite({
            table: batch.table,
            batch: batch.request,
            body: failure.body,
            status: failure.status,
            pending: pendingRef.current,
          });
          handleInterpreted(interpreted, batch.table, batch.request, "undo", batch.undoOf);
          return;
        }
      }
    } finally {
      busyRef.current = false;
      if (mounted.current) setBusy(false);
    }
    if (!mounted.current) return;
    commitUndo(dropUndo(undoRef.current));
    setNotice({ key: plan.unrestored.length > 0 ? "write.partialUndo" : "write.applied" });
    onAppliedRef.current();
  }

  function retry() {
    const batch = retryBatch;
    if (!batch) return;
    setRetryBatch(null);
    if (batch.source === "undo") void sendDirect(batch.table, batch.request, batch.undoOf, "undo");
    else void sendSlice(sliceTable(pendingRef.current, batch.table));
  }

  function openJson(rowId: string) {
    if (mode !== "edit" || input.caps?.canEdit !== true) return;
    if (vectorBlocked) {
      setNotice({ key: "write.vectorReplace" });
      return;
    }
    void hydrate(rowId).then((state) => {
      if (!state || !mounted.current) return;
      const table = tableRef.current;
      if (!table) return;
      const doc = state.hydrated[pendingKey(table, rowId)];
      if (!doc) return;
      if (doc.vectors.length > 0 || vectorBlocked) {
        setNotice({ key: "write.vectorReplace" });
        return;
      }
      if (doc.masked.some((name) => !doc.revealed.includes(name))) {
        setNotice({ key: "write.revealJson" });
        return;
      }
      setJsonError(null);
      setJsonText(draftJson(doc));
      setJsonRowId(rowId);
      setJsonOpen(true);
    });
  }

  function stageJson() {
    const current = ctxRef.current;
    if (!current || !jsonRowId) return;
    const result = reducePending(pendingRef.current, { type: "replaceDocument", ctx: current, id: jsonRowId, text: jsonText });
    if (result.refusal) {
      const next = { key: result.refusal.messageKey, vars: { field: result.refusal.field ?? "" } };
      setJsonError(next);
      setNotice(next);
      return;
    }
    commitPending(result.state);
    setJsonOpen(false);
    setJsonError(null);
  }

  function jsonBlockKeyFor(rowId: string | undefined): string | null {
    if (!input.table) return null;
    if (vectorBlocked) return "write.vectorReplace";
    if (!rowId) return null;
    const doc = pending.hydrated[pendingKey(input.table.name, rowId)];
    if (doc?.vectors.length) return "write.vectorReplace";
    const secretColumns = input.table.columns.filter((column) => isSecretColumn(column.name) || isEmailColumn(column.name));
    if (secretColumns.length === 0) return doc?.masked.some((name) => !doc.revealed.includes(name)) ? "write.revealJson" : null;
    const revealed = revealedRef.current(rowId);
    for (const column of secretColumns) {
      if (!Object.prototype.hasOwnProperty.call(revealed, column.name)) {
        if (!doc) return "write.revealJson";
        if (doc.masked.includes(column.name) && !doc.revealed.includes(column.name)) return "write.revealJson";
      }
    }
    if (doc?.masked.some((name) => !doc.revealed.includes(name))) return "write.revealJson";
    return null;
  }

  function requestLeave(run: () => void): boolean {
    const table = tableRef.current;
    const pendingHere = table ? pendingRef.current.entries.some((entry) => entry.table === table) : false;
    if (!pendingHere) {
      run();
      return false;
    }
    leaveRef.current = run;
    setLeaveOpen(true);
    return true;
  }

  function confirmLeave(choice: "apply" | "discard" | "stay") {
    const run = leaveRef.current;
    if (choice === "stay" || !run) {
      leaveRef.current = null;
      setLeaveOpen(false);
      return;
    }
    if (choice === "discard") {
      leaveRef.current = null;
      setLeaveOpen(false);
      discard();
      run();
      return;
    }
    setLeaveOpen(false);
    afterRef.current = () => {
      leaveRef.current = null;
      run();
    };
    apply();
  }

  const typeMismatch = input.rowId && tableName ? (pending.hydrated[pendingKey(tableName, input.rowId)]?.typeMismatch ?? []) : [];
  const pendingCount = slice.entries.length;
  const showTray = pendingCount > 0 || undoSession.applied.length > 0;

  return {
    mode,
    setMode,
    open,
    form: mode === "edit" ? form : null,
    ctx,
    editing,
    isInline,
    beginEdit,
    cancelEdit: () => setEditing(null),
    commitField,
    unsetField,
    editorSeed,
    fieldValue,
    isDeleted: (rowId) => slice.entries.some((entry) => entry.id === rowId && entry.op === "delete"),
    fieldDiff: (rowId, column) => diffs.find((item) => item.id === rowId)?.fields.find((field) => field.field === column) ?? null,
    pendingCount,
    diffs,
    decision,
    counts,
    notice,
    fieldNotice,
    clearNotice: () => setNotice(null),
    apply,
    discard,
    undoLocal,
    redoLocal,
    canUndoLocal: pending.undo.length > 0,
    canRedoLocal: pending.redo.length > 0,
    reviewOpen,
    closeReview,
    confirmReview,
    conflict: conflict?.conflict ?? null,
    conflictCurrent,
    reapply: () => void reapply(),
    discardConflict,
    dismissConflict,
    newDocument,
    duplicate: (rowId) => void duplicate(rowId),
    deleteSelection: (ids) => void deleteSelection(ids),
    composerId,
    closeComposer,
    draftTenant,
    tenantEditable,
    setDraftTenant: setDraftTenantValue,
    commitDraftTenant,
    jsonOpen,
    jsonText,
    jsonError,
    jsonBlockKey: mode === "edit" ? jsonBlockKeyFor(input.rowId) : null,
    openJson,
    setJsonText,
    stageJson,
    closeJson: () => {
      setJsonOpen(false);
      setJsonError(null);
    },
    focusField,
    sessionPlan,
    sessionUndo: () => void sessionUndo(),
    showTray,
    retry,
    canRetry: retryBatch !== null,
    applyHeld,
    busy,
    vectorBlocked,
    typeMismatch,
    requestLeave,
    leaveOpen,
    confirmLeave,
    hydrated: (rowId) => (tableName ? pending.hydrated[pendingKey(tableName, rowId)] : undefined),
  };
}

export function toHydrateInput(table: string, row: RowResponse, revealedValues: Readonly<Record<string, unknown>>): HydrateInput {
  const values: Record<string, unknown> = {};
  const masked: string[] = [];
  const keys = new Set([...Object.keys(row.values), ...Object.keys(revealedValues)]);
  for (const key of keys) {
    const revealed = Object.prototype.hasOwnProperty.call(revealedValues, key);
    const stored = row.values[key];
    const raw = revealed ? revealedValues[key] : stored;
    // Nested `•` and secret or email keys mark the whole top-level field.
    // The mask text is dropped unless this field was revealed.
    const secret = isSecretColumn(key) || isEmailColumn(key) || valueContainsMask(stored) || valueContainsMask(raw);
    if (secret) masked.push(key);
    if (secret && !revealed) continue;
    if (raw !== undefined) values[key] = raw;
  }
  if (row.tenantId && values.tenantId === undefined && !isSecretColumn("tenantId")) values.tenantId = row.tenantId;
  return {
    table,
    id: row.id,
    version: row.version,
    values,
    masked,
    revealed: masked.filter((key) => Object.prototype.hasOwnProperty.call(revealedValues, key)),
  };
}

/** True when a value still carries a mask at any depth (`maskJson`'s shape). */
function valueContainsMask(value: unknown): boolean {
  if (typeof value === "string") return value.includes("\u2022");
  if (Array.isArray(value)) return value.some((item) => valueContainsMask(item));
  if (typeof value !== "object" || value === null) return false;
  const record = value as Record<string, unknown>;
  for (const key of Object.keys(record)) {
    if (isSecretColumn(key) || isEmailColumn(key)) return true;
    if (valueContainsMask(record[key])) return true;
  }
  return false;
}

export function tableHasVector(table: TableInfo, vectorTables?: readonly string[]): boolean {
  if (vectorTables?.includes(table.name)) return true;
  if (table.indexes.some((index) => VECTOR_NAME.test(index.name))) return true;
  if (table.columns.some((column) => VECTOR_NAME.test(column.name))) return true;
  return false;
}

function toRowCtx(
  table: TableInfo,
  caps: TableCapabilities,
  vectorTables: readonly string[] | undefined,
  literals: Readonly<Record<string, readonly LiteralValue[]>> | undefined,
): RowCtx {
  return {
    capabilities: caps,
    hasVectorIndex: tableHasVector(table, vectorTables),
    strict: table.strict !== false,
    columns: table.columns.map((column) => ({
      name: column.name,
      kind: column.kind,
      optional: column.optional,
      system: column.system,
      vector: VECTOR_NAME.test(column.name),
      literals: literals?.[`${table.name}.${column.name}`],
    })),
  };
}

function sliceTable(state: PendingState, table: string | undefined): PendingState {
  if (!table) return { ...state, entries: [] };
  return { ...state, entries: state.entries.filter((entry) => entry.table === table) };
}

function countOps(diffs: readonly DocumentDiff[]): { edits: number; deletes: number; inserts: number } {
  let edits = 0;
  let deletes = 0;
  let inserts = 0;
  for (const diff of diffs) {
    if (diff.op === "delete") deletes += 1;
    else if (diff.op === "insert") inserts += 1;
    else edits += 1;
  }
  return { edits, deletes, inserts };
}

function draftJson(doc: HydratedDocument): string {
  const out: Record<string, unknown> = {};
  for (const key of Object.keys(doc.values).sort()) {
    if (key === "id" || key === "tenantId") continue;
    if (doc.masked.includes(key) && !doc.revealed.includes(key)) continue;
    if (doc.vectors.includes(key)) continue;
    const decimal = doc.decimals[key];
    if (decimal !== undefined) {
      const wired = wireNumber(decimal, doc.decimalKinds[key] ?? "number");
      out[key] = wired === null ? decimal : wired;
    } else out[key] = doc.values[key];
  }
  return JSON.stringify(out, null, 2);
}

function currentLines(row: RowResponse): { field: string; value: string }[] {
  const lines: { field: string; value: string }[] = [];
  for (const key of Object.keys(row.values).sort()) {
    if (key === "id") continue;
    const raw = row.values[key];
    if (isSecretColumn(key) || isEmailColumn(key) || valueContainsMask(raw)) {
      lines.push({ field: key, value: SECRET_MASK });
      continue;
    }
    lines.push({ field: key, value: displayPlain(raw) });
  }
  return lines;
}

function displayPlain(value: unknown): string {
  if (value === null || value === undefined) return "";
  if (typeof value === "string") return value;
  if (typeof value === "boolean") return value ? "true" : "false";
  if (typeof value === "number") return String(value);
  return stableJson(value);
}

function revealedSignature(rowId: string | undefined, revealedValues: (rowId: string) => Readonly<Record<string, unknown>>): string {
  if (!rowId) return "";
  return Object.keys(revealedValues(rowId)).sort().join("\u0000");
}

/** A new document starts blank. That value is not an insert field. */
function isEmptyDraft(value: EditScalar): boolean {
  if (value.t === "string" || value.t === "decimal") return value.v === "";
  if (value.t === "json") return value.text === "";
  if (value.t === "boolean") return value.v === false;
  return true;
}

function failureOf(error: unknown): { status: number; body: unknown } {
  if (error instanceof DataBrowserWriteError) return { status: error.status, body: error.body };
  if (typeof error === "object" && error !== null && "body" in error) {
    const status = "status" in error && typeof (error as { status?: unknown }).status === "number" ? (error as { status: number }).status : 400;
    return { status, body: (error as { body: unknown }).body };
  }
  if (error instanceof DataBrowserRequestError) {
    return { status: statusOf(error.code), body: { error: { code: error.code, message: error.message } } };
  }
  return { status: 500, body: null };
}

export function diffText(field: FieldDiff): string {
  return formatFieldDiff(field);
}
