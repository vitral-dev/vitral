// Installation options: the checks before sending, the unit's `options` in the deploy body, the
// `__VITRAL_OPTIONS__` constant in the component's bundle, and the bundle cache.
import { afterEach, describe, expect, test } from "bun:test";
import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

import { type Bundle, bundleEntry, bundleScenes } from "../src/bundle.ts";
import { main } from "../src/cli.ts";
import type { ComponentDescriptor } from "../src/define.ts";
import { deployBody, EngineClient, type HttpRequest } from "../src/http.ts";
import { checkOptions, MAX_OPTIONS_BYTES, MAX_OPTIONS_DEPTH } from "../src/options.ts";
import { ConfigError, deployUnit, type LoadedConfig, loadConfig, ProjectSession } from "../src/project.ts";
import { writeTypes } from "../src/types.ts";
import { capture, componentProject, engineBody, helloConfig, NOTES, project } from "./helpers.ts";

const TOKEN = "admin-token-for-cli-tests-0123456789";
const env = { VITRAL_ADMIN_TOKEN: TOKEN };
const cleanups: (() => void)[] = [];
afterEach(() => {
  while (cleanups.length > 0) cleanups.pop()!();
});

function tmp(files: Record<string, string>): string {
  const p = componentProject(files);
  cleanups.push(p.cleanup);
  return p.root;
}

/** `checkOptions("orgs", options)`'s error message. */
function refused(options: unknown): string {
  try {
    checkOptions("orgs", options);
  } catch (err) {
    return (err as Error).message;
  }
  throw new Error(`accepted: ${String(options)}`);
}

class Brand {
  name = "x";
}

