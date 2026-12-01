/**
 * Session undo after Apply: a new write that compensates the previous one.
 *
 * The hydrated "before" stays on the session object, in memory. Nothing here
 * reads or writes `localStorage` (the before can be PII). Reloading the page
 * drops the stack. The UI says so (`write.undoReload`).
 *
 * The compensating batch uses `expectedVersion` from the write response
 * (the version the write stored). `undoOf` is the `auditId` of that write.
 * It is NOT placed in the JSON body. The route denies unknown fields, and
 * `http_writes` stores `undo_of: None` (`src/databrowse.rs`). The app passes
 * `undoOf` beside the body (`DataBrowserWriteAdapter.writes`) until the
 * engine reads it.
 *
 * Deletes cannot be undone by re-inserting the same id. `validate_insert`
 * rejects a document that contains `id` (`immutable_field`). The engine then
 * assigns a new ULID. Restoring a different id would break references, so
 * delete undo is disabled even when ≤ {@link DELETE_UNDO_MAX} rows were
 * hydrated and the before is still in memory. More than that many deletes
 * are not kept for undo at all.
 *
 * A patch or replace is restored only when `before.version` is the
 * `expectedVersion` that write sent. A mismatch means the before is a
 * stale baseline (Apply on top moved the version). Those fields are
 * unrestored (`["*"]`) and the stale values are not written.
 */

import type { WriteOp, WritePatch, WriteRequest, WriteResult } from "./contract";
import { SECRET_MASK } from "./mask";
import { DELETE_BEFORE_LIMIT, stableJson, wireNumber, type HydratedDocument } from "./pending";

/** Insert with a caller-supplied id is rejected. Delete undo stays off. */
export const ENGINE_ACCEPTS_INSERT_ID = false as const;

/** Above this, the tray does not keep deleted documents. */
export const DELETE_UNDO_MAX = DELETE_BEFORE_LIMIT;

export interface AppliedWrite {
  /** Groups the table batches of one Apply. */
  applyId: string;
  table: string;
  ops: readonly WriteOp[];
  results: readonly WriteResult[];
  auditId: string;
  /** id → hydrated before. Memory only. Omit unrevealed secrets. */
  before: Readonly<Record<string, HydratedDocument>>;
}

export interface UndoSession {
  applied: readonly AppliedWrite[];
}

export interface UndoBatch {
  table: string;
  request: WriteRequest;
  /** Audit id of the write this batch undoes. Not part of `request`. */
  undoOf: string;
}

export interface UndoSkip {
  table: string;
  id: string;
  reason: "insert_rejects_id" | "too_many_deletes" | "not_hydrated";
}

export interface UndoPlan {
  enabled: boolean;
  reason?: "nothing" | "deletes_only" | "missing_before";
  batches: readonly UndoBatch[];
  skippedDeletes: readonly UndoSkip[];
  /** Masked fields with no revealed before. They are left as the write set them. */
  unrestored: readonly { table: string; id: string; fields: readonly string[] }[];
}

export function emptyUndoSession(): UndoSession {
  return { applied: [] };
}

export function rememberWrites(session: UndoSession, writes: readonly AppliedWrite[]): UndoSession {
  if (writes.length === 0) return session;
  return { applied: [...session.applied, ...writes] };
}

/** The plan for the last Apply. Does not drop it. */
export function peekUndo(session: UndoSession): UndoPlan {
  return planUndo(lastGroup(session));
}

/** Drop the last Apply after its compensating write succeeds, or when undo is impossible. */
export function dropUndo(session: UndoSession): UndoSession {
  const group = lastGroup(session);
  if (group.length === 0) return session;
  const applyId = group[0]?.applyId;
  return { applied: session.applied.filter((item) => item.applyId !== applyId) };
}

export function planUndo(writes: readonly AppliedWrite[]): UndoPlan {
  if (writes.length === 0) {
    return { enabled: false, reason: "nothing", batches: [], skippedDeletes: [], unrestored: [] };
  }
  const batches: UndoBatch[] = [];
  const skippedDeletes: UndoSkip[] = [];
  const unrestored: { table: string; id: string; fields: string[] }[] = [];
  for (const write of writes) {
    const deleteCount = write.ops.filter((op) => op.op === "delete").length;
    const ops: WriteOp[] = [];
    for (let index = 0; index < write.ops.length; index += 1) {
      const op = write.ops[index];
      const result = write.results[index];
      if (!op) continue;
      if (op.op === "delete") {
        const reason = deleteReason(deleteCount, write.before[op.id]);
        skippedDeletes.push({ table: write.table, id: op.id, reason });
        continue;
      }
      if (!result) continue;
      if (op.op === "insert") {
        ops.push({ op: "delete", id: result.id, expectedVersion: result.version });
        continue;
      }
      const doc = write.before[op.id];
      if (!doc || doc.version !== op.expectedVersion) {
        unrestored.push({ table: write.table, id: op.id, fields: ["*"] });
        continue;
      }
      if (op.op === "patch") {
        const built = compensatePatch(op, result.version, doc);
        if (built.unrestored.length > 0) unrestored.push({ table: write.table, id: op.id, fields: built.unrestored });
        if (built.op) ops.push(built.op);
        continue;
      }
      const replaced = compensateReplace(op, result.version, doc);
      if (replaced.unrestored.length > 0) unrestored.push({ table: write.table, id: op.id, fields: replaced.unrestored });
      if (replaced.op) ops.push(replaced.op);
    }
    if (ops.length > 0) batches.push({ table: write.table, request: { ops }, undoOf: write.auditId });
  }
  const enabled = batches.length > 0;
  let reason: UndoPlan["reason"];
  if (!enabled) reason = skippedDeletes.length > 0 && unrestored.length === 0 ? "deletes_only" : "missing_before";
  if (!enabled && skippedDeletes.length === 0 && unrestored.length === 0) reason = "nothing";
  return { enabled, reason, batches, skippedDeletes, unrestored };
}

