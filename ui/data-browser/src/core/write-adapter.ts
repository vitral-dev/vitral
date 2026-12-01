/**
 * App boundary for `POST /admin/data/tables/{table}/writes` and
 * `GET /admin/data/audit`. This module does not call `fetch`.
 *
 * `writes` sends `batch` as the JSON body. `undoOf` is an argument beside
 * that body. The route denies unknown fields, and `http_writes` stores
 * `undo_of: None` (`src/databrowse.rs`). The app keeps the audit id next to
 * the request until the engine reads it.
 *
 * `interpretWrite` maps a status and a body:
 *
 * - 2xx `WriteResponse`: the batch landed. `version` is 1 for an insert, the
 *   stored version after a patch or replace, and the removed row's version
 *   for a delete.
 * - 409 `version_conflict`: the whole batch rolled back. The body has
 *   `opIndex` and `currentVersion`, not the current document. The screen
 *   refetches `GET …/rows/{id}`, then reapplies on top (the pending
 *   `expectedVersion` becomes `currentVersion`) or discards that document.
 *   This is not a blind retry.
 * - 409 `already_exists`: nothing landed.
 * - 409 `conflict_retry`: eight serialization retries failed. Nothing
 *   landed. The same batch is safe to send again.
 * - 400 `schema_violation`: `path` is the field. Nothing landed.
 * - 403 `writes_disabled`, `read_only_key`, `protected_table`: pass
 *   `downgrade` to `downgradeCapabilities`.
 * - 500 `commit_pending`: the transaction committed and assigning
 *   `commits.num` failed. The body is `{ error, results, auditId }` (not a
 *   bare `ApiError`). The rows may already be visible. Do not send the same
 *   batch again. Refresh, then compensate or leave it.
 * - 500 `internal`: whether the write landed is unknown. Treat it as maybe
 *   applied. Do not retry blindly.
 *
 * Masked fields in a conflict diff are `••••` on both sides.
 */

import type { CapabilityDowngrade } from "./capabilities";
import {
  parseApiError,
  parseWriteResponse,
  type ApiError,
  type WriteOp,
  type WriteRequest,
  type WriteResponse,
  type WriteResult,
} from "./contract";
import { diffPending, type FieldDiff } from "./diff";
import { isEmailColumn, isSecretColumn, SECRET_MASK } from "./mask";
import { reducePending, stableJson, type PendingResult, type PendingState } from "./pending";

export interface WriteCallOptions {
  /** Audit id of the write this batch undoes. Not a property of `batch`. */
  undoOf?: string;
}

export interface DataBrowserWriteAdapter {
  writes(table: string, batch: WriteRequest, options?: WriteCallOptions): Promise<WriteResponse>;
  audit?(query: AuditQuery): Promise<AuditPage>;
}

export interface AuditQuery {
  table?: string;
  docId?: string;
  /** The engine defaults to 50 and caps at 100. */
  limit?: number;
  cursor?: string;
}

export interface AuditRow {
  id: string;
  at: string;
  keyKind: string;
  keyId?: string;
  keyName?: string;
  actor?: string;
  action: string;
  table: string;
  docId: string;
  tenantId?: string;
  versionBefore?: number;
  versionAfter?: number;
  commit: number;
  /** Field names only. The audit route does not return values. */
  fields: readonly string[];
  undoOf?: string;
}

export interface AuditPage {
  rows: readonly AuditRow[];
  /** `null` when this page is the last one. */
  nextCursor: string | null;
}

export interface DocumentConflict {
  table: string;
  id: string;
  opIndex: number;
  /** Version this batch sent, when the op has one. */
  expectedVersion?: number;
  currentVersion: number;
  /** Review lines for the change that lost. Masked fields stay bullets. */
  yours: readonly FieldDiff[];
  /**
   * The 409 body does not include the row. Refetch `GET …/rows/{id}`
   * before reapply or discard. `write.currentRefetch` is that step's copy.
   */
  current: "refetch";
}

