import { expect, test } from "bun:test";
import {
  ERROR_CODES,
  FILTER_OPS,
  HTTP_STATUS,
  MAX_BODY_BYTES,
  MAX_CURSOR_BYTES,
  MAX_FILTERS,
  MAX_IN_LIST,
  MAX_SORT_VALUE_BYTES,
  MAX_VALUE_BYTES,
  PAGE_SIZES,
  SQL_TYPES,
  TRUNCATION_BYTES,
  V_KINDS,
  DEFAULT_PAGE_SIZE,
  EXACT_COUNT_CAP,
  ROW_MAX_BYTES,
  MAX_WRITE_BODY_BYTES,
  MAX_WRITE_OPS,
  TABLE_ACCESS,
  WRITE_OP_NAMES,
  httpStatus,
} from "../src/core/index";
import { FILTER_OPS_BY_TYPE } from "../src/core/filters";
import { databrowseSource, rustConst, rustEnum, rustFilterOps, rustHttpStatus, rustPageSizes, rustSourcesAvailable, sqlreadSource, writeSource } from "./rust";

const rustMissing = "skipped, Rust source is not in this package (vendored copy)";

function parity(name: string, fn: () => void): void {
  if (!rustSourcesAvailable()) test.skip(`${name} — ${rustMissing}`, fn);
  else test(name, fn);
}

test("rustEnum keeps variants that have a trailing comment or an attribute", () => {
  const source = `
pub enum VKind {
    /// doc
    String, // trailing comment
    #[serde(rename = "id")]
    Id,
    #[serde(rename = "int64")] Int64, // same line
    /* block */ Boolean,
}
`;
  expect(rustEnum(source, "VKind")).toEqual(["string", "id", "int64", "boolean"]);
});

parity("ErrorCode list equals the Rust enum", () => {
  expect([...ERROR_CODES]).toEqual(rustEnum(databrowseSource(), "ErrorCode"));
  expect(ERROR_CODES).not.toContain("internal");
});

parity("FilterOp, SqlType, and VKind equal the Rust enums", () => {
  const rust = databrowseSource();
  expect([...FILTER_OPS]).toEqual(rustEnum(rust, "FilterOp"));
  expect([...SQL_TYPES]).toEqual(rustEnum(rust, "SqlType"));
  expect([...V_KINDS]).toEqual(rustEnum(sqlreadSource(), "VKind"));
});

parity("ops per sqlType equal filter_ops in src/databrowse.rs", () => {
  expect(FILTER_OPS_BY_TYPE).toEqual(rustFilterOps(databrowseSource()));
});

parity("HTTP status table equals ErrorCode::http_status", () => {
  const fromRust = rustHttpStatus(databrowseSource());
  expect(Object.keys(fromRust).sort()).toEqual([...ERROR_CODES].sort());
  for (const code of ERROR_CODES) {
    expect(httpStatus(code)).toBe(fromRust[code]);
    expect(HTTP_STATUS[code]).toBe(fromRust[code]);
  }
});

parity("limit constants equal the Rust consts", () => {
  const rust = databrowseSource();
  expect(MAX_FILTERS).toBe(rustConst(rust, "MAX_FILTERS"));
  expect(MAX_VALUE_BYTES).toBe(rustConst(rust, "MAX_VALUE_BYTES"));
  expect(MAX_IN_LIST).toBe(rustConst(rust, "MAX_IN_LIST"));
  expect(DEFAULT_PAGE_SIZE).toBe(rustConst(rust, "DEFAULT_PAGE_SIZE"));
  expect(TRUNCATION_BYTES).toBe(rustConst(rust, "TRUNCATION_BYTES"));
  expect(MAX_SORT_VALUE_BYTES).toBe(rustConst(rust, "MAX_SORT_VALUE_BYTES"));
  expect(MAX_CURSOR_BYTES).toBe(rustConst(rust, "MAX_CURSOR_BYTES"));
  expect(EXACT_COUNT_CAP).toBe(rustConst(rust, "EXACT_COUNT_CAP"));
  expect(ROW_MAX_BYTES).toBe(rustConst(rust, "ROW_MAX_BYTES"));
  expect(MAX_BODY_BYTES).toBe(rustConst(rust, "MAX_BODY_BYTES"));
  expect([...PAGE_SIZES]).toEqual(rustPageSizes(rust));
});

parity("write limits and enums equal src/databrowse_write.rs", () => {
  const rust = writeSource();
  expect(MAX_WRITE_OPS).toBe(rustConst(rust, "MAX_WRITE_OPS"));
  expect(MAX_WRITE_BODY_BYTES).toBe(rustConst(rust, "MAX_WRITE_BODY_BYTES"));
  expect([...TABLE_ACCESS]).toEqual(rustEnum(rust, "TableAccess"));
  expect([...WRITE_OP_NAMES]).toEqual(rustEnum(rust, "WriteOpKind"));
});
