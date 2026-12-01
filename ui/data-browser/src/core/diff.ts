/**
 * Review diff and the W2 write body.
 *
 * `diffPending` is what the review dialog shows. A masked field is always
 * `•••• → ••••` (`SECRET_MASK` on both sides). The raw value is not a property
 * of the diff, even when hydration kept a revealed copy.
 *
 * `toWriteBatch` splits the tray per table. Each batch is one
 * `POST …/writes` body: `patch` (`set` / `unset` / `expectedVersion`),
 * `insert` (no `id`; `tenantId` is required), `delete` (`expectedVersion`
 * only when the row was hydrated), and `replace` only for Edit as JSON.
 * Replace on a vector table is refused. More than 500 ops in one table
 * refuses the whole Apply (the route's cap; a partial batch would not be
 * all-or-nothing).
 *
 * Numbers are decimal strings on the tray. On the wire they become JSON
 * numbers via `wireNumber`:
 *
 * - `int64` is a JSON integer in ±(2^53−1). The engine's `V::Int64` rejects
 *   a string and rejects anything outside that range (`expected int64`).
 *   A fraction or a larger integer is a field error here, not a rounded number.
 * - `number` is a JSON number. A string is `expected number`. The decimal
 *   is sent only when it round-trips through IEEE-754, so `1.50` becomes `1.5`
 *   and `9007199254740993` is refused.
 */

import { MAX_WRITE_BODY_BYTES, MAX_WRITE_OPS, utf8Bytes, type WriteDelete, type WriteOp, type WritePatch, type WriteRequest } from "./contract";
import { SECRET_MASK } from "./mask";
import {
  jsonTextHasUnsafeInteger,
  stableJson,
  wireNumber,
  type DeleteEntry,
  type EditScalar,
  type InsertEntry,
  type PatchEntry,
  type PendingEntry,
  type PendingState,
  type ReplaceEntry,
} from "./pending";

export interface FieldDiff {
  field: string;
  /** Display text. Masked fields are `SECRET_MASK` and nothing else. */
  before: string;
  after: string;
  masked: boolean;
  unset: boolean;
}

export interface DocumentDiff {
  table: string;
  /** Server id, or the local id of an insert that has not been sent. */
  id: string;
  local: boolean;
  op: PendingEntry["op"];
  fields: FieldDiff[];
}

/** Review line. A masked field is `•••• → ••••` and nothing else. */
export function formatFieldDiff(field: FieldDiff): string {
  return `${field.before} → ${field.after}`;
}

export interface TableWriteBatch {
  table: string;
  request: WriteRequest;
}

export type WriteBatchFailure = {
  ok: false;
  code: "too_many_ops" | "body_too_large" | "invalid_number" | "invalid_json" | "vector_replace" | "invalid_tenant" | "empty_change";
  messageKey: string;
  table?: string;
  id?: string;
  field?: string;
};

export type WriteBatchResult = { ok: true; batches: TableWriteBatch[] } | WriteBatchFailure;

export interface BatchOptions {
  /** Tables whose registry has a vector index. Replace is refused. */
  vectorTables?: readonly string[];
}

export function diffPending(state: PendingState): DocumentDiff[] {
  return [...state.entries]
    .sort((left, right) => left.seq - right.seq)
    .map((entry) => diffEntry(state, entry));
}

/**
 * One batch per table, in tray order. Empty tray → no batches.
 * A table over 500 ops fails the whole call.
 */
export function toWriteBatch(state: PendingState, options?: BatchOptions): WriteBatchResult {
  const ordered = [...state.entries].sort((left, right) => left.seq - right.seq);
  const byTable = new Map<string, PendingEntry[]>();
  for (const entry of ordered) {
    const list = byTable.get(entry.table);
    if (list) list.push(entry);
    else byTable.set(entry.table, [entry]);
  }
  const batches: TableWriteBatch[] = [];
  for (const [table, entries] of byTable) {
    if (entries.length > MAX_WRITE_OPS) {
      return { ok: false, code: "too_many_ops", messageKey: "write.tooMany", table };
    }
    if (options?.vectorTables?.includes(table) && entries.some((entry) => entry.op === "replace")) {
      return { ok: false, code: "vector_replace", messageKey: "write.vectorReplace", table };
    }
    const ops: WriteOp[] = [];
    for (const entry of entries) {
      const built = buildOp(state, entry);
      if (!built.ok) return built;
      ops.push(built.op);
    }
    const request: WriteRequest = { ops };
    if (utf8Bytes(JSON.stringify(request)) > MAX_WRITE_BODY_BYTES) {
      return { ok: false, code: "body_too_large", messageKey: "error.invalid_request", table };
    }
    batches.push({ table, request });
  }
  return { ok: true, batches };
}

