/**
 * Wire types for `/admin/data/*`.
 *
 * Mirror of `src/databrowse.rs` and `docs/operations/data-browser.md`.
 * These guards reject a shape the server would not deserialize
 * (`deny_unknown_fields`, a missing required field, a wrong JSON type).
 * Two checks are stricter than deserialization: `parseRowsRequest` requires
 * `limit` to be a page size (the engine accepts any `u16`, then
 * `validate_limit` returns `invalid_request`), and `parseColumnInfo` rejects
 * `refTable: null` (the engine treats JSON null as absent). Limits that
 * become an `ErrorCode` live in `filters.ts`.
 *
 * `internal` is a 500 body, not a variant of the Rust `ErrorCode` enum.
 * The cause stays in the engine log.
 */

export const MAX_FILTERS = 10;
export const MAX_VALUE_BYTES = 1024;
export const MAX_IN_LIST = 100;
export const PAGE_SIZES = [50, 100, 250, 500] as const;
export const DEFAULT_PAGE_SIZE = 100;
/** Text and jsonb on a page become `trunc` above this many bytes. */
export const TRUNCATION_BYTES = 10_240;
/** A longer text sort value is 422 `sort_value_too_long`, not `cursor_invalid`. */
export const MAX_SORT_VALUE_BYTES = 8192;
/** Opaque cursor, in bytes of the base64url text. Fits an 8192-byte sort value. */
export const MAX_CURSOR_BYTES = 32 * 1024;
export const EXACT_COUNT_CAP = 100_000;
export const ROW_MAX_BYTES = 4 * 1024 * 1024;
export const MAX_BODY_BYTES = 64 * 1024;
/** Operations in one `POST …/writes` batch. The engine mounts the route. The app sends the body through `DataBrowserWriteAdapter`. */
export const MAX_WRITE_OPS = 500;
/** Write body limit. Read bodies stay at `MAX_BODY_BYTES` (64 KiB). */
export const MAX_WRITE_BODY_BYTES = 1024 * 1024;

export type PageSize = (typeof PAGE_SIZES)[number];

export const SQL_TYPES = ["text", "numeric", "boolean", "jsonb"] as const;
export type SqlType = (typeof SQL_TYPES)[number];

export const V_KINDS = [
  "string",
  "id",
  "number",
  "int64",
  "boolean",
  "literal",
  "union",
  "array",
  "object",
  "record",
  "any",
  "null",
  "system",
] as const;
export type VKind = (typeof V_KINDS)[number];

/**
 * Per-table policy. W2 engines send it. Older engines omit it.
 * `hidden` is not listed. `read_only` and `redacted` are view-only.
 * `normal` leaves protected names and undeclared tables to the app.
 */
export const TABLE_ACCESS = ["hidden", "read_only", "redacted", "normal"] as const;
export type TableAccess = (typeof TABLE_ACCESS)[number];

/** Same order as `enum WriteOpKind` in `src/databrowse_write.rs`. */
export const WRITE_OP_NAMES = ["patch", "insert", "delete", "replace"] as const;
export type WriteOpName = (typeof WRITE_OP_NAMES)[number];

/**
 * Catalog capabilities. `writes` is true only when the engine reports the write switch on.
 * `writeOps` is empty while `writes` is false. `version: true` means `GET` of one row
 * includes `version`. Older engines omit the object. The write core builds batches. The React screen does not call the route (W5).
 */
export interface EngineCapabilities {
  writes?: boolean;
  writeOps?: WriteOpName[];
  version?: boolean;
}

/** Kinds of a console-produced masked cell. Not an engine cell. */
export const MASK_KINDS = ["secret", "email"] as const;
export type MaskKind = (typeof MASK_KINDS)[number];

/** Same order as `enum FilterOp` in `src/databrowse.rs`. */
export const FILTER_OPS = [
  "eq",
  "neq",
  "gt",
  "gte",
  "lt",
  "lte",
  "in",
  "contains",
  "starts_with",
  "is_null",
  "not_null",
  "is_true",
  "is_false",
] as const;
export type FilterOp = (typeof FILTER_OPS)[number];

