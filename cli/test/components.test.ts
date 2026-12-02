// The deploy body with components, `vitral deploy`'s summary, and `vitral dev`'s component cache.
import { afterEach, describe, expect, test } from "bun:test";
import { writeFileSync } from "node:fs";
import { join } from "node:path";

import { type Bundle, bundleEntry, bundleScenes } from "../src/bundle.ts";
import { dev, main, type WatchConfigFn, type WatchFn } from "../src/cli.ts";
import { checkTotalSize, type Deps } from "../src/commands.ts";
import type { Config } from "../src/config.ts";
import { deployBody, EngineClient, type HttpRequest, type HttpResponse } from "../src/http.ts";
import { type ComponentUnit, ProjectSession } from "../src/project.ts";
import { Reporter } from "../src/report.ts";
import { writeTypes } from "../src/types.ts";
import { capture, componentProject, engineBody, helloConfig, NOTES, project } from "./helpers.ts";

const TOKEN = "admin-token-for-cli-tests-0123456789";
const cleanups: (() => void)[] = [];
afterEach(() => {
  while (cleanups.length > 0) cleanups.pop()!();
});

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));
async function until(check: () => boolean, ms = 5000): Promise<void> {
  const deadline = Date.now() + ms;
  while (!check()) {
    if (Date.now() > deadline) throw new Error("timed out");
    await sleep(5);
  }
}

interface SentUnit {
  name: string;
  js: string;
  manifest?: Record<string, unknown>;
  options?: Record<string, unknown>;
}

const HELLO_FUNCTIONS = [
  { name: "hello:ping", unit: "hello", kind: "query", visibility: "public", access: "public" },
  { name: "hello:add", unit: "hello", kind: "mutation", visibility: "internal", access: null },
  { name: "listNotes", unit: "app", kind: "query", visibility: "public", access: "public" },
];

/** An engine that records every body and answers `answer()`. */
function recorder(answer: () => HttpResponse = () => ({ status: 200, text: JSON.stringify(engineBody({ functions: HELLO_FUNCTIONS })) })) {
  const bodies: string[] = [];
  const urls: string[] = [];
  const client = new EngineClient("http://x", TOKEN, async (req: HttpRequest) => {
    urls.push(req.url);
    bodies.push(req.body);
    return answer();
  });
  const units = (i: number) => (JSON.parse(bodies[i]!) as { units: SentUnit[] }).units;
  return { bodies, urls, client, units };
}

function deps(root: string, client: Deps["client"], extra: Partial<Deps> = {}): Deps {
  return { client, bundle: bundleScenes, writeTypes, cwd: root, project: new ProjectSession(root), ...extra };
}

const env = { VITRAL_ADMIN_TOKEN: TOKEN };