describe("checkOptions", () => {
  test("plain JSON data passes; no options at all sends nothing", () => {
    expect(checkOptions("orgs", {})).toEqual({ json: "{}", value: undefined });
    const options = { hooks: { sendInvitation: "mail:sendInvitation" }, max: -3, on: true, none: null, list: [1, "a", { b: [] }] };
    const checked = checkOptions("orgs", options);
    expect(checked.json).toBe(JSON.stringify(options));
    expect(checked.value).toEqual(options);
    expect(checked.value).not.toBe(options); // a copy: later mutation of the config does not leak in
    expect(checkOptions("orgs", Object.assign(Object.create(null), { a: 1 })).value).toEqual({ a: 1 });
    // The same object twice is not a cycle.
    const shared = { a: 1 };
    expect(checkOptions("orgs", { x: shared, y: [shared] }).value).toEqual({ x: { a: 1 }, y: [{ a: 1 }] });
  });

  test("each kind of non-JSON value is refused, naming the component and the option path", () => {
    const cyclic: Record<string, unknown> = { a: {} };
    (cyclic.a as Record<string, unknown>).back = cyclic;
    const cases: [unknown, string][] = [
      [null, 'component "orgs": options must be an object'],
      [["x"], 'component "orgs": options must be an object'],
      [{ hooks: { send: () => 1 } }, 'component "orgs": options.hooks.send is a function'],
      [{ a: undefined }, "options.a is undefined"],
      [{ list: [1, undefined] }, "options.list[1] is undefined"],
      [{ list: [1, , 3] }, "options.list[1] is a hole in the array"],
      [{ n: Number.NaN }, "options.n is NaN"],
      [{ n: Number.POSITIVE_INFINITY }, "options.n is Infinity"],
      [{ n: 1.5 }, "options.n must be an integer (got 1.5; the engine refuses fractions)"],
      [{ n: 2 ** 60 }, "beyond the safe integer range"],
      [{ n: 10n }, "options.n is a bigint"],
      [{ s: Symbol("x") }, "options.s is a symbol"],
      [{ [Symbol("k")]: 1 }, "options has symbol keys"],
      [{ when: new Date(0) }, "options.when is a Date instance"],
      [{ brand: new Brand() }, "options.brand is a Brand instance"],
      [{ m: new Map() }, "options.m is a Map instance"],
      [cyclic, "options.a.back refers back to itself (a cycle)"],
      [{ "a b": { c: "x\0y" } }, 'options["a b"].c contains the NUL character'],
      [{ ["k\0"]: 1 }, 'key options["k\\u0000"] contains the NUL character'],
      [{ s: "\uD800" }, "options.s is not valid Unicode"],
      [{ get g() { return 1; } }, "options.g is a getter or setter"],
    ];
    for (const [options, needle] of cases) {
      const message = refused(options);
      expect(message.startsWith('component "orgs": ')).toBe(true);
      expect(message).toContain(needle);
    }
  });

  test(`more than ${MAX_OPTIONS_DEPTH} levels of nesting are refused, objects and arrays alike`, () => {
    // `levels` nested objects, the options object itself being level 1.
    const nested = (levels: number, leaf: unknown = 1): Record<string, unknown> => {
      let value: unknown = leaf;
      for (let i = 0; i < levels; i++) value = { a: value };
      return value as Record<string, unknown>;
    };
    expect(MAX_OPTIONS_DEPTH).toBe(64);
    expect(checkOptions("orgs", nested(64)).value).toEqual(nested(64));
    const deep = `options${".a".repeat(64)}`;
    expect(refused(nested(65))).toBe(`component "orgs": ${deep} nests deeper than 64 levels`);
    expect(refused(nested(64, []))).toBe(`component "orgs": ${deep} nests deeper than 64 levels`);
    // Far deeper input fails at level 65, not with a stack overflow.
    expect(refused(nested(100_000))).toContain("nests deeper than 64 levels");
  });

  test("the key __proto__ is refused at any depth", () => {
    for (const [options, path] of [
      [JSON.parse('{"__proto__":{"x":1}}'), "options.__proto__"],
      [{ hooks: { ["__proto__"]: "a:b" } }, "options.hooks.__proto__"],
      [{ list: [JSON.parse('{"__proto__":null}')] }, "options.list[0].__proto__"],
    ] as const) {
      expect(refused(options)).toBe(`component "orgs": key ${path} is not allowed (\`__proto__\` is reserved in JavaScript objects)`);
    }
  });

  test("more than 64 KiB of JSON is refused", () => {
    // {"t":"…"} is 8 bytes plus the text.
    expect(checkOptions("orgs", { t: "x".repeat(MAX_OPTIONS_BYTES - 8) }).json).toHaveLength(MAX_OPTIONS_BYTES);
    expect(refused({ t: "x".repeat(MAX_OPTIONS_BYTES - 7) })).toBe(
      `component "orgs": options are ${MAX_OPTIONS_BYTES + 1} bytes of JSON (the engine accepts up to ${MAX_OPTIONS_BYTES})`,
    );
    // Bytes, not characters.
    expect(refused({ t: "é".repeat(MAX_OPTIONS_BYTES / 2) })).toContain("bytes of JSON");
  });

  test("a bad option in vitral.config.ts fails before any request, naming the component", async () => {
    for (const [options, needle] of [
      ["{ greeting: 1.5 }", 'deploy failed: component "hello": options.greeting must be an integer'],
      ["{ hooks: { onAdd: () => 1 } }", 'deploy failed: component "hello": options.hooks.onAdd is a function'],
      ["{ greeting: new Date(0) }", 'deploy failed: component "hello": options.greeting is a Date instance'],
    ] as const) {
      const root = tmp({ "scenes/notes.ts": NOTES, "vitral.config.ts": helloConfig(options) });
      const bodies: string[] = [];
      const client = new EngineClient("http://x", TOKEN, async (req: HttpRequest) => {
        bodies.push(req.body);
        return { status: 200, text: JSON.stringify(engineBody()) };
      });
      const err = capture();
      const deps = { client, bundle: bundleScenes, writeTypes, cwd: root, project: new ProjectSession(root) };
      expect(await main(["deploy"], { stdout: capture(), stderr: err, env, cwd: root }, { deps })).toBe(1);
      expect(bodies).toHaveLength(0);
      expect(err.text()).toContain(needle);
    }
    const root = tmp({ "vitral.config.ts": helloConfig("{ greeting: 0.5 }") });
    expect(await new ProjectSession(root).components().catch((e: unknown) => e)).toBeInstanceOf(ConfigError);
  });
});