/**
 * Same order as `enum ErrorCode`. Translate the UI by this code.
 * `message` from the engine is Spanish and is not a stable API.
 */
export const ERROR_CODES = [
  "invalid_request",
  "unknown_table",
  "unknown_column",
  "operator_not_allowed",
  "too_many_filters",
  "value_too_long",
  "sort_value_too_long",
  "cursor_invalid",
  "cursor_mismatch",
  "query_timeout",
  "busy",
  "row_not_found",
  "row_too_large",
  "not_enabled",
  "unauthorized",
  "forbidden",
  "schema_violation",
  "immutable_field",
  "too_many_ops",
  "read_only_key",
  "writes_disabled",
  "protected_table",
  "version_conflict",
  "already_exists",
  "conflict_retry",
  "commit_pending",
] as const;
export type ErrorCode = (typeof ERROR_CODES)[number];

/** 500 body. Not a variant of the Rust enum. */
export const INTERNAL_CODE = "internal" as const;
export type ApiCode = ErrorCode | typeof INTERNAL_CODE;

/**
 * Status for each `ErrorCode`, matching `ErrorCode::http_status`.
 * `internal` is 500 and is not in this table.
 */
export const HTTP_STATUS: { [K in ErrorCode]: number } = {
  invalid_request: 400,
  unknown_table: 404,
  unknown_column: 400,
  operator_not_allowed: 400,
  too_many_filters: 400,
  value_too_long: 400,
  sort_value_too_long: 422,
  cursor_invalid: 400,
  cursor_mismatch: 400,
  query_timeout: 504,
  busy: 429,
  row_not_found: 404,
  row_too_large: 413,
  not_enabled: 404,
  unauthorized: 401,
  forbidden: 403,
  schema_violation: 400,
  immutable_field: 400,
  too_many_ops: 400,
  read_only_key: 403,
  writes_disabled: 403,
  protected_table: 403,
  version_conflict: 409,
  already_exists: 409,
  conflict_retry: 409,
  commit_pending: 500,
};

export function httpStatus(code: ErrorCode): number {
  return HTTP_STATUS[code];
}

export function statusOf(code: ApiCode): number {
  return code === INTERNAL_CODE ? 500 : HTTP_STATUS[code];
}

const ERROR_CODE_SET: ReadonlySet<string> = new Set(ERROR_CODES);
const SQL_TYPE_SET: ReadonlySet<string> = new Set(SQL_TYPES);
const V_KIND_SET: ReadonlySet<string> = new Set(V_KINDS);
const FILTER_OP_SET: ReadonlySet<string> = new Set(FILTER_OPS);
const PAGE_SIZE_SET: ReadonlySet<number> = new Set(PAGE_SIZES);
const TABLE_ACCESS_SET: ReadonlySet<string> = new Set(TABLE_ACCESS);
const WRITE_OP_NAME_SET: ReadonlySet<string> = new Set(WRITE_OP_NAMES);
const MASK_KIND_SET: ReadonlySet<string> = new Set(MASK_KINDS);

export function isErrorCode(value: unknown): value is ErrorCode {
  return typeof value === "string" && ERROR_CODE_SET.has(value);
}

export function isApiCode(value: unknown): value is ApiCode {
  return value === INTERNAL_CODE || isErrorCode(value);
}

export function isSqlType(value: unknown): value is SqlType {
  return typeof value === "string" && SQL_TYPE_SET.has(value);
}

export function isVKind(value: unknown): value is VKind {
  return typeof value === "string" && V_KIND_SET.has(value);
}

export function isFilterOp(value: unknown): value is FilterOp {
  return typeof value === "string" && FILTER_OP_SET.has(value);
}

export function isPageSize(value: unknown): value is PageSize {
  return typeof value === "number" && PAGE_SIZE_SET.has(value);
}

export function isTableAccess(value: unknown): value is TableAccess {
  return typeof value === "string" && TABLE_ACCESS_SET.has(value);
}

export function isWriteOpName(value: unknown): value is WriteOpName {
  return typeof value === "string" && WRITE_OP_NAME_SET.has(value);
}

export function isMaskKind(value: unknown): value is MaskKind {
  return typeof value === "string" && MASK_KIND_SET.has(value);
}