function diffEntry(state: PendingState, entry: PendingEntry): DocumentDiff {
  if (entry.op === "patch") return diffPatch(state, entry);
  if (entry.op === "replace") return diffReplace(state, entry);
  if (entry.op === "insert") return diffInsert(entry);
  return diffDelete(state, entry);
}

function diffPatch(state: PendingState, entry: PatchEntry): DocumentDiff {
  const doc = state.hydrated[entry.key];
  const fields: FieldDiff[] = [];
  for (const name of Object.keys(entry.set)) {
    const value = entry.set[name];
    if (!value) continue;
    fields.push(maskedOr(entry, name, () => displayUnknown(doc?.values[name]), () => displayScalar(value), false));
  }
  for (const name of entry.unset) {
    fields.push(maskedOr(entry, name, () => displayUnknown(doc?.values[name]), () => "", true));
  }
  return { table: entry.table, id: entry.id, local: false, op: "patch", fields };
}

function diffReplace(state: PendingState, entry: ReplaceEntry): DocumentDiff {
  const doc = state.hydrated[entry.key];
  const before = doc?.values ?? {};
  const names = [...new Set([...Object.keys(before), ...Object.keys(entry.document)])].filter((name) => name !== "id" && name !== "tenantId").sort();
  const fields: FieldDiff[] = [];
  for (const name of names) {
    const masked = isMasked(entry, name) || (doc?.masked.includes(name) ?? false);
    const hasLeft = Object.prototype.hasOwnProperty.call(before, name);
    const hasRight = Object.prototype.hasOwnProperty.call(entry.document, name);
    if (masked) {
      fields.push({ field: name, before: SECRET_MASK, after: SECRET_MASK, masked: true, unset: !hasRight && hasLeft });
      continue;
    }
    const left = hasLeft ? displayUnknown(before[name]) : "";
    const right = hasRight ? displayUnknown(entry.document[name]) : "";
    if (left === right) continue;
    fields.push({ field: name, before: left, after: right, masked: false, unset: !hasRight && left !== "" });
  }
  return { table: entry.table, id: entry.id, local: false, op: "replace", fields };
}

function diffInsert(entry: InsertEntry): DocumentDiff {
  const fields: FieldDiff[] = [
    {
      field: "tenantId",
      before: "",
      after: entry.tenantId,
      masked: false,
      unset: false,
    },
  ];
  for (const name of Object.keys(entry.fields).sort()) {
    const value = entry.fields[name];
    if (!value) continue;
    fields.push(maskedOr(entry, name, () => "", () => displayScalar(value), false));
  }
  return { table: entry.table, id: entry.id, local: true, op: "insert", fields };
}

function diffDelete(state: PendingState, entry: DeleteEntry): DocumentDiff {
  const doc = entry.before ?? state.hydrated[entry.key];
  const fields: FieldDiff[] = [];
  if (!doc) {
    return { table: entry.table, id: entry.id, local: false, op: "delete", fields };
  }
  const names = new Set([...Object.keys(doc.values), ...doc.masked, ...entry.maskedFields]);
  for (const name of [...names].sort()) {
    if (name === "id" || name === "tenantId") continue;
    const masked = doc.masked.includes(name) || entry.maskedFields.includes(name);
    fields.push(maskedOr(entry, name, () => displayUnknown(doc.values[name]), () => "", true, masked));
  }
  return { table: entry.table, id: entry.id, local: false, op: "delete", fields };
}

function buildOp(state: PendingState, entry: PendingEntry): { ok: true; op: WriteOp } | WriteBatchFailure {
  if (entry.op === "patch") return buildPatch(entry);
  if (entry.op === "insert") return buildInsert(entry);
  if (entry.op === "delete") return { ok: true, op: buildDelete(entry) };
  return buildReplace(state, entry);
}

function buildPatch(entry: PatchEntry): { ok: true; op: WriteOp } | WriteBatchFailure {
  const set: Record<string, unknown> = {};
  const names = Object.keys(entry.set);
  for (const name of names) {
    const value = entry.set[name];
    if (!value) continue;
    const wired = wireScalar(value);
    if (!wired.ok) return { ...wired, table: entry.table, id: entry.id, field: name };
    Object.defineProperty(set, name, { value: wired.value, enumerable: true, writable: true, configurable: true });
  }
  if (Object.keys(set).length === 0 && entry.unset.length === 0) {
    return { ok: false, code: "empty_change", messageKey: "error.invalid_request", table: entry.table, id: entry.id };
  }
  const op: WritePatch = { op: "patch", id: entry.id, expectedVersion: entry.expectedVersion };
  if (Object.keys(set).length > 0) op.set = set;
  if (entry.unset.length > 0) op.unset = [...entry.unset];
  return { ok: true, op };
}