function deleteReason(count: number, before: HydratedDocument | undefined): UndoSkip["reason"] {
  if (count > DELETE_UNDO_MAX) return "too_many_deletes";
  if (!before) return "not_hydrated";
  return "insert_rejects_id";
}

function compensatePatch(
  op: Extract<WriteOp, { op: "patch" }>,
  version: number,
  doc: HydratedDocument,
): { op?: WriteOp; unrestored: string[] } {
  const set: Record<string, unknown> = {};
  const unset: string[] = [];
  const unrestored: string[] = [];
  for (const name of Object.keys(op.set ?? {})) {
    if (!canRestore(doc, name)) {
      unrestored.push(name);
      continue;
    }
    if (!Object.prototype.hasOwnProperty.call(doc.values, name)) {
      unset.push(name);
      continue;
    }
    const wired = wireBefore(doc, name);
    if (!wired.ok) {
      unrestored.push(name);
      continue;
    }
    Object.defineProperty(set, name, { value: wired.value, enumerable: true, writable: true, configurable: true });
  }
  for (const name of op.unset ?? []) {
    if (!canRestore(doc, name)) {
      unrestored.push(name);
      continue;
    }
    if (!Object.prototype.hasOwnProperty.call(doc.values, name)) continue;
    const wired = wireBefore(doc, name);
    if (!wired.ok) {
      unrestored.push(name);
      continue;
    }
    Object.defineProperty(set, name, { value: wired.value, enumerable: true, writable: true, configurable: true });
  }
  if (Object.keys(set).length === 0 && unset.length === 0) return { unrestored };
  const next: WritePatch = { op: "patch", id: op.id, expectedVersion: version };
  if (Object.keys(set).length > 0) next.set = set;
  if (unset.length > 0) next.unset = unset;
  return { op: next, unrestored };
}

function compensateReplace(
  op: Extract<WriteOp, { op: "replace" }>,
  version: number,
  doc: HydratedDocument,
): { op?: WriteOp; unrestored: string[] } {
  const unrestored: string[] = [];
  for (const name of doc.masked) {
    if (!doc.revealed.includes(name)) unrestored.push(name);
  }
  if (unrestored.length > 0 || doc.vectors.length > 0) return { unrestored: unrestored.length > 0 ? unrestored : ["vector"] };
  const document: Record<string, unknown> = {};
  for (const name of Object.keys(doc.values)) {
    if (name === "id" || name === "tenantId" || doc.vectors.includes(name)) continue;
    const wired = wireBefore(doc, name);
    if (!wired.ok) {
      unrestored.push(name);
      continue;
    }
    Object.defineProperty(document, name, { value: wired.value, enumerable: true, writable: true, configurable: true });
  }
  if (unrestored.length > 0) return { unrestored };
  return { op: { op: "replace", id: op.id, expectedVersion: version, document }, unrestored };
}

function canRestore(doc: HydratedDocument, field: string): boolean {
  if (doc.masked.includes(field) && !doc.revealed.includes(field)) return false;
  if (doc.vectors.includes(field)) return false;
  return true;
}

function wireBefore(doc: HydratedDocument, field: string): { ok: true; value: unknown } | { ok: false } {
  const raw = doc.values[field];
  // Numeric only when hydration stored a decimal. `decimalKinds` may be the
  // catalog kind of a column whose stored value is still a string.
  if (doc.decimals[field] !== undefined) {
    const wired = wireNumber(doc.decimals[field] ?? "", doc.decimalKinds[field] ?? "number");
    if (wired === null) return { ok: false };
    return { ok: true, value: wired };
  }
  if (typeof raw === "string" || typeof raw === "boolean" || raw === null) return { ok: true, value: raw };
  if (typeof raw === "object") return { ok: true, value: JSON.parse(stableJson(raw)) as unknown };
  return { ok: false };
}

function lastGroup(session: UndoSession): AppliedWrite[] {
  const last = session.applied[session.applied.length - 1];
  if (!last) return [];
  return session.applied.filter((item) => item.applyId === last.applyId);
}

/** Display helper so a review of an undo diff can mask a restored secret. */
export function undoFieldIsMasked(doc: HydratedDocument, field: string): boolean {
  return doc.masked.includes(field);
}

export function maskUndoPreview(value: string, masked: boolean): string {
  return masked ? SECRET_MASK : value;
}