export interface ColumnInfo {
  name: string;
  sqlType: SqlType;
  kind: VKind;
  /** Present only for `v.id("table")`. */
  refTable?: string;
  optional: boolean;
  system: boolean;
  sortable: boolean;
  filterOps: FilterOp[];
  hiddenByDefault: boolean;
}

export interface IndexInfo {
  name: string;
  fields: string[];
}

export interface TableInfo {
  name: string;
  declared: boolean;
  /** `null` when the table has no `defineTable`. */
  strict: boolean | null;
  columns: ColumnInfo[];
  indexes: IndexInfo[];
  /** `null` when the estimate is unknown. Rough: every table shares one heap. */
  estimatedRows: number | null;
  /**
   * W2 engines send this. Older engines omit it.
   * `hidden` tables are left out of the catalog. See `deriveCapabilities`.
   */
  access?: TableAccess;
}

export interface TablesResponse {
  tables: TableInfo[];
  skipped: string[];
  serverTime: string;
  /**
   * Present when the engine sends capabilities. `writes` is true only if that
   * engine has the write switch on. Older engines omit the object.
   * The parser still accepts a partial object.
   */
  capabilities?: EngineCapabilities;
}

export type FilterScalar = string | number | boolean;
export type FilterValue = FilterScalar | (string | number)[];

export interface Filter {
  column: string;
  op: FilterOp;
  value?: FilterValue;
}

export interface Sort {
  column: string;
  dir: "asc" | "desc";
}

export interface RowsRequest {
  filters: Filter[];
  sort?: Sort;
  tenantId?: string;
  limit: PageSize;
  /** Opaque. Not a credential. Omitted on the first page. Not stored in the URL. */
  cursor?: string;
  columns?: string[];
}

export interface CountRequest {
  filters: Filter[];
  tenantId?: string;
  mode: "estimate" | "exact";
}

export interface CountResponse {
  value: number | null;
  exact: boolean;
  capped: boolean;
}

/**
 * A page cell. A JSON number is never a cell: numeric arrives as `{t:"num", v:"<decimal>"}`
 * so an int64 is not rounded. `null` is SQL NULL and jsonb `'null'`.
 *
 * `{t:"masked"}` comes from two places. The engine emits it for `redacted` tables
 * (`_auth.users`: `{t:"masked",kind:"email",preview}`); document tables still return the raw
 * cell, and the console server builds the mask there with `maskPage` before responding.
 * `preview` is already masked (`j•••@d•••.com`), never the raw value. The full address comes
 * only from `adapter.reveal`, which the engine audits before it answers.
 */
export interface MaskedCell {
  t: "masked";
  kind: MaskKind;
  preview?: string;
}

export type Cell =
  | null
  | string
  | boolean
  | { t: "num"; v: string }
  | { t: "json"; v: unknown }
  | { t: "trunc"; preview: string; bytes: number; sqlType: SqlType }
  | MaskedCell;

export interface DataRow {
  id: string;
  cells: Cell[];
}

export interface RowsResponse {
  columns: string[];
  rows: DataRow[];
  /** `null` when this page is the last one. */
  nextCursor: string | null;
  elapsedMs: number;
}

export interface RowResponse {
  id: string;
  tenantId: string;
  values: Record<string, unknown>;
  bytes: number;
  /** Present when the engine read `version` with the document. Older engines omit it. */
  version?: number;
}

export interface ApiError {
  error: {
    code: ApiCode;
    message: string;
    /** Seconds. Set only for `busy`, which also sends `Retry-After`. */
    retryAfter?: number;
    /** Set for `schema_violation`. */
    path?: string;
    /** Set for `version_conflict`. Zero is a real index. */
    opIndex?: number;
    /** Set for `version_conflict`. */
    currentVersion?: number;
  };
}

/** One batch for `POST …/writes`. `undoOf` is not a field of this body. */
export interface WriteRequest {
  ops: WriteOp[];
}

export type WriteOp = WritePatch | WriteInsert | WriteDelete | WriteReplace;

export interface WritePatch {
  op: "patch";
  id: string;
  expectedVersion: number;
  set?: Record<string, unknown>;
  unset?: string[];
}

