import { afterEach, describe, expect, test } from "bun:test";
import { join } from "node:path";
import vm from "node:vm";

import {
  BundleError,
  bundleEntry,
  bundleScenes,
  formatBundleMessage,
  hasNodeDirective,
  MAX_BUNDLE_BYTES,
  sceneEntries,
} from "../src/bundle.ts";
import { NOTES, project } from "./helpers.ts";

const cleanups: (() => void)[] = [];
afterEach(() => {
  while (cleanups.length > 0) cleanups.pop()!();
});

function tree(files: Record<string, string>): string {
  const p = project(files);
  cleanups.push(p.cleanup);
  return p.root;
}

/** Evaluates the bundle as the engine does (a plain script) with recording registration globals. */
function evaluate(js: string): { calls: [string, string][] } {
  const calls: [string, string][] = [];
  const record = (kind: string) => (name: string) => {
    calls.push([kind, name]);
  };
  const context = vm.createContext({
    query: record("query"),
    mutation: record("mutation"),
    internalQuery: record("internalQuery"),
    internalMutation: record("internalMutation"),
    internalAction: record("internalAction"),
    httpAction: (def: { path: string }) => calls.push(["httpAction", def.path]),
    defineTable: record("defineTable"),
    index: (table: string, name: string) => calls.push(["index", `${table}.${name}`]),
    v: { string: () => "string", number: () => "number", optional: (x: unknown) => x },
  });
  new vm.Script(js).runInContext(context);
  return { calls };
}

async function expectBundleError(promise: Promise<unknown>): Promise<BundleError> {
  try {
    await promise;
  } catch (err) {
    expect(err).toBeInstanceOf(BundleError);
    return err as BundleError;
  }
  throw new Error("expected a BundleError");
}

