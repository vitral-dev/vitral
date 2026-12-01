/**
 * Pending changes for one data-browser session (the tray).
 *
 * Pure: no `fetch`, no `localStorage`, no clock. ⌘Z / redo / discard rewind
 * the tray only. Compensating undo after Apply lives in `undo.ts`.
 *
 * An edit of an existing row is refused until `hydrate` stored a
 * `GET …/rows/{id}` document whose `version` is ≥ 1. The page cell can be
 * truncated or NULL when the stored type does not match the column; editing
 * that cell from the grid would overwrite a value the user has not seen.
 *
 * `id` and `tenantId` are immutable. Vector fields are not editable, and
 * Edit as JSON is refused when the table has a vector index. Undeclared
 * tables accept delete only. Protected, hidden, read-only, and redacted
 * tables accept nothing. Those flags come from `deriveCapabilities`.
 *
 * Numbers stay decimal strings on the tray (`EditScalar` `decimal`).
 * `wireNumber` turns them into JSON numbers at batch time. See that function
 * for the engine's `number` / `int64` rules.
 *
 * A masked field can be replaced without the previous value. A field is
 * masked when its name is a secret or an email, when the caller lists it,
 * or when its value contains a `•` or a secret or email key at any depth
 * (the shape `maskJson` writes). Hydration drops that value unless the
 * caller lists the field in `revealed`. Edit as JSON, duplicate, undo, and
 * the no-op check then follow the masked-field rules. The diff never prints it.
 *
 * Whether a stored value is numeric comes only from `decimals`. A catalog
 * kind on a string, or a decimal string left in `values`, is not a number.
 */

import type { TableCapabilities } from "./capabilities";
import type { VKind } from "./contract";
import { utf8Bytes } from "./contract";
import { canonicalNumeric, splitNumericLiteral, type NumericParts } from "./filters";
import { isEmailColumn, isSecretColumn } from "./mask";

/** Engine `V::Int64` cap. Same bound as `Number.MAX_SAFE_INTEGER`. Not full i64. */
export const INT64_ABS_MAX = 9_007_199_254_740_991;

const INT64_ABS_MAX_BI = BigInt(INT64_ABS_MAX);

/** Field name limit in the write route (`MAX_FIELD_NAME_BYTES`). */
const MAX_FIELD_NAME_BYTES = 63;

/** Tray history. Older steps fall off. This is not the applied-write undo. */
const HISTORY_LIMIT = 100;

/**
 * A delete selection larger than this does not keep hydrated documents on the
 * entry. Session undo of deletes is disabled either way (`undo.ts`): the
 * engine assigns insert ids and rejects a client `id`.
 */
export const DELETE_BEFORE_LIMIT = 25;

const TENANT_ID = /^[A-Za-z0-9_.-]{1,64}$/;

const VECTOR_NAME = /vector|embedding/i;

export type DecimalKind = "number" | "int64";

export type LiteralValue = string | number | boolean | null;

export interface WriteColumn {
  name: string;
  kind: VKind;
  optional: boolean;
  system?: boolean;
  /** Set when the caller knows this column is a vector. The catalog does not say so yet. */
  vector?: boolean;
  /** Catalog columns do not carry literal members yet. Pass them when known. */
  literals?: readonly LiteralValue[];
}

export interface RowCtx {
  capabilities: TableCapabilities;
  /**
   * Registry vector index. The catalog does not expose it yet.
   * Replace is refused when this is true.
   */
  hasVectorIndex?: boolean;
  /** When true, a field that is not in `columns` is refused. Default true. */
  strict?: boolean;
  columns: readonly WriteColumn[];
}

/**
 * One scalar on the tray. Numbers are decimal text, never a JS number,
 * so an int64 is not rounded while the user is still editing.
 */
export type EditScalar =
  | { t: "string"; v: string }
  | { t: "boolean"; v: boolean }
  | { t: "decimal"; v: string; kind: DecimalKind }
  | { t: "json"; text: string }
  | { t: "null" };

export interface HydratedDocument {
  table: string;
  id: string;
  version: number;
  /**
   * User fields. Numbers are decimal strings (also listed in `decimals`).
   * Unrevealed masked fields are omitted, so a secret from `GET` is not kept.
   */
  values: Readonly<Record<string, unknown>>;
  decimals: Readonly<Record<string, string>>;
  decimalKinds: Readonly<Record<string, DecimalKind>>;
  masked: readonly string[];
  /** Masked fields whose real value was kept because the user revealed them. */
  revealed: readonly string[];
  /** The grid cell did not match the declared type. The real value is in `values`. */
  typeMismatch: readonly string[];
  vectors: readonly string[];
}

export interface HydrateInput {
  table: string;
  id: string;
  version: number | undefined;
  values: Readonly<Record<string, unknown>>;
  masked?: readonly string[];
  revealed?: readonly string[];
  typeMismatch?: readonly string[];
  vectors?: readonly string[];
  decimalKinds?: Readonly<Record<string, DecimalKind>>;
}

export interface PendingRefusal {
  code: string;
  messageKey: string;
  field?: string;
}

interface EntryBase {
  key: string;
  seq: number;
  table: string;
  id: string;
  /** Fields whose diff must stay `••••`, including a value the user just typed. */
  maskedFields: readonly string[];
}

export interface PatchEntry extends EntryBase {
  op: "patch";
  expectedVersion: number;
  set: Readonly<Record<string, EditScalar>>;
  unset: readonly string[];
}

export interface ReplaceEntry extends EntryBase {
  op: "replace";
  expectedVersion: number;
  /** Parsed object without `id` or `tenantId`. */
  document: Readonly<Record<string, unknown>>;
}

export interface InsertEntry extends EntryBase {
  op: "insert";
  tenantId: string;
  fields: Readonly<Record<string, EditScalar>>;
  duplicatedFrom?: string;
}