describe("options in the deploy body", () => {
  const bundle: Bundle = { js: "c();", bytes: 4, entries: [], inputs: [] };
  const component = { name: "orgs", manifest: { name: "orgs" } };

  test("a unit carries options only when it has some; the app never does", () => {
    const without = deployUnit({ component: { ...component, options: undefined, optionsJson: "{}" } as never, bundle });
    expect(JSON.stringify(deployBody("app();", [without]))).toBe(
      '{"units":[{"name":"orgs","js":"c();","manifest":{"name":"orgs"}},{"name":"app","js":"app();"}]}',
    );
    const options = { hooks: { sendInvitation: "mail:sendInvitation" } };
    const withOptions = deployUnit({ component: { ...component, options, optionsJson: JSON.stringify(options) } as never, bundle });
    expect(JSON.stringify(deployBody("app();", [withOptions]))).toBe(
      '{"units":[{"name":"orgs","js":"c();","manifest":{"name":"orgs"},' +
        '"options":{"hooks":{"sendInvitation":"mail:sendInvitation"}}},{"name":"app","js":"app();"}]}',
    );
  });

  test("vitral deploy sends hello({ greeting, hooks }) as the unit's options and inlines them in its bundle", async () => {
    const root = tmp({
      "scenes/notes.ts": NOTES,
      "vitral.config.ts": helloConfig('{ greeting: "hola", hooks: { onAdd: "notes:onHelloAdd" } }'),
    });
    const bodies: string[] = [];
    const client = new EngineClient("http://x", TOKEN, async (req: HttpRequest) => {
      bodies.push(req.body);
      return { status: 200, text: JSON.stringify(engineBody()) };
    });
    const deps = { client, bundle: bundleScenes, writeTypes, cwd: root, project: new ProjectSession(root) };
    expect(await main(["deploy"], { stdout: capture(), stderr: capture(), env, cwd: root }, { deps })).toBe(0);
    const units = (JSON.parse(bodies[0]!) as { units: Record<string, unknown>[] }).units;
    expect(units.map((u) => Object.keys(u))).toEqual([["name", "js", "manifest", "options"], ["name", "js"]]);
    expect(units[0]!.options).toEqual({ greeting: "hola", hooks: { onAdd: "notes:onHelloAdd" } });
    expect(units[0]!.js).toContain('"hola"');
    expect(units[0]!.js).toContain('"notes:onHelloAdd"');
    // The app's bundle is untouched.
    expect(units[1]!.js).not.toContain("hola");
  });
});

