import { afterEach, describe, expect, test } from "bun:test";
import { mkdirSync, utimesSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

import { type Bundle, bundleEntry } from "../src/bundle.ts";
import { COMPONENT_KIND, defineComponent, defineProject, isComponentDescriptor } from "../src/define.ts";
import {
  ConfigError,
  findConfig,
  type LoadedConfig,
  loadConfig,
  ProjectSession,
  resolveComponent,
  resolveComponents,
} from "../src/project.ts";
import { componentProject, helloConfig, NOTES, project } from "./helpers.ts";

const cleanups: (() => void)[] = [];
afterEach(() => {
  while (cleanups.length > 0) cleanups.pop()!();
});

function tmp(files: Record<string, string>, withPackages = true) {
  const p = withPackages ? componentProject(files) : project(files);
  cleanups.push(p.cleanup);
  return p.root;
}

async function configError(root: string): Promise<string> {
  const err = await loadConfig(root).then(
    () => null,
    (e: unknown) => e,
  );
  expect(err).toBeInstanceOf(ConfigError);
  return (err as Error).message;
}

describe("defineComponent and defineProject", () => {
  const manifest = new URL("file:///pkg/vitral.component.json");
  const entry = new URL("file:///pkg/server.ts");

  test("a factory returns a plain descriptor with absolute file URLs and the options", () => {
    const factory = defineComponent<{ greeting?: string }>({ manifest, entry });
    const d = factory({ greeting: "hi" });
    expect(d).toEqual({ kind: COMPONENT_KIND, manifest: manifest.href, entry: entry.href, options: { greeting: "hi" } });
    expect(JSON.parse(JSON.stringify(d))).toEqual(d);
    expect(factory()).toEqual({ ...d, options: {} });
    expect(isComponentDescriptor(d)).toBe(true);
  });

  test("locations are file URLs, their text, or absolute paths", () => {
    expect(defineComponent({ manifest: "/pkg/vitral.component.json", entry: entry.href })().manifest).toBe(manifest.href);
    expect(() => defineComponent({ manifest: "./vitral.component.json", entry })).toThrow(/import\.meta\.url/);
    expect(() => defineComponent({ manifest: new URL("https://example.com/m.json"), entry })).toThrow(/file: URL/);
  });

  test("optionKeys rejects unknown options when the project calls the factory", () => {
    const factory = defineComponent<Record<string, unknown>>({ manifest, entry, optionKeys: ["hooks"] });
    expect(factory({ hooks: {} }).options).toEqual({ hooks: {} });
    expect(() => factory({ hook: {} })).toThrow(/unknown component option "hook" \(accepted: hooks/);
    expect(() => factory("x" as never)).toThrow(/options must be an object/);
    // Without optionKeys, options are carried unchecked.
    expect(defineComponent<Record<string, unknown>>({ manifest, entry })({ anything: 1 }).options).toEqual({ anything: 1 });
  });

  test("defineProject validates its shape", () => {
    const d = defineComponent({ manifest, entry })();
    expect(defineProject({}).components).toEqual([]);
    expect(defineProject({ components: [d] }).components).toEqual([d]);
    // Its own result validates again (the CLI re-checks whatever the config exports).
    expect(defineProject(defineProject({ components: [d] })).components).toEqual([d]);
    expect(() => defineProject({ component: [d] } as never)).toThrow(/unknown key "component"/);
    expect(() => defineProject({ components: d } as never)).toThrow(/must be a list/);
    expect(() => defineProject({ components: [defineComponent({ manifest, entry })] } as never)).toThrow(
      /components\[0\] is a factory; call it/,
    );
    expect(() => defineProject({ components: [{ name: "x" }] } as never)).toThrow(/components\[0\] is not a component/);
    expect(() => defineProject({ components: [d, d] })).toThrow(/listed twice/);
  });
});

describe("loadConfig", () => {
  test("no config file: null, and the deploy stays app-only", async () => {
    const root = tmp({ "scenes/a.ts": "" }, false);
    expect(findConfig(root)).toBeNull();
    expect(await loadConfig(root)).toBeNull();
    expect(await new ProjectSession(root).components()).toEqual([]);
  });

  test("vitral.config.ts resolves the package from the project's node_modules", async () => {
    const root = tmp({ "vitral.config.ts": helloConfig('{ greeting: "hi" }') });
    const config = await loadConfig(root);
    expect(config?.file).toBe(join(root, "vitral.config.ts"));
    expect(config?.components).toHaveLength(1);
    const [d] = config!.components;
    expect(d!.manifest).toBe(pathToFileURL(join(root, "node_modules/@acme/hello/vitral.component.json")).href);
    expect(d!.entry).toBe(pathToFileURL(join(root, "node_modules/@acme/hello/server.ts")).href);
    expect(d!.options).toEqual({ greeting: "hi" });
    const resolved = resolveComponent(d!);
    expect(resolved).toMatchObject({
      name: "hello",
      package: "@acme/hello",
      version: "0.1.0",
      mode: "library",
      root: join(root, "node_modules/@acme/hello"),
      entry: join(root, "node_modules/@acme/hello/server.ts"),
    });
    expect(resolved.manifest.engine).toEqual({ requires: ["components-v1"] });
  });

  test("vitral.config.js and vitral.config.mjs work too, with local imports bundled in", async () => {
    for (const name of ["vitral.config.js", "vitral.config.mjs"]) {
      const root = tmp({
        [name]: `import { defineProject } from "@vitral-dev/cli/config";
import { components } from "./config/components.js";
export default defineProject({ components });
`,
        "config/components.js": `import hello from "@acme/hello/component";\nexport const components = [hello()];\n`,
      });
      const config = await loadConfig(root);
      expect(config?.file).toBe(join(root, name));
      expect(config?.components).toHaveLength(1);
    }
  });

  test("a plain object export is validated like defineProject", async () => {
    const root = tmp({
      "vitral.config.ts": `import hello from "@acme/hello/component";\nexport default { components: [hello()] };\n`,
    });
    expect((await loadConfig(root))?.components).toHaveLength(1);
  });

  test("mistakes in the config are ConfigErrors that name the file", async () => {
    expect(await configError(tmp({ "vitral.config.ts": "export default 1;\n", "vitral.config.js": "" }))).toMatch(
      /more than one project config .*vitral\.config\.ts, vitral\.config\.js/,
    );
    expect(await configError(tmp({ "vitral.config.ts": "export const x = 1;\n" }))).toMatch(
      /^vitral\.config\.ts: no default export/,
    );
    expect(
      await configError(tmp({ "vitral.config.ts": `import x from "@acme/missing/component";\nexport default x;\n` })),
    ).toMatch(/vitral\.config\.ts:1:\d+: cannot find package "@acme\/missing\/component"/);
    expect(await configError(tmp({ "vitral.config.ts": helloConfig("{ greting: 1 }") }))).toMatch(
      /^vitral\.config\.ts: unknown component option "greting" \(accepted: greeting/,
    );
    expect(
      await configError(
        tmp({
          "vitral.config.ts": `import { defineProject } from "@vitral-dev/cli/config";\nimport hello from "@acme/hello/component";\nexport default defineProject({ components: [hello] });\n`,
        }),
      ),
    ).toMatch(/components\[0\] is a factory; call it/);
    expect(await configError(tmp({ "vitral.config.ts": "const = ;\n" }))).toMatch(/^vitral\.config\.ts: vitral\.config\.ts:1:/);
    expect(await configError(tmp({ "vitral.config.ts": `throw new Error("boom");\n` }))).toBe("vitral.config.ts: boom");
  });

  test("a descriptor imported by relative path is an error that says to import it by package name", async () => {
    const root = tmp({
      "vitral.config.ts": `import { defineProject } from "@vitral-dev/cli/config";
import hello from "./packages/hello/component.js";
export default defineProject({ components: [hello()] });
`,
      "packages/hello/component.js": `import { defineComponent } from "@vitral-dev/cli/config";
export default defineComponent({
  manifest: new URL("./vitral.component.json", import.meta.url),
  entry: new URL("./server.ts", import.meta.url),
});
`,
      "packages/hello/vitral.component.json": `{"name":"hello","package":"@acme/hello","version":"0.1.0","mode":"library"}`,
      "packages/hello/server.ts": "",
    });
    expect(await configError(root)).toMatch(
      /^vitral\.config\.ts: components\[0\] was imported by relative path, .*vitral-config-.*; import the component by package name/,
    );
  });
});

/** A second package whose manifest says `manifest` (written into the project). */
function otherPackage(root: string, dir: string, manifest: Record<string, unknown>): void {
  const pkg = join(root, "node_modules", dir);
  mkdirSync(pkg, { recursive: true });
  writeFileSync(join(pkg, "vitral.component.json"), JSON.stringify(manifest));
  writeFileSync(join(pkg, "server.ts"), `query("${String(manifest.name)}:x", { access: "user", args: {}, handler: async () => 1 });\n`);
  writeFileSync(
    join(pkg, "component.js"),
    `import { defineComponent } from "@vitral-dev/cli/config";\nexport default defineComponent({ manifest: new URL("./vitral.component.json", import.meta.url), entry: new URL("./server.ts", import.meta.url) });\n`,
  );
  writeFileSync(join(pkg, "package.json"), JSON.stringify({ name: dir, type: "module", exports: { "./component": "./component.js" } }));
}

describe("resolveComponents", () => {
  test("two components with the same name are a CLI error", async () => {
    const root = tmp({
      "vitral.config.ts": `import { defineProject } from "@vitral-dev/cli/config";
import hello from "@acme/hello/component";
import other from "@other/hello/component";
export default defineProject({ components: [hello(), other()] });
`,
    });
    otherPackage(root, "@other/hello", { name: "hello", package: "@other/hello", version: "1.0.0", mode: "isolated" });
    const config = await loadConfig(root);
    expect(() => resolveComponents(config!.components)).toThrow(/two components are named "hello": @acme\/hello .* and @other\/hello/);
    const err = await new ProjectSession(root).components().catch((e: unknown) => e);
    expect(err).toBeInstanceOf(ConfigError);
  });

  test("the manifest's name, package, version and mode are checked; the rest is the engine's", async () => {
    const root = tmp({});
    const cases: [Record<string, unknown>, RegExp][] = [
      [{ name: "Bad_Name", package: "@x/y", version: "1", mode: "library" }, /"name" must be/],
      [{ name: "app", package: "@x/y", version: "1", mode: "library" }, /"name" must be/],
      [{ name: "ok", package: "", version: "1", mode: "library" }, /"package" must be/],
      [{ name: "ok", package: "@x/y", version: "1 0", mode: "library" }, /"version" must be/],
      [{ name: "ok", package: "@x/y", version: "1", mode: "shared" }, /"mode" must be "library" or "isolated"/],
    ];
    for (const [i, [manifest, error]] of cases.entries()) {
      otherPackage(root, `@case/c${i}`, manifest);
      const base = pathToFileURL(join(root, "node_modules", `@case/c${i}`)).href;
      const d = defineComponent({ manifest: `${base}/vitral.component.json`, entry: `${base}/server.ts` })();
      expect(() => resolveComponent(d)).toThrow(error);
    }
    const missing = defineComponent({ manifest: "/nope/vitral.component.json", entry: "/nope/server.ts" })();
    expect(() => resolveComponent(missing)).toThrow(/component manifest not found: \/nope\/vitral\.component\.json/);
    // Unknown keys pass through untouched: the engine decides.
    otherPackage(root, "@case/extra", { name: "extra", package: "@case/extra", version: "1", mode: "library", future: { x: 1 } });
    const base = pathToFileURL(join(root, "node_modules/@case/extra")).href;
    const d = defineComponent({ manifest: `${base}/vitral.component.json`, entry: `${base}/server.ts` })();
    expect(resolveComponent(d).manifest.future).toEqual({ x: 1 });
  });
});

describe("ProjectSession", () => {
  function counting() {
    const calls: string[] = [];
    const bundle = async (entry: string, cwd: string, label: string, optionsJson: string): Promise<Bundle> => {
      calls.push(entry);
      return bundleEntry(entry, cwd, label, optionsJson);
    };
    return { calls, bundle };
  }

  test("bundles the component's server entry into its own script with the app's rules", async () => {
    const root = tmp({ "vitral.config.ts": helloConfig() });
    const [unit, ...rest] = await new ProjectSession(root).components();
    expect(rest).toHaveLength(0);
    expect(unit!.component.name).toBe("hello");
    const js = unit!.bundle.js;
    expect(js).toContain('"hello:ping"');
    expect(js).toContain('"hello_items"');
    expect(js).toContain("hello from @acme/hello"); // the relative import is bundled in
    expect(js).not.toMatch(/^\s*(import|export)\b/m);
    expect(js.trimStart().startsWith("(() => {")).toBe(true);
  });

  test("a bare import in a component's server code fails like in the app, naming the component", async () => {
    const root = tmp({ "vitral.config.ts": helloConfig() });
    writeFileSync(join(root, "node_modules/@acme/hello/server.ts"), `import z from "zod";\nexport default z;\n`);
    const err = (await new ProjectSession(root).components().catch((e: unknown) => e)) as Error & { messages: { text: string; file?: string }[] };
    expect(err.message).toMatch(/^component "hello": bundling failed with 1 error/);
    expect(err.messages[0]!.text).toMatch(/cannot import "zod"/);
    expect(err.messages[0]!.file).toBe("node_modules/@acme/hello/server.ts");
  });

  test("bundles are cached by package, version, manifest and source files; invalidate() rebundles", async () => {
    const root = tmp({ "vitral.config.ts": helloConfig() });
    const { calls, bundle } = counting();
    const session = new ProjectSession(root, { bundle });
    const first = await session.components();
    expect(calls).toHaveLength(1);
    // Nothing changed: no rebundle.
    const again = await session.components();
    expect(calls).toHaveLength(1);
    expect(again[0]!.bundle).toBe(first[0]!.bundle);
    // The entry file changed (mtime and size).
    const server = join(root, "node_modules/@acme/hello/server.ts");
    writeFileSync(server, `${await Bun.file(server).text()}\n// v2\n`);
    utimesSync(server, new Date(), new Date(Date.now() + 5000));
    await session.components();
    expect(calls).toHaveLength(2);
    // A new version of the package (the manifest text changed).
    const manifest = join(root, "node_modules/@acme/hello/vitral.component.json");
    writeFileSync(manifest, JSON.stringify({ name: "hello", package: "@acme/hello", version: "0.2.0", mode: "library" }));
    expect((await session.components())[0]!.component.version).toBe("0.2.0");
    expect(calls).toHaveLength(3);
    await session.components();
    expect(calls).toHaveLength(3);
    // The config changed: reload and rebundle everything.
    session.invalidate();
    await session.components();
    expect(calls).toHaveLength(4);
  });

  test("an edit to any file the component bundle read rebundles it; an app save alone does not", async () => {
    const root = tmp({ "vitral.config.ts": helloConfig(), "scenes/a.ts": NOTES });
    const { calls, bundle } = counting();
    const session = new ProjectSession(root, { bundle });
    expect((await session.components())[0]!.bundle.js).toContain("hello from @acme/hello");
    expect(calls).toHaveLength(1);
    // A save of an app file: nothing the component read changed.
    const app = join(root, "scenes/a.ts");
    writeFileSync(app, `${NOTES}\n// edited\n`);
    utimesSync(app, new Date(), new Date(Date.now() + 5000));
    await session.components();
    expect(calls).toHaveLength(1);
    // A file the entry imports (not the entry itself).
    const greeting = join(root, "node_modules/@acme/hello/lib/greeting.ts");
    writeFileSync(greeting, `export const GREETING = "hi from @acme/hello";\n`);
    utimesSync(greeting, new Date(), new Date(Date.now() + 5000));
    const units = await session.components();
    expect(calls).toHaveLength(2);
    expect(units[0]!.bundle.js).toContain("hi from @acme/hello");
    await session.components();
    expect(calls).toHaveLength(2);
  });

  test("invalidate() during a config load discards that load and loads again", async () => {
    const root = tmp({});
    let loads = 0;
    let session!: ProjectSession;
    const load = async (): Promise<LoadedConfig | null> => {
      loads += 1;
      const n = loads;
      await Promise.resolve();
      // The config is saved again while the first load is still running.
      if (n === 1) session.invalidate();
      await new Promise((r) => setTimeout(r, 5));
      return { file: join(root, `config-v${n}.ts`), components: [] };
    };
    session = new ProjectSession(root, { load });
    expect(await session.components()).toEqual([]);
    expect(loads).toBe(2);
    expect(session.configFile).toBe(join(root, "config-v2.ts"));
    // Without another invalidate() the loaded config is kept.
    await session.components();
    expect(loads).toBe(2);
  });

  test("a config that stops listing a component drops it; a config that is removed means app-only", async () => {
    const root = tmp({ "vitral.config.ts": helloConfig() });
    const session = new ProjectSession(root);
    expect(await session.components()).toHaveLength(1);
    expect(session.configFile).toBe(join(root, "vitral.config.ts"));
    writeFileSync(join(root, "vitral.config.ts"), `import { defineProject } from "@vitral-dev/cli/config";\nexport default defineProject({});\n`);
    session.invalidate();
    expect(await session.components()).toEqual([]);
    Bun.spawnSync(["rm", join(root, "vitral.config.ts")]);
    session.invalidate();
    expect(await session.components()).toEqual([]);
    expect(session.configFile).toBeNull();
  });

  test("a config that fails to load is retried on the next build", async () => {
    const root = tmp({ "vitral.config.ts": "export default {" });
    const session = new ProjectSession(root);
    expect(await session.components().catch((e: unknown) => e)).toBeInstanceOf(ConfigError);
    writeFileSync(join(root, "vitral.config.ts"), helloConfig());
    expect(await session.components()).toHaveLength(1);
  });
});
