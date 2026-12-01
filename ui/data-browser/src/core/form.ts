/**
 * Insert and edit forms built from catalog columns.
 *
 * Inline editors are the first-level scalars: one-line string, `id`, decimal
 * `number` / `int64`, boolean, and a literal (or a union of literals) select.
 * Arrays, objects, records, `any`, and other unions are JSON in the inspector.
 * Syntax only: JSON must parse, decimals must be decimals. The engine checks shape.
 *
 * The catalog does not send literal members yet. A `literal` or `union` column
 * becomes a select only when the caller passes `literals`. Otherwise a literal
 * is a text field and a union is JSON.
 *
 * `id` is omitted on insert (the engine assigns it) and read-only on edit.
 * `tenantId` is required and read-only. The screen prefills it from the active scope.
 */

import type { VKind } from "./contract";
import { jsonTextHasUnsafeInteger, wireNumber, type DecimalKind, type LiteralValue } from "./pending";

const TENANT_ID = /^[A-Za-z0-9_.-]{1,64}$/;

export interface FormColumn {
  name: string;
  kind: VKind;
  optional: boolean;
  refTable?: string;
  system?: boolean;
  vector?: boolean;
  literals?: readonly LiteralValue[];
  /** Long text is edited in the inspector. A one-line string stays inline. */
  multiline?: boolean;
}

export type FormSurface = "inline" | "inspector" | "none";
export type FormControl = "text" | "decimal" | "boolean" | "select" | "json" | "readonly" | "none";

export interface FormField {
  name: string;
  surface: FormSurface;
  control: FormControl;
  optional: boolean;
  required: boolean;
  immutable: boolean;
  vector: boolean;
  canUnset: boolean;
  refTable?: string;
  literals?: readonly LiteralValue[];
  numberKind?: DecimalKind;
}

export interface FormModel {
  table: string;
  mode: "insert" | "edit";
  fields: readonly FormField[];
}

export type FormValue = string | boolean | null;

export interface FormIssue {
  field: string;
  code: "required" | "json" | "number" | "int64" | "tenant" | "literal";
  messageKey: string;
}

export function buildForm(table: string, columns: readonly FormColumn[], mode: "insert" | "edit"): FormModel {
  const fields: FormField[] = [];
  for (const column of columns) {
    if (mode === "insert" && column.name === "id") continue;
    fields.push(fieldModel(column, mode));
  }
  return { table, mode, fields };
}

/**
 * `values` uses strings for text, decimals, and JSON. Booleans are booleans.
 * `null` or `""` means the field was left empty.
 * An optional empty JSON or decimal field is omitted, not an error.
 */
export function validateForm(model: FormModel, values: Readonly<Record<string, FormValue | undefined>>): FormIssue[] {
  const issues: FormIssue[] = [];
  for (const field of model.fields) {
    if (field.surface === "none" || field.control === "none") continue;
    const value = values[field.name];
    const empty = value === undefined || value === null || value === "";
    if (field.name === "tenantId") {
      if (empty || typeof value !== "string" || !TENANT_ID.test(value)) {
        issues.push({ field: field.name, code: "tenant", messageKey: "write.tenantInvalid" });
      }
      continue;
    }
    if (field.control === "readonly") {
      if (field.required && empty) issues.push({ field: field.name, code: "required", messageKey: "write.required" });
      continue;
    }
    if (field.control === "boolean") {
      if (empty && field.optional) continue;
      if (typeof value !== "boolean") issues.push({ field: field.name, code: "required", messageKey: "write.required" });
      continue;
    }
    if (field.control === "decimal") {
      if (empty && field.optional) continue;
      if (empty) {
        issues.push({ field: field.name, code: "required", messageKey: "write.required" });
        continue;
      }
      if (typeof value !== "string") {
        issues.push({ field: field.name, code: field.numberKind === "int64" ? "int64" : "number", messageKey: field.numberKind === "int64" ? "write.int64Invalid" : "write.numberInvalid" });
        continue;
      }
      const kind = field.numberKind ?? "number";
      if (wireNumber(value, kind) === null) {
        issues.push({
          field: field.name,
          code: kind === "int64" ? "int64" : "number",
          messageKey: kind === "int64" ? "write.int64Invalid" : "write.numberInvalid",
        });
      }
      continue;
    }
    if (field.control === "select") {
      if (empty && field.optional) continue;
      if (empty || !matchesSelect(field.literals ?? [], value)) {
        issues.push({ field: field.name, code: empty ? "required" : "literal", messageKey: empty ? "write.required" : "error.schema_violation" });
      }
      continue;
    }
    if (field.control === "json") {
      if (empty && field.optional) continue;
      if (empty || typeof value !== "string") {
        issues.push({ field: field.name, code: "required", messageKey: "write.required" });
        continue;
      }
      if (!parses(value) || jsonTextHasUnsafeInteger(value)) {
        issues.push({ field: field.name, code: "json", messageKey: "write.jsonInvalid" });
      }
      continue;
    }
    if (empty && field.required) issues.push({ field: field.name, code: "required", messageKey: "write.required" });
  }
  return issues;
}

