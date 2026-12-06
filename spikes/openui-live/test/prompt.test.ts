import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { CATALOG } from "../src/catalog";
import { library } from "../src/library";
import { buildSystemPrompt, promptLibrary, promptOptions } from "../src/prompt";
import { DEFINITIONS } from "../src/schemas";

const prompt = buildSystemPrompt();

describe("system prompt", () => {
  test("names every catalog query, argument and column", () => {
    for (const query of CATALOG) {
      expect(prompt).toContain(query.fn);
      for (const arg of query.args) expect(prompt).toContain(arg.name);
      for (const column of query.columns) expect(prompt).toContain(column.name);
      for (const value of query.args.flatMap((arg) => arg.allowed ?? [])) expect(prompt).toContain(`"${value}"`);
    }
  });

  test("names every component of the library", () => {
    const names = Object.keys(library.components);
    expect(names.sort()).toEqual(DEFINITIONS.map((definition) => definition.name).sort());
    for (const name of names) expect(prompt).toContain(`${name}(`);
  });

  test("is the same prompt from the library the page renders with", () => {
    expect(library.prompt(promptOptions)).toBe(promptLibrary.prompt(promptOptions));
  });

  test("does not turn on OpenUI's own Query and Mutation", () => {
    expect(prompt).not.toContain("## Query");
    expect(prompt).not.toContain("## Mutation");
    expect(prompt).not.toContain("@Run");
  });

  test("tells the model the rules of the app", () => {
    expect(prompt).toContain("Never write a tenant id");
    expect(prompt).toContain("The screen only reads.");
  });

  test("holds nothing that looks like a secret", () => {
    const secrets = [/sk-[A-Za-z0-9_-]{8,}/, /vtk_/i, /bearer\s/i, /eyJ[A-Za-z0-9_-]{10,}/, /api[_-]?key/i, /LLM_/, /password/i, /VITRAL_/];
    for (const pattern of secrets) expect(prompt).not.toMatch(pattern);
  });

  test("matches prompt.snapshot.txt (regenerate with `npm run prompt:snapshot`)", () => {
    const snapshot = readFileSync(fileURLToPath(new URL("../prompt.snapshot.txt", import.meta.url)), "utf8");
    expect(`${prompt}\n`).toBe(snapshot);
  });
});