export interface WriteInsert {
  op: "insert";
  document: Record<string, unknown>;
}

export interface WriteDelete {
  op: "delete";
  id: string;
  expectedVersion?: number;
}

export interface WriteReplace {
  op: "replace";
  id: string;
  expectedVersion: number;
  document: Record<string, unknown>;
}

export interface WriteResult {
  id: string;
  version: number;
}

/**
 * `version` on each result: 1 for insert; the stored version after patch or replace
 * (expectedVersion + 1 when the write lands); the removed row's version for delete.
 * `auditId` is the id only. The audit row stores field names, not values.
 */
export interface WriteResponse {
  results: WriteResult[];
  commit: number;
  auditId: string;
}

/** `_doc` is hidden on a declared table. An undeclared table shows it. */
export function columnHiddenByDefault(name: string, declared: boolean): boolean {
  return declared && name === "_doc";
}

const utf8 = new TextEncoder();

/** UTF-8 byte length. Filter limits use this, matching Rust `str::len`. */
export function utf8Bytes(text: string): number {
  return utf8.encode(text).length;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function onlyKeys(value: Record<string, unknown>, allowed: readonly string[]): boolean {
  return Object.keys(value).every((key) => allowed.includes(key));
}

function hasKeys(value: Record<string, unknown>, required: readonly string[]): boolean {
  return required.every((key) => Object.prototype.hasOwnProperty.call(value, key));
}

/**
 * Safe integer in the JS sense (`Number.isSafeInteger`).
 * serde_json stores `7.0` and `7e0` as `f64` and rejects them for an `i64`.
 * After `JSON.parse`, `7.0` and `7` are the same number, so this check cannot
 * tell those spellings apart. It does reject a visible non-integer such as `1.5`.
 */
function isSafeInt(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value);
}

function isNonNegativeInt(value: unknown): value is number {
  return isSafeInt(value) && value >= 0;
}

/**
 * `undefined` means the value is not a cell. `null` is a real cell (SQL NULL).
 * A JSON number or array is not a cell.
 */
export function parseCell(value: unknown): Cell | undefined {
  if (value === null || typeof value === "string" || typeof value === "boolean") return value;
  if (!isRecord(value)) return undefined;
  if (value.t === "num" && onlyKeys(value, ["t", "v"]) && typeof value.v === "string") {
    return { t: "num", v: value.v };
  }
  if (value.t === "json" && onlyKeys(value, ["t", "v"]) && "v" in value) {
    return { t: "json", v: value.v };
  }
  if (
    value.t === "trunc" &&
    onlyKeys(value, ["t", "preview", "bytes", "sqlType"]) &&
    typeof value.preview === "string" &&
    isNonNegativeInt(value.bytes) &&
    isSqlType(value.sqlType)
  ) {
    return { t: "trunc", preview: value.preview, bytes: value.bytes, sqlType: value.sqlType };
  }
  if (value.t === "masked" && onlyKeys(value, ["t", "kind", "preview"]) && isMaskKind(value.kind)) {
    const cell: MaskedCell = { t: "masked", kind: value.kind };
    if ("preview" in value) {
      if (typeof value.preview !== "string") return undefined;
      cell.preview = value.preview;
    }
    return cell;
  }
  return undefined;
}

export function isCell(value: unknown): value is Cell {
  return parseCell(value) !== undefined;
}

export function parseApiError(value: unknown): ApiError | null {
  if (!isRecord(value) || !onlyKeys(value, ["error"]) || !hasKeys(value, ["error"])) return null;
  const error = value.error;
  if (!isRecord(error) || !onlyKeys(error, ["code", "message", "retryAfter", "path", "opIndex", "currentVersion"])) {
    return null;
  }
  if (!hasKeys(error, ["code", "message"])) return null;
  if (!isApiCode(error.code) || typeof error.message !== "string") return null;
  const parsed: ApiError["error"] = { code: error.code, message: error.message };
  if ("retryAfter" in error) {
    if (!isNonNegativeInt(error.retryAfter)) return null;
    parsed.retryAfter = error.retryAfter;
  }
  if ("path" in error) {
    if (typeof error.path !== "string") return null;
    parsed.path = error.path;
  }
  if ("opIndex" in error) {
    if (!isNonNegativeInt(error.opIndex)) return null;
    parsed.opIndex = error.opIndex;
  }
  if ("currentVersion" in error) {
    if (!isNonNegativeInt(error.currentVersion)) return null;
    parsed.currentVersion = error.currentVersion;
  }
  return { error: parsed };
}