export interface DeleteEntry extends EntryBase {
  op: "delete";
  expectedVersion?: number;
  /**
   * Hydrated document, only when the selection was at most `DELETE_BEFORE_LIMIT`.
   * Not written to disk. Delete undo cannot send it: insert rejects `id`.
   */
  before?: HydratedDocument;
}

export type PendingEntry = PatchEntry | ReplaceEntry | InsertEntry | DeleteEntry;

interface PendingSnapshot {
  entries: readonly PendingEntry[];
  nextSeq: number;
}

export interface PendingState {
  entries: readonly PendingEntry[];
  hydrated: Readonly<Record<string, HydratedDocument>>;
  nextSeq: number;
  undo: readonly PendingSnapshot[];
  redo: readonly PendingSnapshot[];
}

export interface PendingResult {
  state: PendingState;
  /** True when the tray changed. Hydration and refusals are false. */
  changed: boolean;
  refusal?: PendingRefusal;
}

export type PendingAction =
  | { type: "hydrate"; input: HydrateInput }
  | { type: "setField"; ctx: RowCtx; id: string; field: string; value: EditScalar }
  | { type: "unsetField"; ctx: RowCtx; id: string; field: string }
  | { type: "replaceDocument"; ctx: RowCtx; id: string; text: string }
  /**
   * `clientId` is the tray key only. The write body does not send it as `id`.
   * It must not collide with a server id that is already in this table's tray.
   */
  | { type: "insert"; ctx: RowCtx; clientId: string; tenantId: string; fields?: Readonly<Record<string, EditScalar>> }
  | { type: "duplicate"; ctx: RowCtx; sourceId: string; clientId: string; tenantId: string }
  | { type: "delete"; ctx: RowCtx; ids: readonly string[] }
  | { type: "undo" }
  | { type: "redo" }
  | { type: "discard" }
  | { type: "discardOne"; table: string; id: string }
  | { type: "reapply"; table: string; id: string; expectedVersion: number };

export function emptyPending(): PendingState {
  return { entries: [], hydrated: {}, nextSeq: 1, undo: [], redo: [] };
}

/** Stable key for a server id. Inserts use `insertKey`. */
export function pendingKey(table: string, id: string): string {
  return `${table.length}:${table}\u0000${id}`;
}

export function isVectorValue(name: string, value: unknown): boolean {
  if (!VECTOR_NAME.test(name) || !Array.isArray(value) || value.length === 0) return false;
  return value.every((item) => typeof item === "number" && Number.isFinite(item));
}

/**
 * Decimal text → JSON number for a write body.
 *
 * The editor keeps a decimal string. The engine does not accept that string
 * in a document:
 *
 * - `number` (`V::Number`) must be a JSON number. A string is `expected number`.
 * - `int64` (`V::Int64`) must be a JSON number whose absolute value is at most
 *   9_007_199_254_740_991 (2^53−1), with no fraction. A string is
 *   `expected int64`. The validator does not accept the rest of the i64 range,
 *   because those integers are not exact in JSON. This function refuses them
 *   instead of rounding.
 *
 * A `number` is sent only when `Number(text)` is finite and the canonical
 * decimal of that text equals the canonical decimal of the JSON number.
 * `1.50` and `1e2` become `1.5` and `100`. `9007199254740993` is refused.
 */
export function wireNumber(text: string, kind: DecimalKind): number | null {
  const parts = splitNumericLiteral(text);
  if (!parts) return null;
  if (kind === "int64") {
    if (parts.fraction !== undefined || parts.exponent !== undefined) return null;
    if (!/^-?(?:0|[1-9]\d*)$/.test(text)) return null;
    const digits = parts.sign === "-" ? text.slice(1) : text;
    if (BigInt(digits) > INT64_ABS_MAX_BI) return null;
    const value = Number(text);
    return Object.is(value, -0) ? 0 : value;
  }
  const value = Number(text);
  const canon = canonicalNumeric(value);
  const left = canonicalDecimal(text);
  if (canon === null || left === null) return null;
  if (left !== canonicalDecimal(canon)) return null;
  return value;
}

/** Canonical decimal, or `null` when the literal is not one this helper will expand. */
export function canonicalDecimal(text: string): string | null {
  const parts = splitNumericLiteral(text);
  if (!parts) return null;
  const exp = readExponent(parts);
  if (exp === null) return null;
  let digits = parts.digits + (parts.fraction ?? "");
  let scale = (parts.fraction?.length ?? 0) - exp;
  if (scale < 0) {
    if (-scale > 400 || digits.length - scale > 400) return null;
    digits += "0".repeat(-scale);
    scale = 0;
  }
  if (scale > digits.length) {
    if (scale > 400) return null;
    digits = "0".repeat(scale - digits.length) + digits;
  }
  const intRaw = digits.slice(0, digits.length - scale);
  const intPart = intRaw.replace(/^0+/, "") || "0";
  const fracPart = digits.slice(digits.length - scale).replace(/0+$/, "");
  const body = fracPart.length > 0 ? `${intPart}.${fracPart}` : intPart;
  if (parts.sign === "-" && body !== "0") return `-${body}`;
  return body;
}