export interface InterpretWriteInput {
  table: string;
  batch: WriteRequest;
  body: unknown;
  /** HTTP status. Omitted when the caller only has a parsed body. */
  status?: number;
  /** Tray at send time, so a conflict can show the user's diff. */
  pending?: PendingState;
}

export type WriteInterpretation =
  | {
      kind: "applied";
      response: WriteResponse;
      maybeApplied: false;
      retry: false;
      messageKey: string;
    }
  | {
      kind: "conflict";
      conflict: DocumentConflict;
      maybeApplied: false;
      retry: false;
      messageKey: string;
      messageVars: { id: string };
    }
  | {
      kind: "field";
      field: string;
      code: string;
      maybeApplied: false;
      retry: false;
      messageKey: string;
    }
  | {
      kind: "downgrade";
      downgrade: CapabilityDowngrade;
      maybeApplied: false;
      retry: false;
      messageKey: string;
      messageVars?: { table: string };
    }
  | {
      kind: "retry";
      code: string;
      maybeApplied: false;
      retry: true;
      messageKey: string;
    }
  | {
      kind: "rejected";
      code: string;
      maybeApplied: false;
      retry: false;
      messageKey: string;
    }
  | {
      kind: "maybe_applied";
      code: "commit_pending" | "internal";
      maybeApplied: true;
      retry: false;
      /** True when the body does not prove the rows landed. */
      unknownOutcome: boolean;
      messageKey: string;
      results?: readonly WriteResult[];
      auditId?: string;
    };

/**
 * After a refetch, bump `expectedVersion` to the conflict's current version.
 * Refused (`needs_hydration`) until the hydrated row's version is that
 * version. Sending the stale before on top of the other writer's row is not
 * Apply on top.
 */
export function reapplyOnTop(state: PendingState, conflict: DocumentConflict): PendingResult {
  return reducePending(state, {
    type: "reapply",
    table: conflict.table,
    id: conflict.id,
    expectedVersion: conflict.currentVersion,
  });
}

/** Drop the losing document from the tray. */
export function discardYours(state: PendingState, conflict: DocumentConflict): PendingResult {
  return reducePending(state, { type: "discardOne", table: conflict.table, id: conflict.id });
}

export function interpretWrite(input: InterpretWriteInput): WriteInterpretation {
  const success = parseWriteResponse(input.body);
  const failure = projectError(input.body);
  if (success && failure === null && isSuccessStatus(input.status)) {
    return { kind: "applied", response: success, maybeApplied: false, retry: false, messageKey: "write.apply" };
  }
  if (failure) return fromError(input, failure);
  if (input.status !== undefined && input.status >= 500) {
    return {
      kind: "maybe_applied",
      code: "internal",
      maybeApplied: true,
      retry: false,
      unknownOutcome: true,
      messageKey: "write.maybeApplied",
    };
  }
  return { kind: "rejected", code: "invalid_request", maybeApplied: false, retry: false, messageKey: "error.invalid_request" };
}

/**
 * Audit page. Rows are field names, ids, and versions. A `values` or
 * `document` key is rejected so a mistaken payload cannot be treated as audit.
 */
export function parseAuditPage(value: unknown): AuditPage | null {
  if (!isRecord(value)) return null;
  const keys = Object.keys(value);
  if (!keys.every((key) => key === "rows" || key === "nextCursor")) return null;
  if (!Array.isArray(value.rows)) return null;
  const rows: AuditRow[] = [];
  for (const item of value.rows) {
    const row = parseAuditRow(item);
    if (!row) return null;
    rows.push(row);
  }
  if ("nextCursor" in value) {
    if (value.nextCursor !== null && typeof value.nextCursor !== "string") return null;
    return { rows, nextCursor: value.nextCursor ?? null };
  }
  return { rows, nextCursor: null };
}

const AUDIT_KEYS = [
  "id",
  "at",
  "keyKind",
  "keyId",
  "keyName",
  "actor",
  "action",
  "table",
  "docId",
  "tenantId",
  "versionBefore",
  "versionAfter",
  "commit",
  "fields",
  "undoOf",
] as const;