export function isApiError(value: unknown): value is ApiError {
  return parseApiError(value) !== null;
}

export function parseColumnInfo(value: unknown): ColumnInfo | null {
  if (!isRecord(value) || !onlyKeys(value, ["name", "sqlType", "kind", "refTable", "optional", "system", "sortable", "filterOps", "hiddenByDefault"])) {
    return null;
  }
  if (!hasKeys(value, ["name", "sqlType", "kind", "optional", "system", "sortable", "filterOps", "hiddenByDefault"])) {
    return null;
  }
  if (typeof value.name !== "string" || !isSqlType(value.sqlType) || !isVKind(value.kind)) return null;
  if (typeof value.optional !== "boolean" || typeof value.system !== "boolean") return null;
  if (typeof value.sortable !== "boolean" || typeof value.hiddenByDefault !== "boolean") return null;
  if (!Array.isArray(value.filterOps) || !value.filterOps.every(isFilterOp)) return null;
  const column: ColumnInfo = {
    name: value.name,
    sqlType: value.sqlType,
    kind: value.kind,
    optional: value.optional,
    system: value.system,
    sortable: value.sortable,
    filterOps: value.filterOps.slice(),
    hiddenByDefault: value.hiddenByDefault,
  };
  if ("refTable" in value) {
    // Stricter than the engine: JSON null is `Option::None` there, and rejected here.
    if (typeof value.refTable !== "string") return null;
    column.refTable = value.refTable;
  }
  return column;
}

function parseIndexInfo(value: unknown): IndexInfo | null {
  if (!isRecord(value) || !onlyKeys(value, ["name", "fields"]) || !hasKeys(value, ["name", "fields"])) return null;
  if (typeof value.name !== "string" || !Array.isArray(value.fields)) return null;
  if (!value.fields.every((field) => typeof field === "string")) return null;
  return { name: value.name, fields: value.fields.slice() };
}

function parseTableInfo(value: unknown): TableInfo | null {
  if (!isRecord(value) || !onlyKeys(value, ["name", "declared", "strict", "columns", "indexes", "estimatedRows", "access"])) {
    return null;
  }
  if (!hasKeys(value, ["name", "declared", "strict", "columns", "indexes", "estimatedRows"])) return null;
  if (typeof value.name !== "string" || typeof value.declared !== "boolean") return null;
  if (value.strict !== null && typeof value.strict !== "boolean") return null;
  if (value.estimatedRows !== null && !isNonNegativeInt(value.estimatedRows)) return null;
  if (!Array.isArray(value.columns) || !Array.isArray(value.indexes)) return null;
  const columns: ColumnInfo[] = [];
  for (const column of value.columns) {
    const parsed = parseColumnInfo(column);
    if (!parsed) return null;
    columns.push(parsed);
  }
  const indexes: IndexInfo[] = [];
  for (const index of value.indexes) {
    const parsed = parseIndexInfo(index);
    if (!parsed) return null;
    indexes.push(parsed);
  }
  const table: TableInfo = {
    name: value.name,
    declared: value.declared,
    strict: value.strict,
    columns,
    indexes,
    estimatedRows: value.estimatedRows,
  };
  if ("access" in value) {
    if (!isTableAccess(value.access)) return null;
    table.access = value.access;
  }
  return table;
}

function parseEngineCapabilities(value: unknown): EngineCapabilities | null {
  if (!isRecord(value) || !onlyKeys(value, ["writes", "writeOps", "version"])) return null;
  const parsed: EngineCapabilities = {};
  if ("writes" in value) {
    if (typeof value.writes !== "boolean") return null;
    parsed.writes = value.writes;
  }
  if ("writeOps" in value) {
    if (!Array.isArray(value.writeOps)) return null;
    const writeOps: WriteOpName[] = [];
    for (const op of value.writeOps) {
      if (!isWriteOpName(op)) return null;
      writeOps.push(op);
    }
    parsed.writeOps = writeOps;
  }
  if ("version" in value) {
    if (typeof value.version !== "boolean") return null;
    parsed.version = value.version;
  }
  return parsed;
}