describe("bundleScenes", () => {
  test("relative imports, including a subfolder, end up in one script that registers everything", async () => {
    const root = tree({
      "scenes/notes.ts": `import { normalize } from "./lib/text.ts";
import { NOTES_TABLE } from "./lib/tables";
defineTable(NOTES_TABLE, { text: v.string() });
query("listNotes", {
  access: "member",
  args: { q: v.string() },
  handler: async (_ctx: unknown, args: { q: string }): Promise<string> => normalize(args.q),
});
`,
      "scenes/lib/text.ts": `export function normalize(text: string): string {
  return text.trim().toLowerCase();
}
internalMutation("libInternal", { args: {}, handler: async () => null });
`,
      "scenes/lib/tables.ts": `export const NOTES_TABLE: string = "notes";\n`,
      "scenes/board.ts": `interface Card { id: string }
mutation("addCard", { access: "member", args: {}, handler: async (): Promise<Card | null> => null });
`,
      "scenes/vitral.d.ts": `declare function query(name: string, def: unknown): void;\n`,
      "scenes/types.d.ts": `declare const nope: number;\n`,
    });
    const bundle = await bundleScenes("scenes", root);
    // A script, not a module: no import/export left, and no TypeScript.
    expect(bundle.js).not.toMatch(/^\s*(import|export)\b/m);
    expect(bundle.js).not.toContain("interface Card");
    expect(bundle.js).not.toContain(": Promise<");
    // The helper of the subfolder is inlined.
    expect(bundle.js).toContain("function normalize(text)");
    expect(bundle.js).toContain('"notes"');
    expect(bundle.bytes).toBe(Buffer.byteLength(bundle.js));
    // Entries: top-level .ts only, sorted, no .d.ts.
    expect(bundle.entries).toEqual([join(root, "scenes/board.ts"), join(root, "scenes/notes.ts")]);
    expect([...bundle.inputs].sort()).toEqual(
      ["scenes/board.ts", "scenes/lib/tables.ts", "scenes/lib/text.ts", "scenes/notes.ts"].map((p) => join(root, p)),
    );
    // The top-level registrations run when the script is evaluated, in file order.
    expect(evaluate(bundle.js).calls).toEqual([
      ["mutation", "addCard"],
      ["internalMutation", "libInternal"],
      ["defineTable", "notes"],
      ["query", "listNotes"],
    ]);
  });

  test("files that only touch globals keep working (one file per scene, like the engine loader)", async () => {
    const root = tree({ "scenes/notes.ts": NOTES, "scenes/hello.ts": `query("hello", { access: "member", args: {}, handler: async () => "hi" });\n` });
    const bundle = await bundleScenes(join(root, "scenes"), root);
    expect(evaluate(bundle.js).calls).toEqual([
      ["query", "hello"],
      ["defineTable", "notes"],
      ["query", "listNotes"],
    ]);
  });

  test("a bare npm specifier fails before deploy, naming the specifier and the file", async () => {
    const root = tree({
      "scenes/ok.ts": NOTES,
      "scenes/lib/uses-npm.ts": `\nimport { z } from "zod";\nexport const schema = z;\n`,
      "scenes/main.ts": `import { schema } from "./lib/uses-npm.ts";\nquery("x", { access: "member", args: {}, handler: async () => String(schema) });\n`,
    });
    const err = await expectBundleError(bundleScenes("scenes", root));
    expect(err.messages).toHaveLength(1);
    const [message] = err.messages;
    expect(message!.text).toContain('cannot import "zod"');
    expect(message!.text).toContain("npm packages");
    expect(message!.text).toContain("not supported yet");
    expect(message!.file).toBe("scenes/lib/uses-npm.ts");
    expect(message!.line).toBe(2);
    const shown = formatBundleMessage(message!);
    expect(shown).toStartWith("scenes/lib/uses-npm.ts:2:19: error: cannot import \"zod\"");
    expect(shown).toContain('import { z } from "zod";');
  });

  test("Node built-ins are refused too", async () => {
    const root = tree({ "scenes/a.ts": `import { readFileSync } from "node:fs";\nexport const r = readFileSync;\n` });
    const err = await expectBundleError(bundleScenes("scenes", root));
    expect(err.messages[0]!.text).toContain('cannot import "node:fs"');
  });

  test("a syntax error points at the source file and line", async () => {
    const root = tree({ "scenes/a.ts": NOTES, "scenes/broken.ts": `const ok = 1;\n\nconst = ;\n` });
    const err = await expectBundleError(bundleScenes("scenes", root));
    expect(err.messages[0]!.file).toBe("scenes/broken.ts");
    expect(err.messages[0]!.line).toBe(3);
  });

  test("a missing relative import names the importing file", async () => {
    const root = tree({ "scenes/a.ts": `import "./nope.ts";\n` });
    const err = await expectBundleError(bundleScenes("scenes", root));
    expect(err.messages[0]!.file).toBe("scenes/a.ts");
    expect(err.messages[0]!.text).toContain("./nope.ts");
  });

  test("an empty or missing scenes directory fails clearly", async () => {
    const root = tree({ "scenes/vitral.d.ts": "declare const x: number;\n", "scenes/lib/a.ts": NOTES });
    expect(() => sceneEntries(join(root, "scenes"))).toThrow(/no scenes in .*scenes/);
    await expectBundleError(bundleScenes("scenes", root));
    expect(() => sceneEntries(join(root, "missing"))).toThrow(/scenes directory not found/);
  });

  test("a bundle over the engine limit fails locally", async () => {
    const big = "x".repeat(MAX_BUNDLE_BYTES);
    const root = tree({ "scenes/big.ts": `query("big", { access: "member", args: {}, handler: async () => ${JSON.stringify(big)} });\n` });
    const err = await expectBundleError(bundleScenes("scenes", root));
    expect(err.message).toMatch(/bundle too large: \d+ bytes \(the engine accepts up to 2097152 bytes of JS\)/);
  });

  test("the repo's reference scenes bundle into one script", async () => {
    const repo = new URL("../../", import.meta.url).pathname;
    const bundle = await bundleScenes("scenes", repo);
    expect(bundle.js).not.toMatch(/^\s*(import|export)\b/m);
    for (const name of ["listTasks", "memberAdd"]) expect(bundle.js).toContain(`"${name}"`);
    expect(bundle.node).toBeUndefined();
  });
});