function parseAuditRow(value: unknown): AuditRow | null {
  if (!isRecord(value)) return null;
  if (!Object.keys(value).every((key) => (AUDIT_KEYS as readonly string[]).includes(key))) return null;
  if (typeof value.id !== "string" || typeof value.at !== "string") return null;
  if (typeof value.keyKind !== "string" || typeof value.action !== "string") return null;
  if (typeof value.table !== "string" || typeof value.docId !== "string") return null;
  if (typeof value.commit !== "number" || !Number.isSafeInteger(value.commit)) return null;
  if (!Array.isArray(value.fields) || !value.fields.every((field) => typeof field === "string")) return null;
  const row: AuditRow = {
    id: value.id,
    at: value.at,
    keyKind: value.keyKind,
    action: value.action,
    table: value.table,
    docId: value.docId,
    commit: value.commit,
    fields: value.fields,
  };
  if (!optionalString(row, value, "keyId")) return null;
  if (!optionalString(row, value, "keyName")) return null;
  if (!optionalString(row, value, "actor")) return null;
  if (!optionalString(row, value, "tenantId")) return null;
  if (!optionalString(row, value, "undoOf")) return null;
  if (!optionalInt(row, value, "versionBefore")) return null;
  if (!optionalInt(row, value, "versionAfter")) return null;
  return row;
}

function optionalString(row: AuditRow, value: Record<string, unknown>, key: "keyId" | "keyName" | "actor" | "tenantId" | "undoOf"): boolean {
  if (!(key in value)) return true;
  if (typeof value[key] !== "string") return false;
  row[key] = value[key];
  return true;
}

function optionalInt(row: AuditRow, value: Record<string, unknown>, key: "versionBefore" | "versionAfter"): boolean {
  if (!(key in value)) return true;
  if (typeof value[key] !== "number" || !Number.isSafeInteger(value[key])) return false;
  row[key] = value[key];
  return true;
}

function fromError(input: InterpretWriteInput, error: ApiError): WriteInterpretation {
  const code = error.error.code;
  switch (code) {
    case "version_conflict":
      return conflictFrom(input, error);
    case "schema_violation":
    case "immutable_field":
      return {
        kind: "field",
        field: error.error.path ?? "",
        code,
        maybeApplied: false,
        retry: false,
        messageKey: code === "immutable_field" ? "error.immutable_field" : "error.schema_violation",
      };
    case "writes_disabled":
      return {
        kind: "downgrade",
        downgrade: { code: "writes_disabled" },
        maybeApplied: false,
        retry: false,
        messageKey: "write.downgradeWrites",
      };
    case "read_only_key":
      return {
        kind: "downgrade",
        downgrade: { code: "read_only_key" },
        maybeApplied: false,
        retry: false,
        messageKey: "write.downgradeKey",
      };
    case "protected_table":
      return {
        kind: "downgrade",
        downgrade: { code: "protected_table", table: input.table },
        maybeApplied: false,
        retry: false,
        messageKey: "write.downgradeTable",
        messageVars: { table: input.table },
      };
    case "conflict_retry":
      return { kind: "retry", code, maybeApplied: false, retry: true, messageKey: "write.conflictRetry" };
    case "busy":
    case "query_timeout":
      return { kind: "retry", code, maybeApplied: false, retry: true, messageKey: `error.${code}` };
    case "commit_pending": {
      const extra = readCommitPending(input.body);
      return {
        kind: "maybe_applied",
        code: "commit_pending",
        maybeApplied: true,
        retry: false,
        unknownOutcome: extra === null,
        messageKey: "write.maybeApplied",
        results: extra?.results,
        auditId: extra?.auditId,
      };
    }
    case "internal":
      return {
        kind: "maybe_applied",
        code: "internal",
        maybeApplied: true,
        retry: false,
        unknownOutcome: true,
        messageKey: "write.maybeApplied",
      };
    case "already_exists":
      return { kind: "rejected", code, maybeApplied: false, retry: false, messageKey: "write.alreadyExists" };
    default:
      return {
        kind: "rejected",
        code,
        maybeApplied: false,
        retry: false,
        messageKey: `error.${code}`,
      };
  }
}