export function hydrateDocument(input: HydrateInput): { ok: true; document: HydratedDocument } | { ok: false; refusal: PendingRefusal } {
  const version = input.version;
  if (typeof version !== "number" || !Number.isSafeInteger(version) || version < 1) {
    return { ok: false, refusal: refusal("missing_version", "write.hydrateFirst") };
  }
  const masked = new Set(input.masked ?? []);
  for (const key of Object.keys(input.values)) {
    if (isSecretColumn(key) || isEmailColumn(key) || valueContainsMask(input.values[key])) masked.add(key);
  }
  const revealed = new Set((input.revealed ?? []).filter((key) => masked.has(key)));
  const values: Record<string, unknown> = {};
  const decimals: Record<string, string> = {};
  const decimalKinds: Record<string, DecimalKind> = { ...input.decimalKinds };
  for (const key of Object.keys(input.values)) {
    const raw = input.values[key];
    if (masked.has(key) && !revealed.has(key)) continue;
    if (typeof raw === "number") {
      const text = canonicalNumeric(raw);
      if (text === null) continue;
      const kind = decimalKinds[key] ?? "number";
      decimalKinds[key] = kind;
      decimals[key] = text;
      values[key] = text;
      continue;
    }
    const cloned = jsonClone(raw);
    if (cloned !== undefined) values[key] = cloned;
  }
  const vectors = new Set(input.vectors ?? []);
  for (const [key, raw] of Object.entries(input.values)) {
    if (isVectorValue(key, raw)) vectors.add(key);
  }
  return {
    ok: true,
    document: {
      table: input.table,
      id: input.id,
      version,
      values,
      decimals,
      decimalKinds,
      masked: [...masked],
      revealed: [...revealed],
      typeMismatch: [...(input.typeMismatch ?? [])],
      vectors: [...vectors],
    },
  };
}

export function reducePending(state: PendingState, action: PendingAction): PendingResult {
  switch (action.type) {
    case "hydrate":
      return applyHydrate(state, action.input);
    case "setField":
      return applySet(state, action);
    case "unsetField":
      return applyUnset(state, action);
    case "replaceDocument":
      return applyReplace(state, action);
    case "insert":
      return applyInsert(state, action);
    case "duplicate":
      return applyDuplicate(state, action);
    case "delete":
      return applyDelete(state, action);
    case "undo":
      return applyUndo(state);
    case "redo":
      return applyRedo(state);
    case "discard":
      return state.entries.length === 0 ? unchanged(state) : commit(state, [], state.nextSeq);
    case "discardOne":
      return applyDiscardOne(state, action.table, action.id);
    case "reapply":
      return applyReapply(state, action.table, action.id, action.expectedVersion);
    default: {
      const unreachable: never = action;
      return unchanged(state, refusal("not_allowed", "error.invalid_request", String(unreachable)));
    }
  }
}

/** Tray rows in the order the user made them. One row per document. */
export function pendingChanges(state: PendingState): { op: PendingEntry["op"]; table: string; id: string }[] {
  return [...state.entries]
    .sort((left, right) => left.seq - right.seq)
    .map((entry) => ({ op: entry.op, table: entry.table, id: entry.id }));
}

export function jsonTextHasUnsafeInteger(text: string): boolean {
  let i = 0;
  while (i < text.length) {
    const ch = text[i] ?? "";
    if (ch === '"') {
      i += 1;
      while (i < text.length) {
        if (text[i] === "\\") {
          i += 2;
          continue;
        }
        if (text[i] === '"') {
          i += 1;
          break;
        }
        i += 1;
      }
      continue;
    }
    if (ch === "-" || isDigit(ch)) {
      const start = i;
      if (text[i] === "-") i += 1;
      while (i < text.length && isDigit(text[i] ?? "")) i += 1;
      const integer = text.slice(start, i);
      const next = text[i] ?? "";
      if (next === "." || next === "e" || next === "E") {
        if (next === ".") {
          i += 1;
          while (i < text.length && isDigit(text[i] ?? "")) i += 1;
        }
        if (text[i] === "e" || text[i] === "E") {
          i += 1;
          if (text[i] === "+" || text[i] === "-") i += 1;
          while (i < text.length && isDigit(text[i] ?? "")) i += 1;
        }
        continue;
      }
      if (!/^-?(?:0|[1-9]\d*)$/.test(integer)) return true;
      const digits = integer.startsWith("-") ? integer.slice(1) : integer;
      if (BigInt(digits) > INT64_ABS_MAX_BI) return true;
      continue;
    }
    i += 1;
  }
  return false;
}

function applyHydrate(state: PendingState, input: HydrateInput): PendingResult {
  const hydrated = hydrateDocument(input);
  if (!hydrated.ok) return unchanged(state, hydrated.refusal);
  const key = pendingKey(input.table, input.id);
  return {
    state: { ...state, hydrated: { ...state.hydrated, [key]: hydrated.document } },
    changed: false,
  };
}

function applySet(state: PendingState, action: Extract<PendingAction, { type: "setField" }>): PendingResult {
  const column = columnOf(action.ctx, action.field);
  const immutable = immutableRefusal(action.field);
  if (immutable) return unchanged(state, immutable);
  if (!column) {
    if (action.ctx.strict !== false) return unchanged(state, refusal("unknown_field", "write.unknownField", action.field));
  }
  if (column?.system) return unchanged(state, refusal("system", "write.system", action.field));
  if (column?.vector || isVectorField(action.ctx, state, action.id, action.field)) {
    return unchanged(state, refusal("vector", "write.vector", action.field));
  }
  const insert = find(state, action.ctx.capabilities.name, action.id);
  if (insert?.op === "insert") {
    const blockedInsert = policyRefusal(action.ctx.capabilities, "insert");
    if (blockedInsert) return unchanged(state, blockedInsert);
    const badName = fieldNameRefusal(action.field);
    if (badName) return unchanged(state, badName);
    const coerced = coerceScalar(column, action.value);
    if (!coerced.ok) return unchanged(state, coerced.refusal);
    const fields = { ...insert.fields };
    if (scalarEqual(fields[action.field], coerced.value)) return unchanged(state);
    fields[action.field] = coerced.value;
    const next = replaceEntry(state, { ...insert, fields, maskedFields: maskList(insert.maskedFields, action.field, column) });
    return commit(state, next, state.nextSeq);
  }
  const blocked = policyRefusal(action.ctx.capabilities, "edit");
  if (blocked) return unchanged(state, blocked);
  if (insert?.op === "delete") return unchanged(state, refusal("pending_delete", "write.pendingDelete"));
  if (insert?.op === "replace") return unchanged(state, refusal("pending_replace", "write.pendingReplace"));
  const doc = hydratedOf(state, action.ctx.capabilities.name, action.id);
  if (!doc) return unchanged(state, refusal("needs_hydration", "write.hydrateFirst"));
  const badName = fieldNameRefusal(action.field);
  if (badName) return unchanged(state, badName);
  const coerced = coerceScalar(column, action.value);
  if (!coerced.ok) return unchanged(state, coerced.refusal);
  const patch = insert?.op === "patch" ? insert : undefined;
  if (patch && scalarEqual(patch.set[action.field], coerced.value)) return unchanged(state);
  if (!patch?.set[action.field] && !(patch?.unset.includes(action.field)) && sameAsBefore(doc, action.field, coerced.value)) {
    return unchanged(state);
  }
  const set = { ...(patch?.set ?? {}) };
  const unset = (patch?.unset ?? []).filter((name) => name !== action.field);
  if (sameAsBefore(doc, action.field, coerced.value)) delete set[action.field];
  else set[action.field] = coerced.value;
  return writePatch(state, action.ctx, action.id, doc, set, unset, patch);
}

