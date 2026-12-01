import { readFileSync } from "node:fs";
import { join } from "node:path";
import { expect, test } from "bun:test";
import {
  CAPABILITY_REASON_KEY,
  DEFAULT_PROTECTED_TABLES,
  WRITES_BACKED_BY_ENGINE,
  deriveCapabilities,
  downgradeCapabilities,
  reasonMessageKey,
  type CapabilitiesContext,
  type CapabilityTable,
  type TableCapabilities,
} from "../src/core/capabilities";
import { parseTablesResponse } from "../src/core/contract";
import { hasMessage, type Messages } from "../src/core/i18n";

const en = JSON.parse(readFileSync(join(import.meta.dir, "../messages/en.json"), "utf8")) as Messages;
const es = JSON.parse(readFileSync(join(import.meta.dir, "../messages/es.json"), "utf8")) as Messages;

const open: CapabilitiesContext = { userCanWrite: true, editingEnabled: true };

function table(name: string, declared = true, access?: CapabilityTable["access"]): CapabilityTable {
  return access === undefined ? { name, declared } : { name, declared, access };
}

function row(result: ReturnType<typeof deriveCapabilities>, name: string): TableCapabilities {
  const found = result.tables.find((item) => item.name === name);
  if (!found) throw new Error(`missing ${name}`);
  return found;
}

test("writes are backed by the engine when the catalog and the context allow them", () => {
  expect(WRITES_BACKED_BY_ENGINE).toBe(true);
  const result = deriveCapabilities({ tables: [table("deals")], capabilities: { writes: true } }, open);
  expect(result.writesBackedByEngine).toBe(true);
  expect(result.modeAvailable).toBe(true);
  expect(result.modeReason).toBeUndefined();
  expect(result).not.toHaveProperty("mode");
  expect(row(result, "deals")).toEqual({
    name: "deals",
    canRead: true,
    canEdit: true,
    canInsert: true,
    canDelete: true,
  });
  expect(DEFAULT_PROTECTED_TABLES).toEqual(["members"]);
});

test("a catalog with no capabilities is view-only", () => {
  const catalog = { tables: [table("deals"), table("legacy_logs", false), table("members")] };
  for (const capabilities of [undefined, {}, { writes: false }] as const) {
    const result = deriveCapabilities(capabilities === undefined ? catalog : { ...catalog, capabilities }, open);
    expect(result.catalogWrites).toBe(false);
    expect(result.modeAvailable).toBe(false);
    expect(result.modeReason).toBe("engine_no_writes");
    expect(result.writesBackedByEngine).toBe(true);
    for (const name of ["deals", "legacy_logs"]) {
      expect(row(result, name)).toEqual({
        name,
        canRead: true,
        canEdit: false,
        canInsert: false,
        canDelete: false,
        reason: "engine_no_writes",
      });
    }
    expect(row(result, "members").reason).toBe("protected");
    expect(row(result, "members").canDelete).toBe(false);
  }
});

test("the editing switch off blocks writes and keeps the protected lock", () => {
  const result = deriveCapabilities(
    { tables: [table("deals"), table("members")], capabilities: { writes: true } },
    { userCanWrite: true, editingEnabled: false },
  );
  expect(result.modeAvailable).toBe(false);
  expect(result.modeReason).toBe("editing_off");
  expect(result.catalogWrites).toBe(true);
  expect(row(result, "deals").reason).toBe("editing_off");
  expect(row(result, "deals").canEdit).toBe(false);
  expect(row(result, "members")).toMatchObject({ canRead: true, canEdit: false, canDelete: false, reason: "protected" });
});

test("a user who cannot write stays in view", () => {
  const result = deriveCapabilities(
    { tables: [table("deals"), table("members")], capabilities: { writes: true } },
    { userCanWrite: false, editingEnabled: true },
  );
  expect(result.modeAvailable).toBe(false);
  expect(result.modeReason).toBe("user_cannot_write");
  expect(row(result, "deals").reason).toBe("user_cannot_write");
  expect(row(result, "members").reason).toBe("protected");
});

