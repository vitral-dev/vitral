import { expect, test } from "bun:test";

import { formatSharedGlobal, sharedGlobals } from "../src/globals.ts";

test("a helper used across files without an import is reported at the first use", () => {
  const found = sharedGlobals([
    { file: "scenes/a.ts", source: "function helper() { return 1; }\nconst A_LIMIT = 3;\n" },
    {
      file: "scenes/b.ts",
      source: `// helper is mentioned in a comment\nconst s = "helper";\nquery("q", { handler: async () => helper() + A_LIMIT });\n`,
    },
  ]);
  expect(found).toEqual([
    { name: "helper", declaredIn: "scenes/a.ts", usedIn: "scenes/b.ts", line: 3 },
    { name: "A_LIMIT", declaredIn: "scenes/a.ts", usedIn: "scenes/b.ts", line: 3 },
  ]);
  expect(formatSharedGlobal(found[0]!)).toContain("export it from scenes/a.ts and import it");
});

test("imports, own declarations and property access are fine", () => {
  expect(
    sharedGlobals([
      { file: "a.ts", source: "export function helper() {}\nexport async function other() {}\n" },
      { file: "b.ts", source: 'import { helper, other as o } from "./a.ts";\nhelper(); o();\n' },
      { file: "c.ts", source: "function helper() {}\nhelper();\nctx.other();\nobj.helper;\n" },
    ]),
  ).toEqual([]);
});

test("the repo's scenes share no top-level names", async () => {
  const { readdirSync, readFileSync } = await import("node:fs");
  const dir = new URL("../../scenes/", import.meta.url);
  const entries = readdirSync(dir)
    .filter((name: string) => name.endsWith(".ts") && !name.endsWith(".d.ts"))
    .map((name: string) => ({ file: name, source: readFileSync(new URL(name, dir), "utf8") }));
  expect(entries.length).toBeGreaterThan(3);
  expect(sharedGlobals(entries)).toEqual([]);
});
