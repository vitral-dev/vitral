// The package without an engine: the generated server entry is scenes/members.ts byte for byte,
// the manifest matches the package and the scene, and the factory builds a descriptor the CLI
// accepts. The engine-backed test is members.integration.test.ts.
import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

import { bundleEntry } from "../../../cli/src/bundle.ts";
import { defineComponent, defineProject } from "../../../cli/src/define.ts";
import { resolveComponent } from "../../../cli/src/project.ts";
import { buildServerEntry, SERVER_ENTRY, SOURCE } from "../build.ts";

const PACKAGE_DIR = fileURLToPath(new URL("..", import.meta.url));
const pkg = JSON.parse(readFileSync(`${PACKAGE_DIR}/package.json`, "utf8")) as Record<string, unknown>;
const manifest = JSON.parse(readFileSync(`${PACKAGE_DIR}/vitral.component.json`, "utf8")) as Record<string, unknown>;
const LEGACY = ["memberAdd", "memberSetRole", "memberRemove", "membersList"];

/** The same descriptor component.js builds, with `@vitral-dev/cli/config` taken from the sources. */
const members = defineComponent({
  manifest: new URL("../vitral.component.json", import.meta.url),
  entry: new URL("../server.ts", import.meta.url),
  optionKeys: [],
});

describe("generated server entry", () => {
  test("is byte-identical to scenes/members.ts", () => {
    buildServerEntry();
    expect(SERVER_ENTRY).toBe(`${PACKAGE_DIR}server.ts`);
    const source = readFileSync(SOURCE);
    const entry = readFileSync(SERVER_ENTRY);
    expect(entry.length).toBe(source.length);
    expect(entry.equals(source)).toBe(true);
  });

  test("component.js points at it and at the manifest", () => {
    const js = readFileSync(`${PACKAGE_DIR}/component.js`, "utf8");
    expect(js).toContain('new URL("./server.ts", import.meta.url)');
    expect(js).toContain('new URL("./vitral.component.json", import.meta.url)');
    expect(js).toContain("optionKeys: []");
  });
});

describe("manifest", () => {
  test("names the package and its version", () => {
    expect(manifest.name).toBe("members");
    expect(manifest.package).toBe(pkg.name);
    expect(manifest.version).toBe(pkg.version);
    expect(manifest.mode).toBe("library");
    expect(manifest.schemaVersion).toBe(1);
    expect(manifest.conflicts).toEqual(["orgs"]);
    expect(manifest.tables).toEqual({});
  });

  test("legacyNames are exactly the functions the scene registers", () => {
    const scene = readFileSync(SOURCE, "utf8");
    const registered = [...scene.matchAll(/^(?:query|mutation|action|internalQuery|internalMutation|internalAction)\("([^"]+)"/gm)].map(
      (m) => m[1],
    );
    expect([...registered].sort()).toEqual([...LEGACY].sort());
    expect(manifest.legacyNames).toEqual(LEGACY);
    // Nothing else the namespace rules would have to allow: one table named like the namespace,
    // its indexes, no routes, crons or migrations.
    expect([...scene.matchAll(/^defineTable\(\s*"([^"]+)"/gm)].map((m) => m[1])).toEqual(["members"]);
    expect([...scene.matchAll(/^index\("([^"]+)"/gm)].map((m) => m[1])).toEqual(["members", "members"]);
    expect(scene).not.toMatch(/^\s*(httpAction|cronJobs|migration|searchIndex|vectorIndex)\(/m);
  });

  test("the CLI reads it", () => {
    const resolved = resolveComponent(members());
    expect(resolved.name).toBe("members");
    expect(resolved.package).toBe("@vitral-dev/members");
    expect(resolved.options).toBeUndefined();
  });
});

describe("package", () => {
  test("ships the descriptor, its types, the manifest, the generated entry and the license", () => {
    expect(pkg.private).toBe(true);
    expect(pkg.version).toBe("0.0.0");
    expect(pkg.license).toBe("MIT");
    expect(pkg.files).toEqual(["component.js", "component.d.ts", "vitral.component.json", "server.ts", "LICENSE", "README.md"]);
    expect(pkg.exports).toEqual({
      "./component": { types: "./component.d.ts", default: "./component.js" },
      "./package.json": "./package.json",
    });
  });

  test("the factory takes no options", () => {
    expect(members().options).toEqual({});
    expect(() => members({ hooks: {} } as never)).toThrow('unknown component option "hooks" (accepted: none');
    expect(defineProject({ components: [members()] }).components).toHaveLength(1);
  });

  test("the server entry bundles as the component's own unit", async () => {
    buildServerEntry();
    const bundle = await bundleEntry(SERVER_ENTRY, PACKAGE_DIR, 'component "members": ', "{}");
    for (const name of LEGACY) expect(bundle.js).toContain(`"${name}"`);
    expect(bundle.js).not.toMatch(/^\s*(import|export)\b/m);
  });
});