export function parseTablesResponse(value: unknown): TablesResponse | null {
  if (!isRecord(value) || !onlyKeys(value, ["tables", "skipped", "serverTime", "capabilities"])) return null;
  if (!hasKeys(value, ["tables", "skipped", "serverTime"])) return null;
  if (!Array.isArray(value.tables) || !Array.isArray(value.skipped) || typeof value.serverTime !== "string") return null;
  if (!value.skipped.every((name) => typeof name === "string")) return null;
  const tables: TableInfo[] = [];
  for (const table of value.tables) {
    const parsed = parseTableInfo(table);
    if (!parsed) return null;
    tables.push(parsed);
  }
  const parsed: TablesResponse = { tables, skipped: value.skipped.slice(), serverTime: value.serverTime };
  if ("capabilities" in value) {
    const capabilities = parseEngineCapabilities(value.capabilities);
    if (!capabilities) return null;
    parsed.capabilities = capabilities;
  }
  return parsed;
}

export function isTablesResponse(value: unknown): value is TablesResponse {
  return parseTablesResponse(value) !== null;
}

function parseFilterValue(value: unknown): FilterValue | null {
  if (typeof value === "string" || typeof value === "boolean") return value;
  if (typeof value === "number") return Number.isFinite(value) ? value : null;
  if (!Array.isArray(value)) return null;
  const items: (string | number)[] = [];
  for (const item of value) {
    if (typeof item === "string") items.push(item);
    else if (typeof item === "number" && Number.isFinite(item)) items.push(item);
    else return null;
  }
  return items;
}

export function parseFilter(value: unknown): Filter | null {
  if (!isRecord(value) || !onlyKeys(value, ["column", "op", "value"])) return null;
  if (!hasKeys(value, ["column", "op"])) return null;
  if (typeof value.column !== "string" || !isFilterOp(value.op)) return null;
  const filter: Filter = { column: value.column, op: value.op };
  if ("value" in value && value.value !== null) {
    const parsed = parseFilterValue(value.value);
    if (parsed === null) return null;
    filter.value = parsed;
  }
  return filter;
}

export function parseSort(value: unknown): Sort | null {
  if (!isRecord(value) || !onlyKeys(value, ["column", "dir"]) || !hasKeys(value, ["column", "dir"])) return null;
  if (typeof value.column !== "string") return null;
  if (value.dir !== "asc" && value.dir !== "desc") return null;
  return { column: value.column, dir: value.dir };
}

/**
 * `limit` outside 50, 100, 250, and 500 is rejected here. The engine
 * deserializes any `u16` and fails later in `validate_limit`. `null` for
 * `sort`, `tenantId`, `cursor`, and `columns` is treated as absent, matching serde.
 */
export function parseRowsRequest(value: unknown): RowsRequest | null {
  if (!isRecord(value) || !onlyKeys(value, ["filters", "sort", "tenantId", "limit", "cursor", "columns"])) return null;
  const filters: Filter[] = [];
  if ("filters" in value) {
    if (!Array.isArray(value.filters)) return null;
    for (const item of value.filters) {
      const parsed = parseFilter(item);
      if (!parsed) return null;
      filters.push(parsed);
    }
  }
  let limit: PageSize = DEFAULT_PAGE_SIZE;
  if ("limit" in value) {
    if (!isPageSize(value.limit)) return null;
    limit = value.limit;
  }
  const request: RowsRequest = { filters, limit };
  if ("sort" in value && value.sort !== null) {
    const sort = parseSort(value.sort);
    if (!sort) return null;
    request.sort = sort;
  }
  if ("tenantId" in value && value.tenantId !== null) {
    if (typeof value.tenantId !== "string") return null;
    request.tenantId = value.tenantId;
  }
  if ("cursor" in value && value.cursor !== null) {
    if (typeof value.cursor !== "string") return null;
    request.cursor = value.cursor;
  }
  if ("columns" in value && value.columns !== null) {
    if (!Array.isArray(value.columns) || !value.columns.every((name) => typeof name === "string")) return null;
    request.columns = value.columns.slice();
  }
  return request;
}

