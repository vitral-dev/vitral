import { readFileSync } from "node:fs";
import { join } from "node:path";
import { expect, test } from "bun:test";
import { buildForm, parseTablesResponse, validateForm, type FormColumn } from "../src/core";

const tables = parseTablesResponse(JSON.parse(readFileSync(join(import.meta.dir, "../contract/fixtures/tables-response.json"), "utf8")));
if (!tables) throw new Error("tables fixture did not parse");
const deals = tables.tables.find((table) => table.name === "deals");
if (!deals) throw new Error("deals missing");

const columns: FormColumn[] = deals.columns.map((column) => ({
  name: column.name,
  kind: column.kind,
  optional: column.optional,
  system: column.system,
  refTable: column.refTable,
}));

const withStatus: FormColumn[] = [...columns, { name: "status", kind: "union", optional: false, literals: ["open", "lost"] }];

function field(name: string, mode: "insert" | "edit" = "insert") {
  const model = buildForm("deals", mode === "insert" ? withStatus : columns, mode);
  return model.fields.find((item) => item.name === name);
}

test("the deals catalog builds an insert form and an edit form", () => {
  const insert = buildForm("deals", withStatus, "insert");
  expect(insert.fields.map((item) => item.name)).not.toContain("id");
  expect(field("title")).toMatchObject({ surface: "inline", control: "text", required: true, canUnset: false });
  expect(field("amount")).toMatchObject({ surface: "inline", control: "decimal", numberKind: "number", required: true });
  expect(field("open")).toMatchObject({ surface: "inline", control: "boolean", required: true });
  expect(field("ownerId")).toMatchObject({ surface: "inline", control: "text", refTable: "users", required: true });
  expect(field("meta")).toMatchObject({ surface: "inspector", control: "json", optional: true, required: false });
  expect(field("tenantId")).toMatchObject({ control: "readonly", required: true, immutable: true });
  expect(field("_doc")).toMatchObject({ surface: "none", control: "none" });
  expect(field("status")).toMatchObject({ surface: "inline", control: "select", literals: ["open", "lost"] });
  expect(field("id", "edit")).toMatchObject({ control: "readonly", immutable: true, required: false, canUnset: false });
  const optionalRef = buildForm("deals", [{ name: "ownerId", kind: "id", optional: true, refTable: "users" }], "edit");
  expect(optionalRef.fields[0]).toMatchObject({ control: "text", optional: true, canUnset: true });
  const optionalLiteral = buildForm("deals", [{ name: "tag", kind: "literal", optional: true, literals: ["a", "b"] }], "edit");
  expect(optionalLiteral.fields[0]).toMatchObject({ control: "select", optional: true, canUnset: true });
  const bareLiteral = buildForm("deals", [{ name: "tag", kind: "literal", optional: true }], "edit");
  expect(bareLiteral.fields[0]).toMatchObject({ control: "text", optional: true, canUnset: true });
  const vector = buildForm("deals", [{ name: "embedding", kind: "array", optional: true, vector: true }], "edit");
  expect(vector.fields[0]).toMatchObject({ surface: "none", control: "none", vector: true });
});

test("validation is syntax only", () => {
  const model = buildForm("deals", withStatus, "insert");
  const valid = {
    tenantId: "acme",
    title: "new",
    amount: "1.50",
    open: true as const,
    ownerId: "user-1",
    status: "open",
    meta: '{"note":"ok"}',
  };
  expect(validateForm(model, valid)).toEqual([]);
  expect(validateForm(model, { ...valid, meta: "{" })).toEqual([{ field: "meta", code: "json", messageKey: "write.jsonInvalid" }]);
  expect(validateForm(model, { ...valid, amount: "12.3.4" })).toEqual([
    { field: "amount", code: "number", messageKey: "write.numberInvalid" },
  ]);
  expect(validateForm(model, { ...valid, amount: "9007199254740993" })).toEqual([
    { field: "amount", code: "number", messageKey: "write.numberInvalid" },
  ]);
  expect(validateForm(model, { ...valid, tenantId: "" })).toEqual([{ field: "tenantId", code: "tenant", messageKey: "write.tenantInvalid" }]);
  expect(validateForm(model, { ...valid, tenantId: "has space" })).toEqual([
    { field: "tenantId", code: "tenant", messageKey: "write.tenantInvalid" },
  ]);
  expect(validateForm(model, { ...valid, title: "" })).toEqual([{ field: "title", code: "required", messageKey: "write.required" }]);
  expect(validateForm(model, { ...valid, status: "nope" })).toEqual([
    { field: "status", code: "literal", messageKey: "error.schema_violation" },
  ]);
  expect(validateForm(model, { ...valid, meta: "" })).toEqual([]);
  const count = buildForm("deals", [{ name: "count", kind: "int64", optional: false }], "insert");
  expect(validateForm(count, { count: "1.5" })).toEqual([{ field: "count", code: "int64", messageKey: "write.int64Invalid" }]);
  expect(validateForm(count, { count: "9007199254740991" })).toEqual([]);
});