function buildInsert(entry: InsertEntry): { ok: true; op: WriteOp } | WriteBatchFailure {
  if (entry.tenantId.length === 0) {
    return { ok: false, code: "invalid_tenant", messageKey: "write.tenantInvalid", table: entry.table, id: entry.id, field: "tenantId" };
  }
  const document: Record<string, unknown> = {};
  Object.defineProperty(document, "tenantId", { value: entry.tenantId, enumerable: true, writable: true, configurable: true });
  for (const name of Object.keys(entry.fields)) {
    if (name === "id" || name === "tenantId") {
      return { ok: false, code: "empty_change", messageKey: "write.immutable", table: entry.table, id: entry.id, field: name };
    }
    const value = entry.fields[name];
    if (!value) continue;
    const wired = wireScalar(value);
    if (!wired.ok) return { ...wired, table: entry.table, id: entry.id, field: name };
    Object.defineProperty(document, name, { value: wired.value, enumerable: true, writable: true, configurable: true });
  }
  return { ok: true, op: { op: "insert", document } };
}

function buildDelete(entry: DeleteEntry): WriteOp {
  const op: WriteDelete = { op: "delete", id: entry.id };
  if (entry.expectedVersion !== undefined && entry.expectedVersion >= 1) op.expectedVersion = entry.expectedVersion;
  return op;
}

function buildReplace(state: PendingState, entry: ReplaceEntry): { ok: true; op: WriteOp } | WriteBatchFailure {
  const text = stableJson(entry.document);
  if (jsonTextHasUnsafeInteger(text)) {
    return { ok: false, code: "invalid_number", messageKey: "write.int64Invalid", table: entry.table, id: entry.id };
  }
  if (state.hydrated[entry.key]?.vectors.length) {
    return { ok: false, code: "vector_replace", messageKey: "write.vectorReplace", table: entry.table, id: entry.id };
  }
  const document: Record<string, unknown> = {};
  for (const name of Object.keys(entry.document)) {
    if (name === "id" || name === "tenantId") {
      return { ok: false, code: "empty_change", messageKey: "write.immutable", table: entry.table, id: entry.id, field: name };
    }
    Object.defineProperty(document, name, {
      value: entry.document[name],
      enumerable: true,
      writable: true,
      configurable: true,
    });
  }
  return { ok: true, op: { op: "replace", id: entry.id, expectedVersion: entry.expectedVersion, document } };
}

function wireScalar(value: EditScalar): { ok: true; value: unknown } | WriteBatchFailure {
  if (value.t === "string") return { ok: true, value: value.v };
  if (value.t === "boolean") return { ok: true, value: value.v };
  if (value.t === "null") return { ok: true, value: null };
  if (value.t === "decimal") {
    const wired = wireNumber(value.v, value.kind);
    if (wired === null) return { ok: false, code: "invalid_number", messageKey: value.kind === "int64" ? "write.int64Invalid" : "write.numberInvalid" };
    return { ok: true, value: wired };
  }
  try {
    if (jsonTextHasUnsafeInteger(value.text)) return { ok: false, code: "invalid_number", messageKey: "write.int64Invalid" };
    return { ok: true, value: JSON.parse(value.text) as unknown };
  } catch {
    return { ok: false, code: "invalid_json", messageKey: "write.jsonInvalid" };
  }
}

function isMasked(entry: PendingEntry, field: string): boolean {
  return entry.maskedFields.includes(field);
}

/** Masked fields never read the stored or typed value into the diff. */
function maskedOr(
  entry: PendingEntry,
  field: string,
  before: () => string,
  after: () => string,
  unset: boolean,
  alsoMasked = false,
): FieldDiff {
  if (isMasked(entry, field) || alsoMasked) {
    return { field, before: SECRET_MASK, after: SECRET_MASK, masked: true, unset };
  }
  return { field, before: before(), after: after(), masked: false, unset };
}

function displayScalar(value: EditScalar): string {
  if (value.t === "string") return value.v;
  if (value.t === "boolean") return value.v ? "true" : "false";
  if (value.t === "null") return "null";
  if (value.t === "decimal") return value.v;
  return value.text;
}

function displayUnknown(value: unknown): string {
  if (value === undefined) return "";
  if (value === null) return "null";
  if (typeof value === "string") return value;
  if (typeof value === "boolean") return value ? "true" : "false";
  if (typeof value === "number") return String(value);
  return stableJson(value);
}