describe("__VITRAL_OPTIONS__ in the component bundle", () => {
  /** Runs a bundled script with stub globals and returns what `hello:ping` answers. */
  async function ping(js: string): Promise<unknown> {
    const handlers = new Map<string, () => Promise<unknown>>();
    const stub = (name: string, spec: { handler: () => Promise<unknown> }) => void handlers.set(name, spec.handler);
    new Function("query", "internalMutation", "defineTable", "v", js)(stub, stub, () => {}, { string: () => ({}) });
    return handlers.get("hello:ping")!();
  }

  test("is replaced by the options' JSON as a constant, and by {} without options", async () => {
    const root = tmp({ "vitral.config.ts": helloConfig('{ greeting: "hola", hooks: { onAdd: "notes:onHelloAdd" } }') });
    const [unit] = await new ProjectSession(root).components();
    // Only esbuild's `// <define:__VITRAL_OPTIONS__>` comment is left of the identifier.
    const code = (js: string) => js.replace("// <define:__VITRAL_OPTIONS__>", "");
    expect(code(unit!.bundle.js)).not.toContain("__VITRAL_OPTIONS__");
    expect(unit!.bundle.js).toContain('greeting: "hola"');
    expect(unit!.bundle.js).toContain('onAdd: "notes:onHelloAdd"');
    expect(await ping(unit!.bundle.js)).toBe("hola");

    const entry = join(root, "node_modules/@acme/hello/server.ts");
    const plain = await bundleEntry(entry, root);
    expect(code(plain.js)).not.toContain("__VITRAL_OPTIONS__");
    expect(await ping(plain.js)).toBe("hello from @acme/hello");
    // Only files are inputs (not the module esbuild injects for the define).
    expect(plain.inputs.every((path) => path.startsWith(root))).toBe(true);
  });

  test("@vitral-dev/cli/component-globals types it for component authors", () => {
    const cli = fileURLToPath(new URL("..", import.meta.url));
    const pkg = JSON.parse(readFileSync(join(cli, "package.json"), "utf8")) as { exports: Record<string, { types?: string }> };
    const types = pkg.exports["./component-globals"]?.types;
    expect(types).toBe("./dist/component-globals.d.ts");
    // An installed CLI: package.json and the declarations where build.ts copies them.
    const p = project({
      "node_modules/@vitral-dev/cli/package.json": JSON.stringify({ name: "@vitral-dev/cli", exports: pkg.exports }),
      "node_modules/@vitral-dev/cli/dist/component-globals.d.ts": readFileSync(join(cli, "src/component-globals.d.ts"), "utf8"),
      "server.ts": `/// <reference types="@vitral-dev/cli/component-globals" />
export const greeting: unknown = __VITRAL_OPTIONS__.greeting;
// @ts-expect-error read-only
__VITRAL_OPTIONS__.greeting = "x";
`,
      "tsconfig.json": JSON.stringify({
        compilerOptions: { strict: true, noEmit: true, module: "NodeNext", moduleResolution: "NodeNext", types: [], target: "ES2022" },
        files: ["server.ts"],
      }),
    });
    cleanups.push(p.cleanup);
    const root = p.root;
    const tsc = Bun.spawnSync([join(cli, "node_modules/.bin/tsc"), "-p", join(root, "tsconfig.json")]);
    expect(`${tsc.stdout.toString()}${tsc.stderr.toString()}`).toBe("");
    expect(tsc.exitCode).toBe(0);
  });

  test("a value with U+2028 and U+2029 round-trips through the bundle", async () => {
    expect(await ping((await new ProjectSession(tmp({ "vitral.config.ts": helloConfig('{ greeting: "a\\u2028b\\u2029c" }') })).components())[0]!.bundle.js)).toBe("a b c");
  });

  test("the app bundle does not define it", async () => {
    const root = tmp({ "scenes/a.ts": "query(typeof __VITRAL_OPTIONS__, {});\n" });
    expect((await bundleScenes(join(root, "scenes"), root)).js).toContain("query(typeof __VITRAL_OPTIONS__, {})");
  });
});

describe("the bundle cache and options", () => {
  test("a config reload with new options rebundles; the same options reuse the bundle", async () => {
    const root = tmp({ "vitral.config.ts": helloConfig('{ greeting: "a" }') });
    const config = (await loadConfig(root))!;
    const descriptor = config.components[0] as ComponentDescriptor<Record<string, unknown>>;
    const calls: string[] = [];
    let current: LoadedConfig = config;
    const session = new ProjectSession(root, {
      load: async () => current,
      bundle: async (entry, cwd, label, optionsJson) => {
        calls.push(optionsJson);
        return bundleEntry(entry, cwd, label, optionsJson);
      },
    });
    expect((await session.components())[0]!.bundle.js).toContain('"a"');
    await session.components();
    expect(calls).toEqual(['{"greeting":"a"}']);
    // Same descriptor, other options (the config session keeps the loaded config): the key differs.
    descriptor.options = { greeting: "b" };
    const units = await session.components();
    expect(calls).toEqual(['{"greeting":"a"}', '{"greeting":"b"}']);
    expect(units[0]!.bundle.js).toContain('"b"');
    expect(deployUnit(units[0]!).options).toEqual({ greeting: "b" });
    // A real reload of an edited vitral.config.ts.
    writeFileSync(join(root, "vitral.config.ts"), helloConfig('{ greeting: "c" }'));
    current = (await loadConfig(root))!;
    session.invalidate();
    expect((await session.components())[0]!.bundle.js).toContain('"c"');
    expect(calls).toHaveLength(3);
    await session.components();
    expect(calls).toHaveLength(3);
  });
});
