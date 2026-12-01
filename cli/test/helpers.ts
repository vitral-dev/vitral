import { cpSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import type { Stream } from "../src/report.ts";

/** A temporary project directory with the given files. `cleanup()` removes it. */
export function project(files: Record<string, string>): { root: string; cleanup: () => void } {
  const root = mkdtempSync(join(tmpdir(), "vitral-cli-test-"));
  for (const [path, text] of Object.entries(files)) {
    const full = join(root, path);
    mkdirSync(dirname(full), { recursive: true });
    writeFileSync(full, text);
  }
  return { root, cleanup: () => rmSync(root, { recursive: true, force: true }) };
}

const FIXTURE_MODULES = fileURLToPath(new URL("./fixtures/node_modules", import.meta.url));
const DEFINE = fileURLToPath(new URL("../src/define.ts", import.meta.url));

/**
 * A temporary project with the fixture packages installed (`node_modules/@acme/hello`, a component
 * package) and `@vitral-dev/cli/config` resolvable from them, as an installed CLI provides it.
 */
export function componentProject(files: Record<string, string>): { root: string; cleanup: () => void } {
  const p = project(files);
  cpSync(FIXTURE_MODULES, join(p.root, "node_modules"), { recursive: true });
  const cli = join(p.root, "node_modules/@vitral-dev/cli");
  mkdirSync(cli, { recursive: true });
  writeFileSync(
    join(cli, "package.json"),
    JSON.stringify({ name: "@vitral-dev/cli", type: "module", exports: { "./config": "./config.ts" } }),
  );
  writeFileSync(join(cli, "config.ts"), `export * from ${JSON.stringify(DEFINE)};\n`);
  return p;
}

/** The usual config: the fixture component, installed with `hello(options)`. */
export function helloConfig(options = ""): string {
  return `import { defineProject } from "@vitral-dev/cli/config";
import hello from "@acme/hello/component";

export default defineProject({ components: [hello(${options})] });
`;
}

/** A stream that keeps what was written. */
export function capture(isTTY = false): Stream & { text: () => string } {
  const chunks: string[] = [];
  return {
    isTTY,
    write(text: string) {
      chunks.push(text);
      return true;
    },
    text: () => chunks.join(""),
  };
}

/**
 * The app unit's script from a `POST /admin/deploy` or `POST /admin/codegen` body. Throws unless
 * the body is `{ units: [{ name: "app", js }] }` (the old `{ js }` body included).
 */
export function appUnitJs(body: string): string {
  const parsed = JSON.parse(body) as Record<string, unknown>;
  const units = parsed.units;
  if ("js" in parsed || !Array.isArray(units) || units.length !== 1) throw new Error(`not a units body: ${body.slice(0, 200)}`);
  const unit = units[0] as Record<string, unknown>;
  if (unit.name !== "app" || typeof unit.js !== "string") throw new Error(`not the app unit: ${body.slice(0, 200)}`);
  return unit.js;
}

/** A successful engine answer, as `POST /admin/deploy` returns it. */
export function engineBody(overrides: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    sha256: "ab".repeat(32),
    appliedAt: "2026-12-01T18:04:05.123+00:00",
    dataModel: "// dataModel\nexport type DataModel = { notes: { text: string } };\n",
    api: "// api\nexport type Api = { listNotes: unknown };\n",
    warnings: [],
    functions: [{ name: "listNotes", unit: "app", kind: "query", visibility: "public", access: "public" }],
    tables: ["notes"],
    ...overrides,
  };
}

export const NOTES = `defineTable("notes", { text: v.string() });

query("listNotes", {
  access: { public: "test fixture, open on purpose" },
  args: {},
  handler: async (ctx) => ctx.db.query("notes").where({ tenantId: "t" }).collect(),
});
`;
