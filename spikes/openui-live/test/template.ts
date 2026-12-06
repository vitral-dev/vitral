// Reads templates/crm/scenes/crm.ts as text, so the catalog and the fixtures are checked against the
// file they stand for. The file is not imported: it runs inside the engine, with globals it declares.
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

const source = readFileSync(fileURLToPath(new URL("../../../templates/crm/scenes/crm.ts", import.meta.url)), "utf8");

/** The names of every `query("...")` of the template. */
export function queryNames(): string[] {
  return [...source.matchAll(/^query\("(\w+)"/gm)].map((match) => match[1]!);
}

/** `CRM_STAGES`. */
export function stages(): string[] {
  const list = /const CRM_STAGES = \[([^\]]*)\]/.exec(source)?.[1];
  if (list === undefined) throw new Error("CRM_STAGES not found in the template");
  return [...list.matchAll(/"([^"]+)"/g)].map((match) => match[1]!);
}

/** A `const NAME = <number>;` of the template. */
export function numberConstant(name: string): number {
  const value = new RegExp(`const ${name} = (\\d+);`).exec(source)?.[1];
  if (value === undefined) throw new Error(`${name} not found in the template`);
  return Number(value);
}

/** The fields `defineTable` gives a table (the engine adds `id` and `tenantId`). */
export function tableFields(table: string): string[] {
  const start = source.indexOf(`defineTable("${table}"`);
  if (start === -1) throw new Error(`table ${table} not found in the template`);
  const block = source.slice(start, source.indexOf("});", start));
  return [...block.matchAll(/(\w+):\s*(?:v\.|crm)/g)].map((match) => match[1]!);
}

/** The argument names of `query("fn", { args: { ... } })`. */
export function queryArgs(fn: string): string[] {
  const start = source.indexOf(`query("${fn}"`);
  if (start === -1) throw new Error(`query ${fn} not found in the template`);
  const block = source.slice(start, source.indexOf("access:", start));
  return [...block.matchAll(/(\w+):\s*v\./g)].map((match) => match[1]!);
}