function conflictFrom(input: InterpretWriteInput, error: ApiError): WriteInterpretation {
  const opIndex = error.error.opIndex;
  const currentVersion = error.error.currentVersion;
  if (opIndex === undefined || currentVersion === undefined) {
    return { kind: "rejected", code: "version_conflict", maybeApplied: false, retry: false, messageKey: "error.version_conflict" };
  }
  const op = input.batch.ops[opIndex];
  const id = op && "id" in op ? op.id : "";
  const expectedVersion = op && "expectedVersion" in op ? op.expectedVersion : undefined;
  const conflict: DocumentConflict = {
    table: input.table,
    id,
    opIndex,
    currentVersion,
    yours: yoursFor(input, id, op),
    current: "refetch",
  };
  if (expectedVersion !== undefined) conflict.expectedVersion = expectedVersion;
  return {
    kind: "conflict",
    conflict,
    maybeApplied: false,
    retry: false,
    messageKey: "write.conflict",
    messageVars: { id },
  };
}

function yoursFor(input: InterpretWriteInput, id: string, op: WriteOp | undefined): FieldDiff[] {
  if (input.pending && id.length > 0) {
    const found = diffPending(input.pending).find((item) => item.table === input.table && item.id === id);
    if (found) return found.fields;
  }
  if (!op) return [];
  if (op.op === "patch") return diffPatchOp(op);
  if (op.op === "replace") return diffReplaceOp(op);
  if (op.op === "delete") return [{ field: "id", before: op.id, after: "", masked: false, unset: true }];
  return [];
}

function diffPatchOp(op: Extract<WriteOp, { op: "patch" }>): FieldDiff[] {
  const fields: FieldDiff[] = [];
  for (const name of Object.keys(op.set ?? {})) {
    const raw = op.set?.[name];
    const masked = fieldIsMasked(name, raw);
    fields.push({
      field: name,
      before: masked ? SECRET_MASK : "",
      after: masked ? SECRET_MASK : displayWire(raw),
      masked,
      unset: false,
    });
  }
  for (const name of op.unset ?? []) {
    const masked = fieldIsMasked(name, undefined);
    fields.push({
      field: name,
      before: masked ? SECRET_MASK : "",
      after: masked ? SECRET_MASK : "",
      masked,
      unset: true,
    });
  }
  return fields;
}

function diffReplaceOp(op: Extract<WriteOp, { op: "replace" }>): FieldDiff[] {
  const fields: FieldDiff[] = [];
  for (const name of Object.keys(op.document).sort()) {
    if (name === "id" || name === "tenantId") continue;
    const raw = op.document[name];
    const masked = fieldIsMasked(name, raw);
    fields.push({
      field: name,
      before: masked ? SECRET_MASK : "",
      after: masked ? SECRET_MASK : displayWire(raw),
      masked,
      unset: false,
    });
  }
  return fields;
}

function fieldIsMasked(name: string, raw: unknown): boolean {
  if (isSecretColumn(name) || isEmailColumn(name)) return true;
  return typeof raw === "string" && raw.includes("\u2022");
}

function displayWire(value: unknown): string {
  if (value === undefined) return "";
  if (value === null) return "null";
  if (typeof value === "string") return value;
  if (typeof value === "boolean") return value ? "true" : "false";
  if (typeof value === "number") return String(value);
  return stableJson(value);
}

function readCommitPending(body: unknown): { results: WriteResult[]; auditId: string } | null {
  if (!isRecord(body) || !Array.isArray(body.results) || typeof body.auditId !== "string") return null;
  const parsed = parseWriteResponse({ results: body.results, commit: 0, auditId: body.auditId });
  if (!parsed) return null;
  return { results: parsed.results, auditId: parsed.auditId };
}

function projectError(body: unknown): ApiError | null {
  if (!isRecord(body) || !("error" in body)) return null;
  return parseApiError({ error: body.error });
}

function isSuccessStatus(status: number | undefined): boolean {
  if (status === undefined) return true;
  return status >= 200 && status < 300;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}