describe('"use node" files', () => {
  const MAIL = `// Sends mail.
"use node";
import { basename } from "node:path";
import { greet } from "dep";
export const sendMail = { args: {}, access: "user", handler: async (_ctx: unknown, args: { to: string }) => greet(basename(args.to)) };
`;
  const DEP = {
    "node_modules/dep/package.json": JSON.stringify({ name: "dep", version: "1.0.0", main: "index.js" }),
    "node_modules/dep/index.js": 'exports.greet = (name) => "hello " + name;\n',
  };

  test("the directive is the first statement; comments may come before it", () => {
    for (const ok of ['"use node";', "'use node'", '"use node"\nexport const a = 1;', '// c\n/* d */\n  "use node";\n']) {
      expect(hasNodeDirective(ok)).toBe(true);
    }
    for (const no of ["", 'const a = "use node";', 'export {};\n"use node";', '"use web";', '"use nodes";', "/* open"]) {
      expect(hasNodeDirective(no)).toBe(false);
    }
  });

  test("they are bundled apart, as an ES module for Node with the npm packages inside", async () => {
    const root = tree({ "scenes/notes.ts": NOTES, "scenes/mail.ts": MAIL, ...DEP });
    const bundle = await bundleScenes("scenes", root);
    // The strict script is the other files alone: no import or export, nothing of the Node file.
    expect(bundle.entries.map((file) => file.split("/").at(-1))).toEqual(["notes.ts"]);
    expect(bundle.js).not.toContain("sendMail");
    expect(evaluate(bundle.js).calls.length).toBeGreaterThan(0);
    // The module exports the actions, keeps `node:*` external and has `dep` bundled in.
    const node = bundle.node!;
    expect(node.entries.map((file) => file.split("/").at(-1))).toEqual(["mail.ts"]);
    expect(node.js).toMatch(/export\s*\{[^}]*sendMail/);
    expect(node.js).toContain('from "node:path"');
    expect(node.js).toContain("hello ");
    expect(node.js).not.toMatch(/from "dep"/);
    expect(node.bytes).toBe(Buffer.byteLength(node.js));
    // Watch and lint see the project's files, not the packages.
    expect(bundle.inputs.some((file) => file.endsWith("mail.ts"))).toBe(true);
    expect(bundle.inputs.some((file) => file.includes("node_modules"))).toBe(false);
  });

  test("the module loads in Node and exports what was written", async () => {
    const root = tree({ "scenes/mail.ts": MAIL, ...DEP });
    const bundle = await bundleScenes("scenes", root);
    const file = join(root, "mail.mjs");
    await Bun.write(file, bundle.node!.js);
    const mod = (await import(file)) as { sendMail: { handler: (ctx: unknown, args: { to: string }) => Promise<string> } };
    expect(await mod.sendMail.handler({}, { to: "/a/b/ada" })).toBe("hello ada");
  });

  test("a file without the directive cannot import one: the error names the file and the line", async () => {
    const root = tree({
      "scenes/mail.ts": MAIL,
      "scenes/notes.ts": `${NOTES}\n`,
      "scenes/other.ts": `// uses the mailer\nimport { sendMail } from "./mail.ts";\nquery("q", { access: "user", args: {}, handler: async () => sendMail });\n`,
      ...DEP,
    });
    const err = await expectBundleError(bundleScenes("scenes", root));
    const [message] = err.messages;
    expect(message!.file!.endsWith("other.ts")).toBe(true);
    expect(message!.line).toBe(2);
    expect(message!.text).toContain("use node");
    expect(formatBundleMessage(message!)).toContain("other.ts:2:");
  });

  test("two Node files cannot export the same name, and none can export default", async () => {
    const action = (text: string) => `"use node";\nexport const ${text} = { args: {}, access: "user", handler: async () => 1 };\n`;
    const same = tree({ "scenes/a.ts": action("send"), "scenes/b.ts": action("send") });
    const dup = await expectBundleError(bundleScenes("scenes", same));
    expect(dup.messages[0]!.text).toContain('"send" is exported by both');
    expect(dup.messages[0]!.text).toContain("a.ts");
    expect(dup.messages[0]!.text).toContain("b.ts");
    const dflt = tree({ "scenes/a.ts": `"use node";\nexport default { args: {}, access: "user", handler: async () => 1 };\n` });
    const err = await expectBundleError(bundleScenes("scenes", dflt));
    expect(err.messages[0]!.text).toContain("export default");
    expect(err.messages[0]!.file!.endsWith("a.ts")).toBe(true);
    // Different names in several files are fine.
    const fine = tree({ "scenes/a.ts": action("send"), "scenes/b.ts": action("receive") });
    expect((await bundleScenes("scenes", fine)).node!.entries).toHaveLength(2);
  });

  test("a component's server entry cannot be a Node file or import one", async () => {
    const root = tree({
      "comp/server.ts": MAIL,
      "comp/main.ts": `import { sendMail } from "./mail.ts";\nquery("q", { access: "user", args: {}, handler: async () => sendMail });\n`,
      "comp/mail.ts": `"use node";\nexport const sendMail = { args: {}, access: "user", handler: async () => 1 };\n`,
      "comp/plain.ts": NOTES,
      ...DEP,
    });
    const label = 'component "mail": ';
    const entry = await expectBundleError(bundleEntry("comp/server.ts", root, label));
    expect(entry.message).toContain(label);
    expect(entry.messages[0]!.text).toContain("use node");
    expect(entry.messages[0]!.file).toBe(join("comp", "server.ts"));
    const imports = await expectBundleError(bundleEntry("comp/main.ts", root, label));
    expect(imports.messages[0]!.file!.endsWith("main.ts")).toBe(true);
    expect(imports.messages[0]!.line).toBe(1);
    expect(imports.messages[0]!.text).toContain("use node");
    // A plain entry is bundled as before.
    expect((await bundleEntry("comp/plain.ts", root, label)).node).toBeUndefined();
  });

  test("npm packages are still refused in the strict script, with or without a Node file", async () => {
    // The import is used: esbuild drops an unused import from a TypeScript file before it resolves it.
    const notes = `import { greet } from "dep";\nexport const hello = greet;\n${NOTES}`;
    for (const files of [{ "scenes/notes.ts": notes, "scenes/mail.ts": MAIL }, { "scenes/notes.ts": notes }]) {
      const root = tree({ ...files, ...DEP });
      const err = await expectBundleError(bundleScenes("scenes", root));
      expect(err.messages[0]!.text).toContain('cannot import "dep"');
      expect(err.messages[0]!.file!.endsWith("notes.ts")).toBe(true);
    }
  });
});
