// What the orgs entry may import, and its catalogs.
import { expect, test } from "bun:test";
import { readdirSync, readFileSync, statSync } from "node:fs";
import { join, relative, resolve } from "node:path";
import en from "../../messages/en.json";
import es from "../../messages/es.json";
import { ORGS_ERROR_CODES } from "../../src/vitral/orgs";
import type { Messages } from "../../src/core/i18n";

const root = resolve(import.meta.dir, "../..");

function sources(dir: string): string[] {
  const out: string[] = [];
  for (const name of readdirSync(dir)) {
    const path = join(dir, name);
    if (statSync(path).isDirectory()) out.push(...sources(path));
    else if (/\.(ts|tsx)$/.test(name)) out.push(path);
  }
  return out;
}

function importsOf(text: string): string[] {
  return [...text.matchAll(/(?:import|export)\s[^;]*?from\s+["']([^"']+)["']|import\(\s*["']([^"']+)["']\s*\)/g)].map((m) => m[1] ?? m[2]);
}

const files = sources(join(root, "src"));

test("no source imports client/react or client/orgs/react (a second React)", () => {
  const bad: string[] = [];
  for (const file of files) {
    for (const spec of importsOf(readFileSync(file, "utf8"))) {
      if (/client\/react(\.tsx?)?$/.test(spec) || /client\/orgs\/react/.test(spec)) bad.push(`${relative(root, file)}: ${spec}`);
    }
  }
  expect(bad).toEqual([]);
});

test("only src/vitral/orgs.ts imports @vitral-dev/orgs; the orgs entry loads neither the auth client nor an adapter", () => {
  const reach: string[] = [];
  for (const file of files) {
    const rel = relative(root, file);
    for (const spec of importsOf(readFileSync(file, "utf8"))) {
      if (spec.includes("client/orgs") || /^@vitral-dev\/orgs(\/|$)/.test(spec)) reach.push(rel);
      if (rel.startsWith("src/orgs/")) expect(spec.includes("adapters/") || spec.includes("vitral/auth-client")).toBe(false);
      if (rel.startsWith("src/core/") || rel.startsWith("src/react/")) expect(spec.includes("orgs")).toBe(false);
    }
  }
  expect(reach).toEqual(["src/vitral/orgs.ts"]);
  expect(readFileSync(join(root, "src/orgs/index.ts"), "utf8").startsWith('"use client";')).toBe(true);
  // The core it re-exports has no React and no runtime import of the WebSocket client.
  for (const file of readdirSync(join(root, "../../client/orgs")).filter((f) => /\.ts$/.test(f) && !f.endsWith(".test.ts"))) {
    for (const spec of importsOf(readFileSync(join(root, "../../client/orgs", file), "utf8"))) {
      expect(spec.startsWith("react")).toBe(false);
    }
  }
  const pkg = JSON.parse(readFileSync(join(root, "package.json"), "utf8"));
  expect(pkg.exports["./orgs"]).toEqual({ types: "./dist/orgs/index.d.ts", default: "./dist/orgs/index.js" });
});

function flatten(messages: Messages, prefix = ""): Map<string, string> {
  const out = new Map<string, string>();
  for (const [key, value] of Object.entries(messages)) {
    const path = prefix ? `${prefix}.${key}` : key;
    if (typeof value === "string") out.set(path, value);
    else for (const [k, v] of flatten(value, path)) out.set(k, v);
  }
  return out;
}

test("every orgs error code has a message in both catalogs, and no extra ones", () => {
  for (const catalog of [en, es]) {
    const flat = flatten(catalog as Messages);
    for (const code of ORGS_ERROR_CODES) expect(flat.has(`orgs.errors.${code}`)).toBe(true);
    const extra = [...flat.keys()]
      .filter((k) => k.startsWith("orgs.errors."))
      .map((k) => k.slice("orgs.errors.".length))
      .filter((c) => !(ORGS_ERROR_CODES as readonly string[]).includes(c));
    expect(extra).toEqual([]);
    for (const role of ["owner", "admin", "member"]) expect(flat.has(`orgs.roles.${role}`)).toBe(true);
  }
});

test("every orgs key the forms use exists", () => {
  const text = ["forms", "members"].map((name) => readFileSync(join(root, `src/orgs/${name}.tsx`), "utf8")).join("\n");
  const used = [...text.matchAll(/t\("(orgs\.[a-zA-Z.]+)"/g)].map((m) => m[1]);
  expect(used.length).toBeGreaterThan(15);
  const flat = flatten(en as Messages);
  for (const key of used) expect(flat.has(key)).toBe(true);
});