function applyUnset(state: PendingState, action: Extract<PendingAction, { type: "unsetField" }>): PendingResult {
  const immutable = immutableRefusal(action.field);
  if (immutable) return unchanged(state, immutable);
  const column = columnOf(action.ctx, action.field);
  if (!column) {
    if (action.ctx.strict !== false) return unchanged(state, refusal("unknown_field", "write.unknownField", action.field));
  }
  if (column?.system) return unchanged(state, refusal("system", "write.system", action.field));
  if (column?.vector || isVectorField(action.ctx, state, action.id, action.field)) {
    return unchanged(state, refusal("vector", "write.vector", action.field));
  }
  const current = find(state, action.ctx.capabilities.name, action.id);
  if (current?.op === "insert") {
    const blockedInsert = policyRefusal(action.ctx.capabilities, "insert");
    if (blockedInsert) return unchanged(state, blockedInsert);
    if (!current.fields[action.field]) return unchanged(state);
    const fields = { ...current.fields };
    delete fields[action.field];
    return commit(state, replaceEntry(state, { ...current, fields }), state.nextSeq);
  }
  const blocked = policyRefusal(action.ctx.capabilities, "edit");
  if (blocked) return unchanged(state, blocked);
  if (current?.op === "delete") return unchanged(state, refusal("pending_delete", "write.pendingDelete"));
  if (current?.op === "replace") return unchanged(state, refusal("pending_replace", "write.pendingReplace"));
  if (column && !column.optional) return unchanged(state, refusal("required", "write.required", action.field));
  const doc = hydratedOf(state, action.ctx.capabilities.name, action.id);
  if (!doc) return unchanged(state, refusal("needs_hydration", "write.hydrateFirst"));
  const badName = fieldNameRefusal(action.field);
  if (badName) return unchanged(state, badName);
  const patch = current?.op === "patch" ? current : undefined;
  const hadSet = patch?.set[action.field] !== undefined;
  const baselineHas = Object.prototype.hasOwnProperty.call(doc.values, action.field) || doc.masked.includes(action.field);
  if (!baselineHas) {
    if (!hadSet) return unchanged(state);
    const set = { ...patch.set };
    delete set[action.field];
    return writePatch(state, action.ctx, action.id, doc, set, patch.unset, patch);
  }
  if (patch?.unset.includes(action.field) && !hadSet) return unchanged(state);
  const set = { ...(patch?.set ?? {}) };
  delete set[action.field];
  const unset = [...(patch?.unset ?? []).filter((name) => name !== action.field), action.field];
  return writePatch(state, action.ctx, action.id, doc, set, unset, patch);
}

function applyReplace(state: PendingState, action: Extract<PendingAction, { type: "replaceDocument" }>): PendingResult {
  const blocked = policyRefusal(action.ctx.capabilities, "edit");
  if (blocked) return unchanged(state, blocked);
  if (action.ctx.hasVectorIndex) return unchanged(state, refusal("vector_replace", "write.vectorReplace"));
  const current = find(state, action.ctx.capabilities.name, action.id);
  if (current?.op === "delete") return unchanged(state, refusal("pending_delete", "write.pendingDelete"));
  const doc = hydratedOf(state, action.ctx.capabilities.name, action.id);
  if (!doc) return unchanged(state, refusal("needs_hydration", "write.hydrateFirst"));
  if (doc.vectors.length > 0 || action.ctx.columns.some((column) => column.vector)) {
    return unchanged(state, refusal("vector_replace", "write.vectorReplace"));
  }
  if (replaceBlocked(doc)) return unchanged(state, refusal("reveal_required", "write.revealJson"));
  let parsed: unknown;
  try {
    parsed = JSON.parse(action.text);
  } catch {
    return unchanged(state, refusal("invalid_json", "write.jsonInvalid"));
  }
  if (!isPlain(parsed)) return unchanged(state, refusal("invalid_json", "write.jsonInvalid"));
  if (jsonTextHasUnsafeInteger(action.text)) return unchanged(state, refusal("unsafe_integer", "write.int64Invalid"));
  if (Object.prototype.hasOwnProperty.call(parsed, "id")) return unchanged(state, refusal("immutable", "write.immutable", "id"));
  if (Object.prototype.hasOwnProperty.call(parsed, "tenantId")) return unchanged(state, refusal("immutable", "write.immutable", "tenantId"));
  for (const key of Object.keys(parsed)) {
    const badName = fieldNameRefusal(key);
    if (badName) return unchanged(state, badName);
    if (isVectorField(action.ctx, state, action.id, key)) return unchanged(state, refusal("vector", "write.vector", key));
  }
  const document = ownRecord(parsed);
  if (sameDocument(doc, document)) {
    if (!current) return unchanged(state);
    return commit(
      state,
      state.entries.filter((entry) => entry.key !== current.key),
      state.nextSeq,
    );
  }
  const entry: ReplaceEntry = {
    key: pendingKey(action.ctx.capabilities.name, action.id),
    seq: current?.seq ?? state.nextSeq,
    table: action.ctx.capabilities.name,
    id: action.id,
    op: "replace",
    expectedVersion: current?.op === "patch" || current?.op === "replace" ? current.expectedVersion : doc.version,
    document,
    maskedFields: doc.masked,
  };
  const nextSeq = current ? state.nextSeq : state.nextSeq + 1;
  return commit(state, replaceEntry(state, entry), nextSeq);
}

