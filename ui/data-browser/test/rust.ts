import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";

const repo = join(import.meta.dir, "../../..");
const databrowsePath = join(repo, "src/databrowse.rs");
const sqlreadPath = join(repo, "src/sqlread.rs");
const writePath = join(repo, "src/databrowse_write.rs");

/** False in the vendored copy (`console/packages/data-browser`), which has no Rust sources. */
export function rustSourcesAvailable(): boolean {
  return existsSync(databrowsePath) && existsSync(sqlreadPath) && existsSync(writePath);
}

export function databrowseSource(): string {
  return readFileSync(databrowsePath, "utf8");
}

export function sqlreadSource(): string {
  return readFileSync(sqlreadPath, "utf8");
}

export function writeSource(): string {
  return readFileSync(writePath, "utf8");
}

/** serde `rename_all = "snake_case"` for the enums in this crate (no acronyms). */
export function snake(name: string): string {
  return name.replace(/[A-Z]/g, (letter, index) => (index === 0 ? letter.toLowerCase() : `_${letter.toLowerCase()}`));
}

export function rustEnum(source: string, name: string): string[] {
  const start = source.indexOf(`pub enum ${name}`);
  if (start < 0) throw new Error(`missing enum ${name}`);
  const body = sliceBraces(source, source.indexOf("{", start));
  const cleaned = stripRustNoise(body);
  const names: string[] = [];
  for (const line of cleaned.split("\n")) {
    const match = line.match(/^\s*([A-Z][A-Za-z0-9]*)\s*,?\s*$/);
    if (match?.[1]) names.push(snake(match[1]));
  }
  if (names.length === 0) throw new Error(`no variants in ${name}`);
  return names;
}

/** Drop attributes and line or block comments so a variant with either still counts. */
function stripRustNoise(source: string): string {
  let text = stripAttributes(source);
  text = stripComments(text);
  return text;
}

function stripAttributes(source: string): string {
  let out = "";
  for (let i = 0; i < source.length; i += 1) {
    if (source[i] === "#" && source[i + 1] === "[") {
      let depth = 0;
      for (; i < source.length; i += 1) {
        const ch = source[i];
        if (ch === "[") depth += 1;
        else if (ch === "]") {
          depth -= 1;
          if (depth === 0) break;
        }
      }
      continue;
    }
    out += source[i] ?? "";
  }
  return out;
}

function stripComments(source: string): string {
  let out = "";
  for (let i = 0; i < source.length; i += 1) {
    if (source.startsWith("//", i)) {
      const nl = source.indexOf("\n", i);
      if (nl < 0) break;
      i = nl - 1;
      continue;
    }
    if (source.startsWith("/*", i)) {
      const end = source.indexOf("*/", i + 2);
      i = end < 0 ? source.length : end + 1;
      continue;
    }
    out += source[i] ?? "";
  }
  return out;
}

export function rustFilterOps(source: string): Record<string, string[]> {
  const body = fnBody(source, "filter_ops");
  const out: Record<string, string[]> = {};
  for (const match of body.matchAll(/SqlType::([A-Za-z0-9]+)\s*=>\s*&\[([\s\S]*?)\]/g)) {
    const sql = match[1];
    const list = match[2];
    if (!sql || list === undefined) continue;
    out[snake(sql)] = [...list.matchAll(/FilterOp::([A-Za-z0-9]+)/g)].map((item) => snake(item[1] ?? ""));
  }
  if (Object.keys(out).length === 0) throw new Error("filter_ops table not found");
  return out;
}

export function rustHttpStatus(source: string): Record<string, number> {
  const parts = fnBody(source, "http_status").split("=>");
  const map: Record<string, number> = {};
  for (let i = 0; i < parts.length - 1; i += 1) {
    const status = parts[i + 1]?.match(/^\s*(\d+)/);
    if (!status?.[1]) throw new Error(`http_status arm ${i} has no code`);
    const code = Number(status[1]);
    for (const match of parts[i]?.matchAll(/Self::([A-Za-z0-9]+)/g) ?? []) {
      if (match[1]) map[snake(match[1])] = code;
    }
  }
  if (Object.keys(map).length === 0) throw new Error("http_status parsed nothing");
  return map;
}

export function rustConst(source: string, name: string): number {
  const match = source.match(new RegExp(`(?:pub )?const ${name}\\s*:[^=]*=\\s*([^;]+);`));
  if (!match?.[1]) throw new Error(`missing const ${name}`);
  return rustInt(match[1]);
}

export function rustPageSizes(source: string): number[] {
  const match = source.match(/pub const PAGE_SIZES\s*:[^=]*=\s*\[([^\]]+)\]/);
  if (!match?.[1]) throw new Error("missing PAGE_SIZES");
  return match[1].split(",").map((part) => rustInt(part));
}

export function rustInt(expr: string): number {
  const clean = expr.trim().replace(/_/g, "").replace(/\s+/g, "");
  if (!/^[\d*+]+$/.test(clean)) throw new Error(`not an int expr: ${expr}`);
  let total = 0;
  for (const term of clean.split("+")) {
    let product = 1;
    if (term === "") throw new Error(expr);
    for (const factor of term.split("*")) {
      if (!/^\d+$/.test(factor)) throw new Error(expr);
      product *= Number(factor);
    }
    total += product;
  }
  return total;
}

function fnBody(source: string, name: string): string {
  const start = source.indexOf(`pub fn ${name}`);
  if (start < 0) throw new Error(`missing fn ${name}`);
  return sliceBraces(source, source.indexOf("{", start));
}

function sliceBraces(source: string, open: number): string {
  if (source[open] !== "{") throw new Error("expected {");
  let depth = 0;
  for (let i = open; i < source.length; i += 1) {
    const ch = source[i];
    if (ch === "{") depth += 1;
    else if (ch === "}") {
      depth -= 1;
      if (depth === 0) return source.slice(open + 1, i);
    }
  }
  throw new Error("unclosed brace");
}