function fieldModel(column: FormColumn, mode: "insert" | "edit"): FormField {
  const immutable = column.name === "id" || column.name === "tenantId" || column.system === true;
  const base = {
    name: column.name,
    optional: column.optional,
    immutable,
    vector: column.vector === true,
    refTable: column.refTable,
    literals: column.literals,
  };
  if (column.vector) {
    return { ...base, surface: "none", control: "none", required: false, canUnset: false };
  }
  if (column.name === "_doc" || column.name === "table") {
    return { ...base, surface: "none", control: "none", required: false, canUnset: false, immutable: true };
  }
  if (column.name === "id" || column.name === "tenantId") {
    return {
      ...base,
      surface: "inline",
      control: "readonly",
      required: column.name === "tenantId",
      canUnset: false,
      immutable: true,
    };
  }
  if (column.system) {
    return { ...base, surface: "none", control: "none", required: false, canUnset: false };
  }
  const scalars = scalarLiterals(column);
  if (scalars) {
    return {
      ...base,
      surface: "inline",
      control: "select",
      required: !column.optional,
      canUnset: column.optional,
      literals: scalars,
    };
  }
  if (column.kind === "boolean") {
    return { ...base, surface: "inline", control: "boolean", required: !column.optional, canUnset: column.optional };
  }
  if (column.kind === "number" || column.kind === "int64") {
    return {
      ...base,
      surface: "inline",
      control: "decimal",
      required: !column.optional,
      canUnset: column.optional,
      numberKind: column.kind,
    };
  }
  if (column.kind === "string" || column.kind === "id" || column.kind === "literal") {
    return {
      ...base,
      surface: column.multiline ? "inspector" : "inline",
      control: "text",
      required: !column.optional,
      canUnset: column.optional,
    };
  }
  if (column.kind === "null") {
    return { ...base, surface: "inspector", control: "readonly", required: false, canUnset: false };
  }
  return {
    ...base,
    surface: "inspector",
    control: "json",
    required: !column.optional,
    canUnset: column.optional,
  };
}

function scalarLiterals(column: FormColumn): readonly LiteralValue[] | null {
  if (!column.literals || column.literals.length === 0) return null;
  if (column.kind !== "literal" && column.kind !== "union") return null;
  if (column.literals.every((item) => item === null || ["string", "number", "boolean"].includes(typeof item))) {
    return column.literals;
  }
  return null;
}

function matchesSelect(literals: readonly LiteralValue[], value: FormValue | undefined): boolean {
  return literals.some((literal) => {
    if (literal === null) return value === null || value === "";
    if (typeof literal === "boolean") return value === literal || value === (literal ? "true" : "false");
    if (typeof literal === "number") {
      if (typeof value !== "string") return false;
      return wireNumber(value, Number.isSafeInteger(literal) ? "int64" : "number") === literal || wireNumber(value, "number") === literal;
    }
    return value === literal;
  });
}

function parses(text: string): boolean {
  try {
    JSON.parse(text);
    return true;
  } catch {
    return false;
  }
}