function applyInsert(state: PendingState, action: Extract<PendingAction, { type: "insert" }>): PendingResult {
  const blocked = policyRefusal(action.ctx.capabilities, "insert");
  if (blocked) return unchanged(state, blocked);
  if (!TENANT_ID.test(action.tenantId)) return unchanged(state, refusal("invalid_tenant", "write.tenantInvalid", "tenantId"));
  if (action.clientId.length === 0 || hasControl(action.clientId)) {
    return unchanged(state, refusal("invalid_field", "error.invalid_request", "id"));
  }
  if (find(state, action.ctx.capabilities.name, action.clientId)) {
    return unchanged(state, refusal("already_pending", "write.pendingReplace"));
  }
  const fields: Record<string, EditScalar> = {};
  let maskedFields: string[] = [];
  for (const [name, value] of Object.entries(action.fields ?? {})) {
    const immutable = immutableRefusal(name);
    if (immutable) return unchanged(state, immutable);
    const column = columnOf(action.ctx, name);
    if (!column && action.ctx.strict !== false) return unchanged(state, refusal("unknown_field", "write.unknownField", name));
    if (column?.system) return unchanged(state, refusal("system", "write.system", name));
    if (column?.vector) return unchanged(state, refusal("vector", "write.vector", name));
    const badName = fieldNameRefusal(name);
    if (badName) return unchanged(state, badName);
    const coerced = coerceScalar(column, value);
    if (!coerced.ok) return unchanged(state, coerced.refusal);
    fields[name] = coerced.value;
    maskedFields = maskList(maskedFields, name, column);
  }
  const tableCount = countOps(state.entries, action.ctx.capabilities.name) + 1;
  if (tableCount > 500) return unchanged(state, refusal("too_many", "write.tooMany"));
  const entry: InsertEntry = {
    key: pendingKey(action.ctx.capabilities.name, action.clientId),
    seq: state.nextSeq,
    table: action.ctx.capabilities.name,
    id: action.clientId,
    op: "insert",
    tenantId: action.tenantId,
    fields,
    maskedFields,
  };
  return commit(state, [...state.entries, entry], state.nextSeq + 1);
}

function applyDuplicate(state: PendingState, action: Extract<PendingAction, { type: "duplicate" }>): PendingResult {
  const blocked = policyRefusal(action.ctx.capabilities, "insert");
  if (blocked) return unchanged(state, blocked);
  if (!TENANT_ID.test(action.tenantId)) return unchanged(state, refusal("invalid_tenant", "write.tenantInvalid", "tenantId"));
  const doc = hydratedOf(state, action.ctx.capabilities.name, action.sourceId);
  if (!doc) return unchanged(state, refusal("needs_hydration", "write.hydrateFirst"));
  const fields: Record<string, EditScalar> = {};
  let maskedFields: string[] = [];
  for (const [name, raw] of Object.entries(doc.values)) {
    if (name === "id" || name === "tenantId") continue;
    if (doc.vectors.includes(name) || isVectorValue(name, raw)) continue;
    const column = columnOf(action.ctx, name);
    if (column?.vector || column?.system) continue;
    if (!column && action.ctx.strict !== false) continue;
    const scalar = scalarFromHydrated(doc, name, raw, column);
    if (!scalar) continue;
    fields[name] = scalar;
    if (doc.masked.includes(name)) maskedFields = unique(maskedFields, [name]);
    else maskedFields = maskList(maskedFields, name, column);
  }
  const inserted = applyInsert(state, {
    type: "insert",
    ctx: action.ctx,
    clientId: action.clientId,
    tenantId: action.tenantId,
    fields,
  });
  if (!inserted.changed) return inserted;
  const entries = inserted.state.entries.map((entry) => {
    if (entry.op !== "insert" || entry.table !== action.ctx.capabilities.name || entry.id !== action.clientId) return entry;
    return { ...entry, duplicatedFrom: action.sourceId, maskedFields: unique(entry.maskedFields, maskedFields) };
  });
  return { ...inserted, state: { ...inserted.state, entries } };
}