export function parseCountRequest(value: unknown): CountRequest | null {
  if (!isRecord(value) || !onlyKeys(value, ["filters", "tenantId", "mode"]) || !hasKeys(value, ["mode"])) return null;
  if (value.mode !== "estimate" && value.mode !== "exact") return null;
  const filters: Filter[] = [];
  if ("filters" in value) {
    if (!Array.isArray(value.filters)) return null;
    for (const item of value.filters) {
      const parsed = parseFilter(item);
      if (!parsed) return null;
      filters.push(parsed);
    }
  }
  const request: CountRequest = { filters, mode: value.mode };
  if ("tenantId" in value && value.tenantId !== null) {
    if (typeof value.tenantId !== "string") return null;
    request.tenantId = value.tenantId;
  }
  return request;
}

function parseDataRow(value: unknown): DataRow | null {
  if (!isRecord(value) || !onlyKeys(value, ["id", "cells"]) || !hasKeys(value, ["id", "cells"])) return null;
  if (typeof value.id !== "string" || !Array.isArray(value.cells)) return null;
  const cells: Cell[] = [];
  for (const cell of value.cells) {
    const parsed = parseCell(cell);
    if (parsed === undefined) return null;
    cells.push(parsed);
  }
  return { id: value.id, cells };
}

export function parseRowsResponse(value: unknown): RowsResponse | null {
  if (!isRecord(value) || !onlyKeys(value, ["columns", "rows", "nextCursor", "elapsedMs"])) return null;
  if (!hasKeys(value, ["columns", "rows", "nextCursor", "elapsedMs"])) return null;
  if (!Array.isArray(value.columns) || !value.columns.every((name) => typeof name === "string")) return null;
  if (!Array.isArray(value.rows)) return null;
  if (value.nextCursor !== null && typeof value.nextCursor !== "string") return null;
  if (!isNonNegativeInt(value.elapsedMs)) return null;
  const rows: DataRow[] = [];
  for (const row of value.rows) {
    const parsed = parseDataRow(row);
    if (!parsed) return null;
    rows.push(parsed);
  }
  return {
    columns: value.columns.slice(),
    rows,
    nextCursor: value.nextCursor,
    elapsedMs: value.elapsedMs,
  };
}

export function isRowsResponse(value: unknown): value is RowsResponse {
  return parseRowsResponse(value) !== null;
}

export function parseRowResponse(value: unknown): RowResponse | null {
  if (!isRecord(value) || !onlyKeys(value, ["id", "tenantId", "values", "bytes", "version"])) return null;
  if (!hasKeys(value, ["id", "tenantId", "values", "bytes"])) return null;
  if (typeof value.id !== "string" || typeof value.tenantId !== "string") return null;
  if (!isRecord(value.values) || !isNonNegativeInt(value.bytes)) return null;
  const parsed: RowResponse = {
    id: value.id,
    tenantId: value.tenantId,
    values: value.values,
    bytes: value.bytes,
  };
  if ("version" in value) {
    if (!isNonNegativeInt(value.version)) return null;
    parsed.version = value.version;
  }
  return parsed;
}

export function isRowResponse(value: unknown): value is RowResponse {
  return parseRowResponse(value) !== null;
}

export function parseCountResponse(value: unknown): CountResponse | null {
  if (!isRecord(value) || !onlyKeys(value, ["value", "exact", "capped"])) return null;
  if (!hasKeys(value, ["value", "exact", "capped"])) return null;
  if (value.value !== null && !isNonNegativeInt(value.value)) return null;
  if (typeof value.exact !== "boolean" || typeof value.capped !== "boolean") return null;
  return { value: value.value, exact: value.exact, capped: value.capped };
}

export function isCountResponse(value: unknown): value is CountResponse {
  return parseCountResponse(value) !== null;
}