describe("deploy body", () => {
  test("without components it is byte-identical to the app-only body", () => {
    const js = "(() => {})();\n";
    expect(JSON.stringify(deployBody(js))).toBe(`{"units":[{"name":"app","js":${JSON.stringify(js)}}]}`);
    expect(JSON.stringify(deployBody(js, []))).toBe(JSON.stringify({ units: [{ name: "app", js }] }));
  });

  test('a "use node" module rides on the app unit only', () => {
    const body = deployBody("app();", [{ name: "a", js: "a();", manifest: { name: "a" } }], "export const x = 1;");
    expect(body.units[0]).not.toHaveProperty("node");
    expect(body.units[1]).toEqual({ name: "app", js: "app();", node: { js: "export const x = 1;" } });
  });

  test("components come first, in order, with their manifest; the app is last and has none", () => {
    const body = deployBody("app();", [
      { name: "a", js: "a();", manifest: { name: "a" } },
      { name: "b", js: "b();", manifest: { name: "b" } },
    ]);
    expect(body.units.map((u) => u.name)).toEqual(["a", "b", "app"]);
    expect("manifest" in body.units[2]!).toBe(false);
  });

  test("no config: vitral deploy sends exactly the app unit", async () => {
    const p = project({ "scenes/notes.ts": NOTES });
    cleanups.push(p.cleanup);
    const engine = recorder();
    const out = capture();
    expect(await main(["deploy"], { stdout: out, stderr: capture(), env, cwd: p.root }, { deps: deps(p.root, engine.client) })).toBe(0);
    const app = engine.units(0);
    expect(app).toHaveLength(1);
    expect(engine.bodies[0]).toBe(JSON.stringify({ units: [{ name: "app", js: app[0]!.js }] }));
    expect(out.text()).not.toContain("component");
  });

  test("vitral deploy sends the component unit before the app and lists what it adds", async () => {
    const p = componentProject({ "scenes/notes.ts": NOTES, "vitral.config.ts": helloConfig() });
    cleanups.push(p.cleanup);
    const engine = recorder();
    const out = capture();
    const err = capture();
    const code = await main(["deploy"], { stdout: out, stderr: err, env, cwd: p.root }, { deps: deps(p.root, engine.client) });
    expect(err.text()).toBe("");
    expect(code).toBe(0);
    expect(engine.urls).toEqual(["http://x/admin/deploy"]);
    const units = engine.units(0);
    expect(units.map((u) => u.name)).toEqual(["hello", "app"]);
    expect(units[0]!.manifest).toEqual({
      name: "hello",
      package: "@acme/hello",
      version: "0.1.0",
      mode: "library",
      engine: { requires: ["components-v1"] },
    });
    expect(units[0]!.js).toContain('"hello:ping"');
    expect(units[0]!.js).not.toContain("listNotes");
    expect(units[1]!.js).toContain('"listNotes"');
    expect(units[1]!.js).not.toContain("hello:ping");
    expect("manifest" in units[1]!).toBe(false);
    // `hello()` without options: the unit has no `options` key.
    expect(engine.bodies[0]).not.toContain("options");
    expect(Object.keys(units[0]!)).toEqual(["name", "js", "manifest"]);
    expect(out.text()).toContain("deployed abababababab (3 functions)");
    expect(out.text()).toContain("  component hello@0.1.0 (library, @acme/hello): 1 public function: hello:ping\n");
  });

  test("vitral codegen sends the same units to the dry-run route and prints no component list", async () => {
    const p = componentProject({ "scenes/notes.ts": NOTES, "vitral.config.ts": helloConfig() });
    cleanups.push(p.cleanup);
    const engine = recorder();
    const out = capture();
    expect(await main(["codegen"], { stdout: out, stderr: capture(), env, cwd: p.root }, { deps: deps(p.root, engine.client) })).toBe(0);
    expect(engine.urls).toEqual(["http://x/admin/codegen"]);
    expect(engine.units(0).map((u) => u.name)).toEqual(["hello", "app"]);
    expect(out.text()).not.toContain("component hello");
  });

  test("the default deps read vitral.config.ts too", async () => {
    const p = componentProject({ "scenes/notes.ts": NOTES, "vitral.config.ts": helloConfig() });
    cleanups.push(p.cleanup);
    const engine = recorder();
    // No `project` in the deps: the run reads the config of cwd itself.
    const code = await main(["deploy"], { stdout: capture(), stderr: capture(), env, cwd: p.root }, {
      deps: { client: engine.client, bundle: bundleScenes, writeTypes, cwd: p.root },
    });
    expect(code).toBe(0);
    expect(engine.units(0).map((u) => u.name)).toEqual(["hello", "app"]);
  });

  test("engine component errors are printed with their code and a hint", async () => {
    const p = componentProject({ "scenes/notes.ts": NOTES, "vitral.config.ts": helloConfig() });
    cleanups.push(p.cleanup);
    for (const [code, message] of [
      ["component_load_error", 'unit "app": function "hello:x" is inside the namespace of component "hello"'],
      ["invalid_manifest", 'unit "hello": manifest: "schemaVersion" must be a non-negative integer'],
    ] as const) {
      const engine = recorder(() => ({ status: 400, text: JSON.stringify({ error: message, code }) }));
      const err = capture();
      expect(await main(["deploy"], { stdout: capture(), stderr: err, env, cwd: p.root }, { deps: deps(p.root, engine.client) })).toBe(1);
      expect(err.text()).toContain(`deploy failed: HTTP 400 ${code}\n${message}\n`);
      expect(err.text()).toMatch(code === "invalid_manifest" ? /vitral\.component\.json was refused/ : /each finding names the unit/);
    }
  });

  test("a broken config or duplicate names fail before any request", async () => {
    const p = componentProject({
      "scenes/notes.ts": NOTES,
      "vitral.config.ts": `import { defineProject } from "@vitral-dev/cli/config";
import hello from "@acme/hello/component";
export default defineProject({ components: [hello({ greeting: "a" }), hello({ greeting: "b" })] });
`,
    });
    cleanups.push(p.cleanup);
    const engine = recorder();
    const err = capture();
    expect(await main(["deploy"], { stdout: capture(), stderr: err, env, cwd: p.root }, { deps: deps(p.root, engine.client) })).toBe(1);
    expect(engine.bodies).toHaveLength(0);
    expect(err.text()).toMatch(/deploy failed: vitral\.config\.ts: defineProject: the component at .* is listed twice/);
  });

  test("the 2 MiB limit applies to the JS of all units together", () => {
    const bundle = (bytes: number): Bundle => ({ js: "", bytes, entries: [], inputs: [] });
    const unit = (name: string, bytes: number) => ({ component: { name } as ComponentUnit["component"], bundle: bundle(bytes) });
    expect(() => checkTotalSize(bundle(2 * 1024 * 1024), [])).not.toThrow();
    expect(() => checkTotalSize(bundle(1024 * 1024), [unit("a", 1024 * 1024)])).not.toThrow();
    expect(() => checkTotalSize(bundle(1024 * 1024), [unit("a", 1024 * 1024), unit("b", 1)])).toThrow(
      /bundle too large: 2097153 bytes of JS across 3 units \(a 1048576, b 1, app 1048576\)/,
    );
  });
});

