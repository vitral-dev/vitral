import { expect, test } from "bun:test";

import { isRelevant } from "../src/watch.ts";

test("only source files trigger a deploy", () => {
  const root = "/app/scenes";
  for (const file of ["notes.ts", "lib/util.ts", "lib/deep/x.js", "a.mts", null]) {
    expect(isRelevant(file, root)).toBe(true);
  }
  for (const file of [
    "vitral.d.ts",
    "lib/types.d.ts",
    "README.md",
    "notes.ts~",
    ".notes.ts.swp",
    ".#notes.ts",
    "#notes.ts#",
    "4913",
    "node_modules/x/index.js",
    "generated/api.ts",
    ".cache/x.ts",
    "auth.config.json",
  ]) {
    expect(isRelevant(file, root)).toBe(false);
  }
  // A generated directory inside the scenes tree under another name is ignored too.
  expect(isRelevant("types/out.ts", root, "/app/scenes/types")).toBe(false);
  expect(isRelevant("types/out.ts", root, "/app/generated")).toBe(true);
});