function applyDelete(state: PendingState, action: Extract<PendingAction, { type: "delete" }>): PendingResult {
  const blocked = policyRefusal(action.ctx.capabilities, "delete");
  if (blocked) return unchanged(state, blocked);
  const ids: string[] = [];
  const seen = new Set<string>();
  for (const id of action.ids) {
    if (id.length === 0 || seen.has(id)) continue;
    seen.add(id);
    ids.push(id);
  }
  if (ids.length === 0) return unchanged(state, refusal("empty_selection", "error.invalid_request"));
  if (ids.length > 500) return unchanged(state, refusal("too_many", "write.tooMany"));
  const table = action.ctx.capabilities.name;
  let entries = state.entries.filter((entry) => !(entry.table === table && entry.op === "insert" && ids.includes(entry.id)));
  const serverIds = ids.filter((id) => {
    const existing = state.entries.find((entry) => entry.table === table && entry.id === id);
    return existing?.op !== "insert";
  });
  const kept = entries.filter((entry) => !(entry.table === table && serverIds.includes(entry.id)));
  const keepBefore = ids.length <= DELETE_BEFORE_LIMIT;
  let nextSeq = state.nextSeq;
  const added: DeleteEntry[] = [];
  for (const id of serverIds) {
    const previous = state.entries.find((entry) => entry.table === table && entry.id === id && entry.op !== "insert");
    const doc = hydratedOf(state, table, id);
    const entry: DeleteEntry = {
      key: pendingKey(table, id),
      seq: previous?.seq ?? nextSeq,
      table,
      id,
      op: "delete",
      maskedFields: doc?.masked ?? [],
    };
    if (previous?.seq === undefined) nextSeq += 1;
    if (doc && doc.version >= 1) entry.expectedVersion = doc.version;
    if (keepBefore && doc) entry.before = doc;
    added.push(entry);
  }
  const next = [...kept, ...added];
  if (countOps(next, table) > 500) return unchanged(state, refusal("too_many", "write.tooMany"));
  return commit(state, next, nextSeq);
}

function applyUndo(state: PendingState): PendingResult {
  const previous = state.undo[state.undo.length - 1];
  if (!previous) return unchanged(state, refusal("nothing_to_undo", "write.undo"));
  return {
    state: {
      ...state,
      entries: previous.entries,
      nextSeq: previous.nextSeq,
      undo: state.undo.slice(0, -1),
      redo: [...state.redo, { entries: state.entries, nextSeq: state.nextSeq }],
    },
    changed: true,
  };
}

function applyRedo(state: PendingState): PendingResult {
  const next = state.redo[state.redo.length - 1];
  if (!next) return unchanged(state, refusal("nothing_to_redo", "write.redo"));
  return {
    state: {
      ...state,
      entries: next.entries,
      nextSeq: next.nextSeq,
      redo: state.redo.slice(0, -1),
      undo: [...state.undo, { entries: state.entries, nextSeq: state.nextSeq }],
    },
    changed: true,
  };
}

function applyDiscardOne(state: PendingState, table: string, id: string): PendingResult {
  const current = find(state, table, id);
  if (!current) return unchanged(state);
  return commit(
    state,
    state.entries.filter((entry) => entry.key !== current.key),
    state.nextSeq,
  );
}

function applyReapply(state: PendingState, table: string, id: string, expectedVersion: number): PendingResult {
  if (!Number.isSafeInteger(expectedVersion) || expectedVersion < 1) {
    return unchanged(state, refusal("missing_version", "write.hydrateFirst"));
  }
  const current = find(state, table, id);
  if (!current || current.op === "insert") return unchanged(state, refusal("not_allowed", "error.version_conflict"));
  // The refetch has to store this version first. Bumping expectedVersion
  // against the old hydration would let undo write that stale before
  // over the other writer's row.
  const doc = hydratedOf(state, table, id);
  if (!doc || doc.version !== expectedVersion) {
    return unchanged(state, refusal("needs_hydration", "write.hydrateFirst"));
  }
  if (current.expectedVersion === expectedVersion) return unchanged(state);
  const entry = { ...current, expectedVersion };
  return commit(state, replaceEntry(state, entry), state.nextSeq);
}

function writePatch(
  state: PendingState,
  ctx: RowCtx,
  id: string,
  doc: HydratedDocument,
  set: Record<string, EditScalar>,
  unset: readonly string[],
  patch: PatchEntry | undefined,
): PendingResult {
  const names = Object.keys(set);
  if (names.length === 0 && unset.length === 0) {
    if (!patch) return unchanged(state);
    return commit(
      state,
      state.entries.filter((entry) => entry.key !== patch.key),
      state.nextSeq,
    );
  }
  let maskedFields = patch?.maskedFields ?? doc.masked;
  for (const name of names) maskedFields = maskList(maskedFields, name, columnOf(ctx, name));
  for (const name of unset) maskedFields = maskList(maskedFields, name, columnOf(ctx, name));
  const entry: PatchEntry = {
    key: pendingKey(ctx.capabilities.name, id),
    seq: patch?.seq ?? state.nextSeq,
    table: ctx.capabilities.name,
    id,
    op: "patch",
    expectedVersion: patch?.expectedVersion ?? doc.version,
    set: sortedScalars(set),
    unset: [...unset].sort(),
    maskedFields,
  };
  const nextSeq = patch ? state.nextSeq : state.nextSeq + 1;
  return commit(state, replaceEntry(state, entry), nextSeq);
}

function commit(state: PendingState, entries: readonly PendingEntry[], nextSeq: number): PendingResult {
  if (signature(state.entries) === signature(entries)) return unchanged(state);
  const undo = [...state.undo, { entries: state.entries, nextSeq: state.nextSeq }];
  if (undo.length > HISTORY_LIMIT) undo.shift();
  return {
    state: { ...state, entries, nextSeq, undo, redo: [] },
    changed: true,
  };
}

function unchanged(state: PendingState, refusal?: PendingRefusal): PendingResult {
  return refusal ? { state, changed: false, refusal } : { state, changed: false };
}

function refusal(code: string, messageKey: string, field?: string): PendingRefusal {
  return field === undefined ? { code, messageKey } : { code, messageKey, field };
}

function policyRefusal(caps: TableCapabilities, kind: "edit" | "insert" | "delete"): PendingRefusal | null {
  const allowed = kind === "edit" ? caps.canEdit : kind === "insert" ? caps.canInsert : caps.canDelete;
  if (allowed) return null;
  switch (caps.reason) {
    case "hidden":
      return refusal("hidden", "table.hidden");
    case "read_only":
    case "redacted":
    case "protected":
      return refusal("protected", "table.protectedReason");
    case "undeclared":
      return refusal("undeclared", "table.undeclared");
    case "editing_off":
      return refusal("editing_off", "mode.editingOff");
    case "user_cannot_write":
      return refusal("user_cannot_write", "mode.userCannotWrite");
    case "engine_no_writes":
      return refusal("engine_no_writes", "mode.engineNoWrites");
    default:
      return refusal("not_allowed", "mode.engineNoWrites");
  }
}

