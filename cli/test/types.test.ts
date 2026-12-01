import { afterEach, expect, test } from "bun:test";
import { readdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";

import { writeTypes } from "../src/types.ts";
import { engineBody, project } from "./helpers.ts";

const cleanups: (() => void)[] = [];
afterEach(() => {
  while (cleanups.length > 0) cleanups.pop()!();
});

test("the two .d.ts files are written from the engine answer, in a new directory", () => {
  const p = project({});
  cleanups.push(p.cleanup);
  const body = engineBody();
  const dir = join(p.root, "deep/generated");
  const written = writeTypes(dir, { dataModel: body.dataModel as string, api: body.api as string });
  expect(written).toEqual([join(dir, "dataModel.d.ts"), join(dir, "api.d.ts")]);
  expect(readFileSync(join(dir, "dataModel.d.ts"), "utf8")).toBe(body.dataModel as string);
  expect(readFileSync(join(dir, "api.d.ts"), "utf8")).toBe(body.api as string);
  expect(readdirSync(dir).sort()).toEqual(["api.d.ts", "dataModel.d.ts"]);
});

test("only those two files are overwritten; other files stay", () => {
  const p = project({ "generated/keep.ts": "export const keep = 1;\n", "generated/api.d.ts": "old" });
  cleanups.push(p.cleanup);
  const dir = join(p.root, "generated");
  writeFileSync(join(dir, "notes.md"), "mine");
  writeTypes(dir, { dataModel: "dm", api: "api" });
  expect(readdirSync(dir).sort()).toEqual(["api.d.ts", "dataModel.d.ts", "keep.ts", "notes.md"]);
  expect(readFileSync(join(dir, "api.d.ts"), "utf8")).toBe("api");
  expect(readFileSync(join(dir, "keep.ts"), "utf8")).toBe("export const keep = 1;\n");
});
