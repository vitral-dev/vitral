import { describe, expect, test } from "bun:test";
import { readdirSync, readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

import { type Finding, formatFinding, lintSource, reasonOk } from "../src/lint.ts";

function lint(source: string): Finding[] {
  return lintSource("t.ts", source);
}

const CUSTOM = 'access: { custom: "lint test" }';

describe("reasonOk", () => {
  test("needs at least 8 letters or digits, Unicode-aware", () => {
    expect(reasonOk("ok")).toBe(false);
    expect(reasonOk("— - : ok !!")).toBe(false);
    expect(reasonOk("abcdefg")).toBe(false);
    expect(reasonOk("abcdefgh")).toBe(true);
    expect(reasonOk("catálogo")).toBe(true);
    expect(reasonOk("1234 5678")).toBe(true);
    expect(reasonOk("日本語のテキスト")).toBe(true);
  });
});

describe("lintSource", () => {
  test("recognizes a quoted access key", () => {
    for (const key of ['"access"', "'access'"]) {
      const src = `query("q", { ${key}: "member", args: { tenantId: v.string() }, handler: async () => 1 });`;
      expect(lint(src)).toEqual([]);
    }
    expect(
      lint(`query("q", { "access": { custom: "lint test" }, args: { tenantId: v.string() }, handler: async () => 1 });`),
    ).toHaveLength(1);
    expect(
      lint(`query("q", { "accessory": "member", args: { tenantId: v.string() }, handler: async () => 1 });`),
    ).toHaveLength(1);
  });

  test("flags a custom query with tenantId and no requireMember, with file and line", () => {
    const found = lint(`query("listTasks", { ${CUSTOM},
  args: { tenantId: v.string() },
  handler: async (ctx, args) => ctx.db.query("tasks").where({ tenantId: args.tenantId }).list(),
});`);
    expect(found).toHaveLength(1);
    expect([found[0]!.kind, found[0]!.name, found[0]!.line]).toEqual(["query", "listTasks", 1]);
    expect(formatFinding(found[0]!).startsWith('t.ts:1: query "listTasks": ')).toBe(true);
    expect(found[0]!.file).toBe("t.ts");
  });

  test("reports the line of the definition, not of the file start", () => {
    const found = lintSource(
      "scenes/x.ts",
      `// header\n\n/* block\n   comment */\nconst s = "a\\nb";\n\nquery("late", { args: {}, handler: async () => 1 });`,
    );
    expect(found).toHaveLength(1);
    expect(found[0]!.line).toBe(7);
    expect(formatFinding(found[0]!)).toBe(`scenes/x.ts:7: query "late": ${found[0]!.message}`);
  });

  test("flags a mutation with a quoted tenantId key", () => {
    const found = lint(`mutation('addTask', { ${CUSTOM},
  args: { "tenantId": v.string(), title: v.string() },
  handler: async (ctx, args) => { await ctx.db.insert("tasks", args); },
});`);
    expect(found).toHaveLength(1);
    expect([found[0]!.kind, found[0]!.name]).toEqual(["mutation", "addTask"]);
  });

  test("passes with requireMember", () => {
    const found = lint(`query("listTasks", { ${CUSTOM},
  args: { tenantId: v.string() },
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId);
    return [];
  },
});
mutation("addTask", { ${CUSTOM},
  args: { tenantId: v.string() },
  handler: async (ctx, { tenantId }) => {
    await ctx.auth.requireMember(tenantId, { role: "admin" });
  },
});`);
    expect(found).toEqual([]);
  });

  test("passes with the vitral:public marker and its reason", () => {
    expect(
      lint(`// vitral:public — open catalog, no customer data
query("catalog", { ${CUSTOM},
  args: { tenantId: v.string() },
  handler: async (ctx, args) => [],
});`),
    ).toEqual([]);
    expect(
      lint(`mutation("ping", { ${CUSTOM},
  // vitral:public — the mutation only counts anonymous visits
  args: { tenantId: v.string() },
  handler: async (ctx, args) => {},
});`),
    ).toEqual([]);
    expect(
      lint(`/* long note
   vitral:public — called without a session from the landing page */
query("hits", { ${CUSTOM}, args: { tenantId: v.string() }, handler: async () => 1 });`),
    ).toEqual([]);
  });

  test("the marker counts on any line of the attached comment block", () => {
    for (const head of [
      "// Explains something long.\n// vitral:public — open to everyone by design\n// And another line.\n",
      "// vitral:public — open to everyone by design\n// Explains something long.\n// And more.\n",
      "// Explains something long.\n// And more.\n// vitral:public — open to everyone by design\n",
    ]) {
      const found = lint(
        `${head}query("q", { ${CUSTOM}, args: { tenantId: v.string() }, handler: async () => 1 });`,
      );
      expect(found).toEqual([]);
    }
  });

  test("a marker without a reason is a finding", () => {
    for (const comment of ["// vitral:public", "// vitral:public — ok", "// vitral:public -"]) {
      const found = lint(
        `${comment}\nquery("q", { ${CUSTOM}, args: { tenantId: v.string() }, handler: async () => 1 });`,
      );
      expect(found).toHaveLength(1);
      expect(found[0]!.message).toContain("needs a reason of at least 8 letters or digits");
    }
  });

  test("the marker of another definition does not count", () => {
    const found = lint(`// vitral:public — the first one is public
query("a", { ${CUSTOM}, args: { tenantId: v.string() }, handler: async () => 1 });

query("b", { ${CUSTOM}, args: { tenantId: v.string() }, handler: async () => 2 });`);
    expect(found).toHaveLength(1);
    expect(found[0]!.name).toBe("b");
  });

  test("ignores internal functions", () => {
    const found = lint(`internalQuery("a", { args: { tenantId: v.string() }, handler: async () => 1 });
internalMutation("b", { args: { tenantId: v.string() }, handler: async () => 1 });
internalAction("c", { args: { tenantId: v.string() }, handler: async () => 1 });`);
    expect(found).toEqual([]);
  });

  test("flags a public function without access, with or without tenantId", () => {
    const found = lint(`query("a", { args: { tenantId: v.string() }, handler: async () => 1 });
mutation("b", { args: { texto: v.string() }, handler: async () => 1 });
query("c", { args: {}, handler: async () => 1 });`);
    expect(found.map((f) => [f.kind, f.name])).toEqual([
      ["query", "a"],
      ["mutation", "b"],
      ["query", "c"],
    ]);
    expect(found.every((f) => f.message.startsWith("missing access"))).toBe(true);
    expect(found[0]!.message).toContain('access: "member"');
    expect(found[2]!.message).toContain('access: "user"');
  });

  test("with access the function passes whatever the mode", () => {
    const found = lint(`query("a", { args: { tenantId: v.string() }, access: "member", handler: async () => 1 });
mutation("b", { args: { tenantId: v.string() }, access: { role: ["admin"] }, handler: async () => 1 });
query("c", { args: {}, access: { public: "open catalog" }, handler: async () => 1 });
query("d", { args: { tenantId: v.string() }, access: { member: { table: "team", role: ["editor"] } }, handler: async () => 1 });
const shared = "member";
query("e", { args: {}, access: shared, handler: async () => 1 });
query("f", { args: {}, access, handler: async () => 1 });`);
    expect(found).toEqual([]);
  });

  test("the vitral:public marker does not replace access", () => {
    const found = lint(`// vitral:public — open to everyone by design
query("a", { args: { tenantId: v.string() }, handler: async () => 1 });`);
    expect(found).toHaveLength(1);
    expect(found[0]!.message.startsWith("missing access")).toBe(true);
  });

  test("the requireMember rule only applies with access custom", () => {
    expect(
      lint(`query("a", { args: { tenantId: v.string() }, access: "member", handler: async () => 1 });`),
    ).toEqual([]);
    const custom = lint(
      `query("a", { args: { tenantId: v.string() }, access: { custom: "the handler guards it" }, handler: async () => 1 });`,
    );
    expect(custom).toHaveLength(1);
    expect(custom[0]!.message).toContain("requireMember");
    expect(
      lint(`query("a", { args: { tenantId: v.string() }, access: { custom: "the handler guards it" },
  handler: async (ctx, args) => { await ctx.auth.requireMember(args.tenantId); } });`),
    ).toEqual([]);
  });

  test("a public action needs access like a mutation, and internalAction does not", () => {
    const found = lint(`action("deliverPing", { args: {}, handler: async () => 1 });
action("declared", { args: {}, access: "user", handler: async () => 1 });
internalAction("ok", { args: {}, handler: async () => 1 });`);
    expect(found).toHaveLength(1);
    expect([found[0]!.kind, found[0]!.name]).toEqual(["action", "deliverPing"]);
    expect(found[0]!.message).toMatch(/^missing access/);
    // A method call named `action` is not a definition.
    expect(lint('ctx.action("x", {});')).toEqual([]);
  });

  test("an httpAction without access is named like the route", () => {
    const found = lint(`httpAction({ path: "/whatsapp/events", method: "post", handler: async () => ({ status: 200 }) });
httpAction({ pathPrefix: "/hooks/", method: "GET", access: "project", handler: async () => ({ status: 200 }) });
httpAction({ pathPrefix: "/otra/", method: "GET", handler: async () => ({ status: 200 }) });
httpAction({ path: "/ok", method: "POST", access: { public: "signed webhook" }, handler: async () => ({ status: 200 }) });`);
    expect(found.map((f) => f.name)).toEqual(["http:POST /whatsapp/events", "http:GET /otra/*"]);
    expect(found.every((f) => f.kind === "httpAction" && f.message.includes("public"))).toBe(true);
  });

  test("a spread or a non-literal object is not flagged", () => {
    const found = lint(`query("a", { ...base, args: {}, handler: async () => 1 });
query("b", def);
query("c", { args: {}, handler: async () => 1, ...extra });`);
    expect(found).toEqual([]);
  });

  test("without tenantId in args there is nothing to check", () => {
    const found = lint(`query("whoami", { ${CUSTOM}, args: {}, handler: async (ctx) => ctx.auth.getUserIdentity() });
mutation("addNote", { ${CUSTOM}, args: { text: v.string() }, handler: async () => 1 });
query("nested", { ${CUSTOM}, args: { filter: v.object({ tenantId: v.string() }) }, handler: async () => 1 });`);
    expect(found).toEqual([]);
  });

  test("a helper that calls requireMember counts, even indirectly", () => {
    const found = lint(`async function requireAdmin(ctx, tenantId) {
  await ctx.auth.requireMember(tenantId, { role: "admin" });
}
async function guard(ctx, tenantId) { await requireAdmin(ctx, tenantId); }
query("a", { ${CUSTOM}, args: { tenantId: v.string() }, handler: async (ctx, a) => { await requireAdmin(ctx, a.tenantId); } });
mutation("b", { ${CUSTOM}, args: { tenantId: v.string() }, handler: async (ctx, a) => { await guard(ctx, a.tenantId); } });
query("c", { ${CUSTOM}, args: { tenantId: v.string() }, handler: async (ctx, a) => { await other(ctx, a.tenantId); } });`);
    expect(found).toHaveLength(1);
    expect(found[0]!.name).toBe("c");
  });

  test("a marked helper counts and a bare vitral:access-helper tag does not", () => {
    const marked = lint(`// vitral:access-helper — tenantId is the caller's tokenIdentifier
async function requireSelf(ctx, tenantId) {
  const me = await ctx.auth.getUserIdentity();
  if (me === null || me.tokenIdentifier !== tenantId) throw new Error("no access");
}
query("mine", { ${CUSTOM}, args: { tenantId: v.string() }, handler: async (ctx, a) => { await requireSelf(ctx, a.tenantId); } });`);
    expect(marked).toEqual([]);
    const bare = lint(`// vitral:access-helper
async function requireSelf(ctx, tenantId) {}
query("mine", { ${CUSTOM}, args: { tenantId: v.string() }, handler: async (ctx, a) => { await requireSelf(ctx, a.tenantId); } });`);
    expect(bare).toHaveLength(2);
    const helper = bare.find((f) => f.kind === "access-helper");
    expect(helper?.name).toBe("requireSelf");
    expect(helper?.line).toBe(2);
    expect(helper?.message).toContain("needs a reason of at least 8 letters or digits");
    expect(bare.some((f) => f.kind === "query" && f.name === "mine")).toBe(true);
  });

  test("requireMember inside a comment or a string does not count", () => {
    const found = lint(`query("a", { ${CUSTOM},
  args: { tenantId: v.string() },
  handler: async (ctx, args) => {
    // TODO: await ctx.auth.requireMember(args.tenantId);
    const msg = "ctx.auth.requireMember(x)";
    const t = \`\${args.tenantId} requireMember(\`;
    return msg;
  },
});`);
    expect(found).toHaveLength(1);
  });

  test("regex and strings with parentheses do not unbalance the search", () => {
    const found = lint(`const SAFE = /^[a-z)(]+$/;
const text = "a stray ) here";
query("a", { ${CUSTOM},
  args: { tenantId: v.string() },
  handler: async (ctx, args) => { return SAFE.test(args.tenantId) && "}" ; },
});
query("b", { ${CUSTOM},
  args: { tenantId: v.string() },
  handler: async (ctx, args) => { await ctx.auth.requireMember(args.tenantId); },
});`);
    expect(found).toHaveLength(1);
    expect(found[0]!.name).toBe("a");
    expect(found[0]!.line).toBe(3);
  });

  test("a method call named query is not a definition", () => {
    const found = lint(`query("a", { ${CUSTOM},
  args: { tenantId: v.string() },
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId);
    return await ctx.db.query("tasks").where({ tenantId: args.tenantId }).list();
  },
});`);
    expect(found).toEqual([]);
  });

  test("truncated input does not throw", () => {
    for (const source of [
      "",
      "function",
      "function*",
      "function *",
      "async function",
      "async function /* x */",
      "function f",
      "function f(",
      "function f()",
      "function f(): Promise<",
      "function f<",
      "function f<T>(",
      "export const x =",
      "query",
      "query(",
      'query("a", {',
      `query("a", { ${CUSTOM}, args`,
      `query("a", { ${CUSTOM}, args:`,
      `query("a", { ${CUSTOM}, args: v.object(`,
      `query("a", { ${CUSTOM}, args: { tenantId`,
      "mutation('a",
      "`${",
      "/*",
      "//",
      '"\\',
      "/[",
      "}}}))]]",
      "\uD800",
    ]) {
      expect(() => lint(source)).not.toThrow();
    }
  });

  test("no prefix of a scene throws", () => {
    const source = `// vitral:access-helper — the tenant is the caller
export async function requireSelf(ctx, t): Promise<{ ok: boolean }> { return { ok: true }; }
/* note */ export const q = query("a", { ${CUSTOM},
  args: v.object({ "tenantId": v.string() }),
  handler: async (ctx, args) => { await requireSelf(ctx, \`\${args.tenantId}\${\`x\${1}\`}\`); return /a[/]b/.test("é"); },
});
mutation('b', { ${CUSTOM}, args: { tenantId: v.string() }, handler: (ctx, args) => 1 });
function* gen<T extends { a: 1 }>(x: T): Generator<T> { yield x; }`;
    for (let at = 0; at <= source.length; at++) {
      expect(() => lint(source.slice(0, at))).not.toThrow();
    }
    const found = lint(source);
    expect(found).toHaveLength(1);
    expect(found[0]!.name).toBe("b");
  });

  test("deeply nested templates do not overflow the stack", () => {
    const tail = `query("a", { ${CUSTOM}, args: { tenantId: v.string() }, handler: async () => 1 });`;
    for (const depth of [10, 64, 65, 1_000, 200_000]) {
      const open = "`${".repeat(depth);
      const closed = `${open}1${"}`".repeat(depth)}`;
      expect(() => lint(open)).not.toThrow();
      expect(() => lint(closed)).not.toThrow();
      const found = lint(`const x = ${closed};\n${tail}`);
      // Up to the cap the template closes and the query after it is seen; beyond it the rest of
      // the file counts as template text (not checked, but nothing fails).
      if (depth <= 64) expect(found).toHaveLength(1);
    }
  });

  test("a loose args before the args key does not hide tenantId", () => {
    const found = lint(`query("a", { ${CUSTOM},
  handler: args => args,
  args: { tenantId: v.string() },
});
query("b", { ${CUSTOM}, x: cond ? args : { y: 1 }, args: { tenantId: v.string() }, handler: () => 1 });`);
    expect(found).toHaveLength(2);
    // `args: variable` is still not seen.
    expect(lint(`query("c", { ${CUSTOM}, args: shared, handler: () => 1 });`)).toEqual([]);
    expect(lint(`query("c", { ${CUSTOM}, args, handler: () => 1 });`)).toEqual([]);
  });

  test("recognizes args with v.object", () => {
    const found = lint(`query("a", { ${CUSTOM}, args: v.object({ tenantId: v.string() }), handler: async () => 1 });
mutation("b", { ${CUSTOM}, args: v . object ( { "tenantId": v.string() } ), handler: async () => 1 });
query("c", { ${CUSTOM}, args: v.object({ other: v.string() }), handler: async () => 1 });
query("d", { ${CUSTOM}, args: v.object({ f: v.object({ tenantId: v.string() }) }), handler: async () => 1 });
query("e", { ${CUSTOM}, args: v.string(), handler: async () => 1 });`);
    expect(found.map((f) => f.name)).toEqual(["a", "b"]);
  });

  test("the marker above counts for const and export const", () => {
    for (const head of ["const x = ", "export const x = ", "export const x: Foo = ", "let y = ", "export default "]) {
      const found = lint(
        `// vitral:public — open to everyone by design\n${head}query("q", { ${CUSTOM}, args: { tenantId: v.string() }, handler: async () => 1 });`,
      );
      if (head === "export default ") expect(found.length).toBeGreaterThan(0);
      else expect(found).toEqual([]);
    }
    // It does not leak into the next definition.
    const found = lint(`// vitral:public — the first one is public by design
export const a = query("a", { ${CUSTOM}, args: { tenantId: v.string() }, handler: async () => 1 });
export const b = query("b", { ${CUSTOM}, args: { tenantId: v.string() }, handler: async () => 1 });`);
    expect(found).toHaveLength(1);
    expect(found[0]!.name).toBe("b");
  });

  test("the helper marker counts with export and async", () => {
    for (const head of ["export async function", "export function", "async function"]) {
      const found = lint(
        `// vitral:access-helper — the tenant is the caller\n${head} requireSelf(ctx, t) { return 1; }\nquery("m", { ${CUSTOM}, args: { tenantId: v.string() }, handler: async (ctx, a) => { await requireSelf(ctx, a.tenantId); } });`,
      );
      expect(found).toEqual([]);
    }
  });

  test("a helper with an object return type is recognized", () => {
    for (const signature of [
      "async function guard(ctx, t): Promise<{ ok: boolean }>",
      "async function guard(ctx: Ctx, t: string): Promise<Array<{ a: number }> | { b: 1 }>",
      "function guard(ctx, t): { ok: boolean; n: number }",
      "function guard<T extends { a: 1 }>(ctx, t: T): Promise<void>",
      "function guard(ctx, t: { a: string }): (x: number) => { y: 1 }",
      "function guard(ctx, t): Promise<void>",
      "function* guard(ctx, t): Generator<{ a: 1 }>",
    ]) {
      const found = lint(
        `${signature} { await ctx.auth.requireMember(t); return { ok: true }; }\nquery("m", { ${CUSTOM}, args: { tenantId: v.string() }, handler: async (ctx, a) => { await guard(ctx, a.tenantId); } });`,
      );
      expect(found).toEqual([]);
    }
    // An object return type on a helper without access does not make it a helper.
    const found = lint(`async function nope(ctx, t): Promise<{ ok: boolean }> { return { ok: true }; }
query("m", { ${CUSTOM}, args: { tenantId: v.string() }, handler: async (ctx, a) => { await nope(ctx, a.tenantId); } });`);
    expect(found).toHaveLength(1);
  });
});

describe("repo scenes", () => {
  const root = new URL("../../", import.meta.url);
  // Same set as tests/it/access_lint.rs: every scene the repo ships passes the access lint.
  const dirs = [
    "scenes",
    "scenes/orgs",
    "templates/scenes-repo/scenes",
    "templates/dev/scenes",
  ];

  function sceneFiles(dir: string): string[] {
    const path = fileURLToPath(new URL(`${dir}/`, root));
    return readdirSync(path)
      .filter((name) => name.endsWith(".ts") && !name.endsWith(".d.ts"))
      .sort()
      .map((name) => `${path}${name}`);
  }

  test("every repo scene passes the access lint", () => {
    const found: string[] = [];
    for (const dir of dirs) {
      const files = sceneFiles(dir);
      expect(files.length).toBeGreaterThan(0);
      for (const file of files) {
        found.push(...lintSource(file, readFileSync(file, "utf8")).map(formatFinding));
      }
    }
    expect(found).toEqual([]);
  });

  test("the lint looks at the real scenes", () => {
    // If the directory changed shape and no scene were left, the test above would pass vacuously.
    expect(sceneFiles("scenes").length).toBeGreaterThanOrEqual(6);
    const scenes = new URL("scenes/", root);
    const board = readFileSync(new URL("board.ts", scenes), "utf8");
    // Without `access` the function is flagged, even if the handler still calls `requireMember`.
    const without = board.replaceAll('access: "member",', "");
    const found = lintSource("board.ts", without);
    expect(found.some((f) => f.name === "listTasks" && f.message.startsWith("missing access"))).toBe(true);
    expect(found.some((f) => f.name === "addTask" && f.message.startsWith("missing access"))).toBe(true);
    expect(lintSource("board.ts", board)).toEqual([]);
    // A public action without `access` too.
    const effects = readFileSync(new URL("effects.ts", scenes), "utf8");
    const actionFound = lintSource(
      "effects.ts",
      effects.replace('internalAction("deliverPing"', 'action("deliverPing"'),
    );
    expect(actionFound.some((f) => f.name === "deliverPing" && f.kind === "action")).toBe(true);
  });
});