describe("vitral dev with components", () => {
  function configFor(root: string): Config {
    return { command: "dev", url: "http://x", token: TOKEN, scenesDir: join(root, "scenes"), generatedDir: join(root, "generated") };
  }

  test("an app save rebundles the app only; a config change reloads it and rebundles the components", async () => {
    const p = componentProject({ "scenes/notes.ts": NOTES, "vitral.config.ts": helloConfig() });
    cleanups.push(p.cleanup);
    const engine = recorder();
    const componentBundles: string[] = [];
    let appBundles = 0;
    const project = new ProjectSession(p.root, {
      bundle: async (entry: string, cwd: string, label: string, optionsJson: string) => {
        componentBundles.push(entry);
        return bundleEntry(entry, cwd, label, optionsJson);
      },
    });
    let saveApp: (file: string | null) => void = () => {};
    let changeConfig: () => void = () => {};
    const watch: WatchFn = (_root, onChange) => {
      saveApp = onChange;
      return { close() {} };
    };
    const watchConfig: WatchConfigFn = (root, onChange) => {
      expect(root).toBe(p.root);
      changeConfig = onChange;
      return { close() {} };
    };
    const stop = Promise.withResolvers<void>();
    const out = capture();
    const running = dev(
      configFor(p.root),
      deps(p.root, engine.client, {
        project,
        bundle: async (dir, cwd) => {
          appBundles++;
          return bundleScenes(dir, cwd);
        },
      }),
      new Reporter(out, capture()),
      { stop: stop.promise, watch, watchConfig, debounceMs: 10 },
    );
    await until(() => engine.bodies.length === 1);
    expect(engine.units(0).map((u) => u.name)).toEqual(["hello", "app"]);
    expect(componentBundles).toHaveLength(1);
    expect(appBundles).toBe(1);

    // Two app saves: the app is rebundled, the component bundle is reused (same script sent).
    for (const [i, name] of ["listNotesV2", "listNotesV3"].entries()) {
      writeFileSync(join(p.root, "scenes/notes.ts"), NOTES.replace("listNotes", name));
      saveApp("notes.ts");
      await until(() => engine.bodies.length === i + 2);
      expect(engine.units(i + 1)[1]!.js).toContain(name);
      expect(engine.units(i + 1)[0]!.js).toBe(engine.units(0)[0]!.js);
    }
    expect(componentBundles).toHaveLength(1);
    expect(appBundles).toBe(3);

    // The config changes (an option): reload and rebundle the component.
    writeFileSync(join(p.root, "vitral.config.ts"), helloConfig('{ greeting: "hi" }'));
    changeConfig();
    await until(() => engine.bodies.length === 4);
    expect(componentBundles).toHaveLength(2);
    expect(engine.units(3).map((u) => u.name)).toEqual(["hello", "app"]);
    expect(engine.units(3)[0]!.options).toEqual({ greeting: "hi" });
    expect(engine.units(3)[0]!.js).toContain('greeting: "hi"');

    // The config drops the component: app-only again, without a restart.
    writeFileSync(join(p.root, "vitral.config.ts"), `export default {};\n`);
    changeConfig();
    await until(() => engine.bodies.length === 5);
    expect(engine.units(4).map((u) => u.name)).toEqual(["app"]);

    // dev prints one line per deploy, not the component list.
    expect(out.text()).not.toContain("component hello");
    stop.resolve();
    expect(await running).toBe(0);
  });

  test("a broken config is reported and the next config save recovers", async () => {
    const p = componentProject({ "scenes/notes.ts": NOTES, "vitral.config.ts": "export default {" });
    cleanups.push(p.cleanup);
    const engine = recorder();
    let changeConfig: () => void = () => {};
    const err = capture();
    const stop = Promise.withResolvers<void>();
    const running = dev(configFor(p.root), deps(p.root, engine.client), new Reporter(capture(), err), {
      stop: stop.promise,
      watch: () => ({ close() {} }),
      watchConfig: (_root, onChange) => {
        changeConfig = onChange;
        return { close() {} };
      },
      debounceMs: 10,
    });
    await until(() => err.text().includes("deploy failed: vitral.config.ts:"));
    expect(engine.bodies).toHaveLength(0);
    writeFileSync(join(p.root, "vitral.config.ts"), helloConfig());
    changeConfig();
    await until(() => engine.bodies.length === 1);
    expect(engine.units(0).map((u) => u.name)).toEqual(["hello", "app"]);
    stop.resolve();
    expect(await running).toBe(0);
  });

  test("the real config watcher sees vitral.config.ts change", async () => {
    const p = componentProject({ "scenes/notes.ts": NOTES, "vitral.config.ts": helloConfig() });
    cleanups.push(p.cleanup);
    const engine = recorder();
    const stop = Promise.withResolvers<void>();
    const running = dev(configFor(p.root), deps(p.root, engine.client), new Reporter(capture(), capture()), {
      stop: stop.promise,
      watch: () => ({ close() {} }),
      debounceMs: 20,
    });
    await until(() => engine.bodies.length === 1);
    await sleep(100);
    writeFileSync(join(p.root, "vitral.config.ts"), "export default {};\n");
    await until(() => engine.bodies.length === 2, 10000);
    expect(engine.units(1).map((u) => u.name)).toEqual(["app"]);
    stop.resolve();
    expect(await running).toBe(0);
  });
});