function isJsonValue(value: unknown): boolean {
  if (value === null) return true;
  if (typeof value === "string" || typeof value === "boolean") return true;
  if (typeof value === "number") return Number.isFinite(value);
  if (Array.isArray(value)) return value.every(isJsonValue);
  if (isRecord(value)) return Object.values(value).every(isJsonValue);
  return false;
}

function parseDocument(value: unknown): Record<string, unknown> | null {
  if (!isRecord(value) || !Object.values(value).every(isJsonValue)) return null;
  return value;
}

/**
 * `expectedVersion` accepts any safe integer, including negatives. The engine
 * rejects a value below 1 after this parse. Omitted `set` and `unset` stay omitted.
 * JSON null on a delete's `expectedVersion` is absent, matching serde's `Option`.
 */
export function parseWriteOp(value: unknown): WriteOp | null {
  if (!isRecord(value) || typeof value.op !== "string") return null;
  if (value.op === "patch") {
    if (!onlyKeys(value, ["op", "id", "expectedVersion", "set", "unset"])) return null;
    if (!hasKeys(value, ["op", "id", "expectedVersion"])) return null;
    if (typeof value.id !== "string" || !isSafeInt(value.expectedVersion)) return null;
    const op: WritePatch = { op: "patch", id: value.id, expectedVersion: value.expectedVersion };
    if ("set" in value) {
      const set = parseDocument(value.set);
      if (!set) return null;
      op.set = set;
    }
    if ("unset" in value) {
      if (!Array.isArray(value.unset)) return null;
      const unset: string[] = [];
      for (const item of value.unset) {
        if (typeof item !== "string") return null;
        unset.push(item);
      }
      op.unset = unset;
    }
    return op;
  }
  if (value.op === "insert") {
    if (!onlyKeys(value, ["op", "document"]) || !hasKeys(value, ["op", "document"])) return null;
    const document = parseDocument(value.document);
    if (!document) return null;
    return { op: "insert", document };
  }
  if (value.op === "delete") {
    if (!onlyKeys(value, ["op", "id", "expectedVersion"]) || !hasKeys(value, ["op", "id"])) return null;
    if (typeof value.id !== "string") return null;
    const op: WriteDelete = { op: "delete", id: value.id };
    if ("expectedVersion" in value && value.expectedVersion !== null) {
      if (!isSafeInt(value.expectedVersion)) return null;
      op.expectedVersion = value.expectedVersion;
    }
    return op;
  }
  if (value.op === "replace") {
    if (!onlyKeys(value, ["op", "id", "expectedVersion", "document"])) return null;
    if (!hasKeys(value, ["op", "id", "expectedVersion", "document"])) return null;
    if (typeof value.id !== "string" || !isSafeInt(value.expectedVersion)) return null;
    const document = parseDocument(value.document);
    if (!document) return null;
    return { op: "replace", id: value.id, expectedVersion: value.expectedVersion, document };
  }
  return null;
}

export function parseWriteRequest(value: unknown): WriteRequest | null {
  if (!isRecord(value) || !onlyKeys(value, ["ops"]) || !hasKeys(value, ["ops"])) return null;
  if (!Array.isArray(value.ops)) return null;
  const ops: WriteOp[] = [];
  for (const item of value.ops) {
    const parsed = parseWriteOp(item);
    if (!parsed) return null;
    ops.push(parsed);
  }
  return { ops };
}

export function parseWriteResponse(value: unknown): WriteResponse | null {
  if (!isRecord(value) || !onlyKeys(value, ["results", "commit", "auditId"])) return null;
  if (!hasKeys(value, ["results", "commit", "auditId"])) return null;
  if (!Array.isArray(value.results) || !isNonNegativeInt(value.commit) || typeof value.auditId !== "string") return null;
  const results: WriteResult[] = [];
  for (const item of value.results) {
    if (!isRecord(item) || !onlyKeys(item, ["id", "version"]) || !hasKeys(item, ["id", "version"])) return null;
    if (typeof item.id !== "string" || !isNonNegativeInt(item.version)) return null;
    results.push({ id: item.id, version: item.version });
  }
  return { results, commit: value.commit, auditId: value.auditId };
}