function immutableRefusal(field: string): PendingRefusal | null {
  if (field === "id" || field === "tenantId") return refusal("immutable", "write.immutable", field);
  return null;
}

function fieldNameRefusal(name: string): PendingRefusal | null {
  if (name.length === 0 || utf8Bytes(name) > MAX_FIELD_NAME_BYTES || hasControl(name)) {
    return refusal("invalid_field", "error.schema_violation", name);
  }
  return null;
}

function columnOf(ctx: RowCtx, name: string): WriteColumn | undefined {
  return ctx.columns.find((column) => column.name === name);
}

function find(state: PendingState, table: string, id: string): PendingEntry | undefined {
  return state.entries.find((entry) => entry.table === table && entry.id === id);
}

function hydratedOf(state: PendingState, table: string, id: string): HydratedDocument | undefined {
  return state.hydrated[pendingKey(table, id)];
}

function isVectorField(ctx: RowCtx, state: PendingState, id: string, field: string): boolean {
  const column = columnOf(ctx, field);
  if (column?.vector) return true;
  const doc = hydratedOf(state, ctx.capabilities.name, id);
  if (doc?.vectors.includes(field)) return true;
  const raw = doc?.values[field];
  return raw !== undefined && isVectorValue(field, raw);
}

function replaceBlocked(doc: HydratedDocument): boolean {
  if (doc.masked.some((name) => !doc.revealed.includes(name))) return true;
  for (const [key, value] of Object.entries(doc.values)) {
    if (doc.revealed.includes(key)) continue;
    if (valueContainsMask(value)) return true;
  }
  return false;
}

/**
 * True when a value still carries a mask: a `•` at any depth (email preview
 * or `SECRET_MASK`), or a secret or email key at any depth. The console
 * server writes both before the browser sees the row.
 */
function valueContainsMask(value: unknown): boolean {
  if (typeof value === "string") return value.includes("\u2022");
  if (Array.isArray(value)) return value.some((item) => valueContainsMask(item));
  if (!isPlain(value)) return false;
  for (const key of Object.keys(value)) {
    if (isSecretColumn(key) || isEmailColumn(key)) return true;
    if (valueContainsMask(value[key])) return true;
  }
  return false;
}

function coerceScalar(column: WriteColumn | undefined, value: EditScalar): { ok: true; value: EditScalar } | { ok: false; refusal: PendingRefusal } {
  const kind = column?.kind;
  if (value.t === "null") return { ok: true, value: { t: "null" } };
  if (kind === "boolean") {
    if (value.t !== "boolean") return { ok: false, refusal: refusal("invalid_type", "error.schema_violation", column?.name) };
    return { ok: true, value: { t: "boolean", v: value.v } };
  }
  if (kind === "number" || kind === "int64") {
    if (value.t !== "decimal" || value.kind !== kind) {
      return { ok: false, refusal: refusal("invalid_number", kind === "int64" ? "write.int64Invalid" : "write.numberInvalid", column?.name) };
    }
    if (wireNumber(value.v, kind) === null) {
      return { ok: false, refusal: refusal("invalid_number", kind === "int64" ? "write.int64Invalid" : "write.numberInvalid", column?.name) };
    }
    const canon = canonicalDecimal(value.v);
    if (canon === null) {
      return { ok: false, refusal: refusal("invalid_number", kind === "int64" ? "write.int64Invalid" : "write.numberInvalid", column?.name) };
    }
    return { ok: true, value: { t: "decimal", v: canon, kind } };
  }
  if (kind === "array" || kind === "object" || kind === "record" || kind === "any" || kind === "union" || kind === "null") {
    if (column?.literals && column.literals.length > 0 && matchesLiteral(column.literals, value)) {
      return { ok: true, value: copyScalar(value) };
    }
    if (value.t !== "json") return { ok: false, refusal: refusal("invalid_json", "write.jsonInvalid", column?.name) };
    if (!parsesJson(value.text)) return { ok: false, refusal: refusal("invalid_json", "write.jsonInvalid", column?.name) };
    if (jsonTextHasUnsafeInteger(value.text)) return { ok: false, refusal: refusal("unsafe_integer", "write.int64Invalid", column?.name) };
    return { ok: true, value: { t: "json", text: value.text } };
  }
  if (value.t !== "string") return { ok: false, refusal: refusal("invalid_type", "error.schema_violation", column?.name) };
  if (kind === "id" && value.v.length === 0) return { ok: false, refusal: refusal("required", "write.required", column?.name) };
  if (column?.literals && column.literals.length > 0 && !matchesLiteral(column.literals, value)) {
    return { ok: false, refusal: refusal("literal", "error.schema_violation", column.name) };
  }
  return { ok: true, value: { t: "string", v: value.v } };
}

function matchesLiteral(literals: readonly LiteralValue[], value: EditScalar): boolean {
  return literals.some((literal) => {
    if (literal === null) return value.t === "null";
    if (typeof literal === "boolean") return value.t === "boolean" && value.v === literal;
    if (typeof literal === "number") {
      if (value.t === "decimal") return wireNumber(value.v, value.kind) === literal;
      if (value.t === "string") return wireNumber(value.v, "number") === literal;
      return false;
    }
    return value.t === "string" && value.v === literal;
  });
}

function sameAsBefore(doc: HydratedDocument, field: string, value: EditScalar): boolean {
  if (doc.masked.includes(field) && !doc.revealed.includes(field)) return false;
  if (!Object.prototype.hasOwnProperty.call(doc.values, field)) return false;
  return scalarEqualsUnknown(value, doc.values[field], doc.decimals[field]);
}