test("an open catalog can edit, and members stays protected by exact name", () => {
  const result = deriveCapabilities(
    {
      tables: [table("deals"), table("orders", true, "normal"), table("members"), table("Members")],
      capabilities: { writes: true },
    },
    open,
  );
  expect(result.modeAvailable).toBe(true);
  expect(result.modeReason).toBeUndefined();
  expect(result.catalogWrites).toBe(true);
  expect(result.writesBackedByEngine).toBe(true);
  expect(row(result, "deals")).toEqual({
    name: "deals",
    canRead: true,
    canEdit: true,
    canInsert: true,
    canDelete: true,
  });
  expect(row(result, "orders")).toEqual({
    name: "orders",
    canRead: true,
    canEdit: true,
    canInsert: true,
    canDelete: true,
  });
  expect(row(result, "members")).toEqual({
    name: "members",
    canRead: true,
    canEdit: false,
    canInsert: false,
    canDelete: false,
    reason: "protected",
  });
  expect(row(result, "Members")).toEqual({
    name: "Members",
    canRead: true,
    canEdit: true,
    canInsert: true,
    canDelete: true,
  });
});

test("protectedTables replaces the default", () => {
  const catalog = { tables: [table("members"), table("audit")], capabilities: { writes: true } };
  const none = deriveCapabilities(catalog, { ...open, protectedTables: [] });
  expect(row(none, "members").canEdit).toBe(true);
  expect(row(none, "members").reason).toBeUndefined();
  expect(row(none, "audit").canEdit).toBe(true);
  const custom = deriveCapabilities(catalog, { ...open, protectedTables: ["audit"] });
  expect(row(custom, "audit").reason).toBe("protected");
  expect(row(custom, "audit").canDelete).toBe(false);
  expect(row(custom, "members").canEdit).toBe(true);
  expect(row(custom, "members").reason).toBeUndefined();
});

test("an undeclared table is delete-only when writes are on", () => {
  const result = deriveCapabilities(
    { tables: [table("legacy_logs", false), table("old_notes", false, "normal")], capabilities: { writes: true } },
    open,
  );
  expect(row(result, "legacy_logs")).toEqual({
    name: "legacy_logs",
    canRead: true,
    canEdit: false,
    canInsert: false,
    canDelete: true,
    reason: "undeclared",
  });
  expect(row(result, "old_notes")).toEqual({
    name: "old_notes",
    canRead: true,
    canEdit: false,
    canInsert: false,
    canDelete: true,
    reason: "undeclared",
  });
});

test("undeclared delete is off when the engine cannot write", () => {
  const result = deriveCapabilities({ tables: [table("legacy_logs", false)] }, open);
  expect(row(result, "legacy_logs")).toMatchObject({ canDelete: false, reason: "engine_no_writes" });
});

test("catalog access hidden, read_only, and redacted", () => {
  const result = deriveCapabilities(
    {
      tables: [
        table("secrets", true, "hidden"),
        table("members", true, "read_only"),
        table("auth_view", true, "redacted"),
        table("legacy_logs", false, "read_only"),
        table("scratch", false, "normal"),
      ],
      capabilities: { writes: true },
    },
    { ...open, protectedTables: ["scratch"] },
  );
  expect(result.modeAvailable).toBe(true);
  expect(result.modeReason).toBeUndefined();
  expect(row(result, "secrets")).toEqual({
    name: "secrets",
    canRead: false,
    canEdit: false,
    canInsert: false,
    canDelete: false,
    reason: "hidden",
  });
  expect(row(result, "members").reason).toBe("read_only");
  expect(row(result, "members").canRead).toBe(true);
  expect(row(result, "members").canDelete).toBe(false);
  expect(row(result, "auth_view").reason).toBe("redacted");
  expect(row(result, "auth_view").canEdit).toBe(false);
  expect(row(result, "legacy_logs").reason).toBe("read_only");
  expect(row(result, "legacy_logs").canDelete).toBe(false);
  expect(row(result, "scratch").reason).toBe("protected");
  expect(row(result, "scratch").canDelete).toBe(false);
});

