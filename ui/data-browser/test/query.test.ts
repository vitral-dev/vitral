import { expect, test } from "bun:test";
import type { TableInfo } from "../src/core";
import { limitLoadedRows, MAX_LOADED_ROWS, tableGroup } from "../src/react/query";
import { railOrder, type RailGroups } from "../src/react/TableRail";

function railTable(name: string, declared: boolean, access?: TableInfo["access"]): TableInfo {
  return { name, declared, strict: declared ? true : null, columns: [], indexes: [], estimatedRows: null, ...(access === undefined ? {} : { access }) };
}

test("exactly 5000 loaded rows is not capped unless more exist", () => {
  expect(MAX_LOADED_ROWS).toBe(5000);
  const exact = Array.from({ length: MAX_LOADED_ROWS }, (_, index) => index);
  const whole = limitLoadedRows(exact, null);
  expect(whole.capped).toBe(false);
  expect(whole.nextCursor).toBeNull();
  expect(whole.rows).toBe(exact);

  const more = limitLoadedRows(exact, "next");
  expect(more.capped).toBe(true);
  expect(more.nextCursor).toBeNull();
  expect(more.rows).toHaveLength(MAX_LOADED_ROWS);
  expect(more.rows.at(-1)).toBe(MAX_LOADED_ROWS - 1);

  const over = limitLoadedRows([...exact, "extra"], "next");
  expect(over.capped).toBe(true);
  expect(over.nextCursor).toBeNull();
  expect(over.rows).toHaveLength(MAX_LOADED_ROWS);
  expect(over.rows.at(-1)).toBe(MAX_LOADED_ROWS - 1);

  const short = limitLoadedRows([1, 2], "next");
  expect(short).toEqual({ rows: [1, 2], nextCursor: "next", capped: false });
});

test("read_only and redacted tables are system and hidden is omitted", () => {
  const protectedNames = new Set(["members"]);
  expect(tableGroup(railTable("deals", true, "normal"), protectedNames)).toBe("schema");
  expect(tableGroup(railTable("legacy_logs", false, "normal"), protectedNames)).toBe("undeclared");
  expect(tableGroup(railTable("members", false, "read_only"), protectedNames)).toBe("system");
  expect(tableGroup(railTable("_documents", true, "read_only"), protectedNames)).toBe("system");
  expect(tableGroup(railTable("audit", true, "redacted"), protectedNames)).toBe("system");
  expect(tableGroup(railTable("members", true), protectedNames)).toBe("system");
  expect(tableGroup(railTable("notes", false), protectedNames)).toBe("undeclared");
  expect(tableGroup(railTable("_auth", true, "hidden"), protectedNames)).toBeNull();

  const hidden = railTable("_auth", true, "hidden");
  const groups: RailGroups = {
    schema: [railTable("deals", true, "normal"), hidden],
    undeclared: [railTable("legacy_logs", false, "normal")],
    system: [railTable("members", false, "read_only"), railTable("_documents", true, "read_only")],
  };
  expect(railOrder(groups)).toEqual(["deals", "legacy_logs", "members", "_documents"]);
});