function scalarEqualsUnknown(value: EditScalar, raw: unknown, decimal: string | undefined): boolean {
  const numeric = decimal !== undefined;
  if (value.t === "null") return raw === null;
  if (value.t === "string") return !numeric && raw === value.v;
  if (value.t === "boolean") return raw === value.v;
  if (value.t === "decimal") return numeric && canonicalDecimal(decimal) === value.v;
  if (value.t === "json") {
    try {
      return stableJson(JSON.parse(value.text)) === stableJson(raw);
    } catch {
      return false;
    }
  }
  return false;
}

function sameDocument(doc: HydratedDocument, document: Readonly<Record<string, unknown>>): boolean {
  const before: Record<string, unknown> = {};
  for (const [key, value] of Object.entries(doc.values)) {
    if (key === "id" || key === "tenantId") continue;
    if (doc.masked.includes(key) && !doc.revealed.includes(key)) continue;
    before[key] = doc.decimals[key] !== undefined ? { n: doc.decimals[key] } : value;
  }
  const after: Record<string, unknown> = {};
  for (const [key, value] of Object.entries(document)) {
    if (typeof value === "number") {
      const text = canonicalNumeric(value);
      after[key] = { n: text ?? String(value) };
    } else {
      after[key] = value;
    }
  }
  return stableJson(before) === stableJson(after);
}

function scalarFromHydrated(doc: HydratedDocument, name: string, raw: unknown, column: WriteColumn | undefined): EditScalar | null {
  if (doc.decimals[name] !== undefined) {
    const kind = column?.kind === "int64" || column?.kind === "number" ? column.kind : (doc.decimalKinds[name] ?? "number");
    return { t: "decimal", v: doc.decimals[name] ?? "", kind };
  }
  if (raw === null) return { t: "null" };
  if (typeof raw === "string") return { t: "string", v: raw };
  if (typeof raw === "boolean") return { t: "boolean", v: raw };
  if (typeof raw === "object") return { t: "json", text: stableJson(raw) };
  return null;
}

function copyScalar(value: EditScalar): EditScalar {
  if (value.t === "string") return { t: "string", v: value.v };
  if (value.t === "boolean") return { t: "boolean", v: value.v };
  if (value.t === "decimal") return { t: "decimal", v: value.v, kind: value.kind };
  if (value.t === "json") return { t: "json", text: value.text };
  return { t: "null" };
}

function scalarEqual(left: EditScalar | undefined, right: EditScalar): boolean {
  if (!left) return false;
  if (left.t !== right.t) return false;
  if (left.t === "string" && right.t === "string") return left.v === right.v;
  if (left.t === "boolean" && right.t === "boolean") return left.v === right.v;
  if (left.t === "decimal" && right.t === "decimal") return left.v === right.v && left.kind === right.kind;
  if (left.t === "json" && right.t === "json") return left.text === right.text;
  return left.t === "null";
}

function sortedScalars(set: Readonly<Record<string, EditScalar>>): Record<string, EditScalar> {
  const out: Record<string, EditScalar> = {};
  for (const key of Object.keys(set).sort()) {
    const value = set[key];
    if (value) out[key] = copyScalar(value);
  }
  return out;
}

function replaceEntry(state: PendingState, entry: PendingEntry): PendingEntry[] {
  const without = state.entries.filter((item) => item.key !== entry.key);
  return [...without, entry];
}

function countOps(entries: readonly PendingEntry[], table: string): number {
  return entries.filter((entry) => entry.table === table).length;
}

function maskList(current: readonly string[], field: string, column: WriteColumn | undefined): string[] {
  if (current.includes(field)) return [...current];
  if (column && (isSecretColumn(field) || isEmailColumn(field) || isSecretColumn(column.name) || isEmailColumn(column.name))) {
    return [...current, field];
  }
  if (isSecretColumn(field) || isEmailColumn(field)) return [...current, field];
  return [...current];
}

function unique(left: readonly string[], right: readonly string[]): string[] {
  return [...new Set([...left, ...right])];
}

function signature(entries: readonly PendingEntry[]): string {
  return JSON.stringify([...entries].sort((left, right) => left.seq - right.seq));
}

function ownRecord(value: Record<string, unknown>): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  for (const key of Object.keys(value)) {
    Object.defineProperty(out, key, { value: value[key], enumerable: true, writable: true, configurable: true });
  }
  return out;
}

function isPlain(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function jsonClone(value: unknown): unknown {
  if (value === undefined) return undefined;
  try {
    return JSON.parse(JSON.stringify(value)) as unknown;
  } catch {
    return undefined;
  }
}

function parsesJson(text: string): boolean {
  try {
    const value: unknown = JSON.parse(text);
    return value !== undefined;
  } catch {
    return false;
  }
}

export function stableJson(value: unknown): string {
  return JSON.stringify(sortJson(value)) ?? "null";
}

function sortJson(value: unknown): unknown {
  if (Array.isArray(value)) return value.map((item) => sortJson(item));
  if (!isPlain(value)) return value;
  const out: Record<string, unknown> = {};
  for (const key of Object.keys(value).sort()) out[key] = sortJson(value[key]);
  return out;
}

function readExponent(parts: NumericParts): number | null {
  if (!parts.exponent) return 0;
  const match = /^[eE]([+-]?\d+)$/.exec(parts.exponent);
  const raw = match?.[1];
  if (raw === undefined) return null;
  const value = Number(raw);
  if (!Number.isSafeInteger(value)) return null;
  return value;
}

function hasControl(text: string): boolean {
  for (const ch of text) {
    const code = ch.codePointAt(0) ?? 0;
    if (code <= 0x1f || (code >= 0x7f && code <= 0x9f)) return true;
  }
  return false;
}

function isDigit(ch: string): boolean {
  return ch >= "0" && ch <= "9";
}