test("hidden stays hidden when the engine has no writes", () => {
  const result = deriveCapabilities({ tables: [table("secrets", true, "hidden"), table("deals")] }, open);
  expect(result.modeReason).toBe("engine_no_writes");
  expect(row(result, "secrets").canRead).toBe(false);
  expect(row(result, "secrets").reason).toBe("hidden");
  expect(row(result, "deals").reason).toBe("engine_no_writes");
});

test("the current fixture catalog degrades to view-only, in order, without mutation", () => {
  const parsed = parseTablesResponse(JSON.parse(readFileSync(join(import.meta.dir, "../contract/fixtures/tables-response.json"), "utf8")));
  expect(parsed).not.toBeNull();
  if (!parsed) return;
  const frozen = { tables: parsed.tables.map((item) => Object.freeze({ ...item })) };
  Object.freeze(frozen.tables);
  Object.freeze(frozen);
  const result = deriveCapabilities(frozen, open);
  expect(result.tables.map((item) => item.name)).toEqual(["deals", "legacy_logs", "members"]);
  expect(row(result, "deals").canEdit).toBe(false);
  expect(row(result, "legacy_logs").canDelete).toBe(false);
  expect(row(result, "members").reason).toBe("read_only");
  expect(row(result, "members").canDelete).toBe(false);
  const later = deriveCapabilities({ tables: parsed.tables, capabilities: { writes: true } }, open);
  expect(later.modeAvailable).toBe(true);
  expect(later.modeReason).toBeUndefined();
  expect(row(later, "deals")).toEqual({
    name: "deals",
    canRead: true,
    canEdit: true,
    canInsert: true,
    canDelete: true,
  });
  expect(row(later, "legacy_logs")).toMatchObject({ canEdit: false, canInsert: false, canDelete: true, reason: "undeclared" });
  expect(row(later, "members")).toMatchObject({ canEdit: false, canInsert: false, canDelete: false, reason: "read_only" });
});

test("a write failure downgrades the mode or one table and does not mutate the input", () => {
  const catalog = {
    tables: [table("deals"), table("members"), table("secrets", true, "hidden"), table("legacy_logs", false)],
    capabilities: { writes: true },
  };
  const start = deriveCapabilities(catalog, open);
  expect(start.modeAvailable).toBe(true);
  const off = downgradeCapabilities(start, { code: "writes_disabled" });
  expect(start.modeAvailable).toBe(true);
  expect(row(start, "deals").canEdit).toBe(true);
  expect(off.modeAvailable).toBe(false);
  expect(off.modeReason).toBe("editing_off");
  expect(row(off, "deals")).toMatchObject({ canEdit: false, canInsert: false, canDelete: false, reason: "editing_off" });
  expect(row(off, "legacy_logs").canDelete).toBe(false);
  expect(row(off, "members").reason).toBe("protected");
  expect(row(off, "secrets").reason).toBe("hidden");
  expect(row(off, "secrets").canRead).toBe(false);
  const key = downgradeCapabilities(start, { code: "read_only_key" });
  expect(key.modeReason).toBe("user_cannot_write");
  expect(row(key, "deals").reason).toBe("user_cannot_write");
  expect(row(key, "members").reason).toBe("protected");
  const locked = downgradeCapabilities(start, { code: "protected_table", table: "deals" });
  expect(locked.modeAvailable).toBe(true);
  expect(row(locked, "deals").reason).toBe("protected");
  expect(row(locked, "deals").canDelete).toBe(false);
  expect(row(locked, "legacy_logs").canDelete).toBe(true);
  const hidden = downgradeCapabilities(start, { code: "protected_table", table: "secrets" });
  expect(row(hidden, "secrets").reason).toBe("hidden");
});

test("every capability reason has an en and es message", () => {
  for (const reason of Object.keys(CAPABILITY_REASON_KEY) as (keyof typeof CAPABILITY_REASON_KEY)[]) {
    const key = reasonMessageKey(reason);
    expect(key).toBe(CAPABILITY_REASON_KEY[reason]);
    expect(hasMessage(en, key)).toBe(true);
    expect(hasMessage(es, key)).toBe(true);
  }
});
