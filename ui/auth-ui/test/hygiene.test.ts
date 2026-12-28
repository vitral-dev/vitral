// What the package may and may not import, and what package.json may declare.
import { expect, test } from "bun:test";
import { existsSync, readdirSync, readFileSync, statSync } from "node:fs";
import { join, relative, resolve } from "node:path";

const root = resolve(import.meta.dir, "..");

function sources(dir: string): string[] {
  const out: string[] = [];
  for (const name of readdirSync(dir)) {
    const path = join(dir, name);
    if (statSync(path).isDirectory()) out.push(...sources(path));
    else if (/\.(ts|tsx)$/.test(name)) out.push(path);
  }
  return out;
}

function importsOf(text: string): string[] {
  return [...text.matchAll(/(?:import|export)\s[^;]*?from\s+["']([^"']+)["']|import\(\s*["']([^"']+)["']\s*\)/g)].map((m) => m[1] ?? m[2]);
}

const files = sources(join(root, "src"));

test("src imports stay inside the open dependency set", () => {
  const allowed = [
    /^\.{1,2}\//,
    /^react$/,
    /^react\/jsx-runtime$/,
    /^@vitral-dev\/auth$/,
    /^@vitral-dev\/orgs$/,
  ];
  const bad: string[] = [];
  for (const file of files) {
    for (const spec of importsOf(readFileSync(file, "utf8"))) {
      if (!allowed.some((pattern) => pattern.test(spec))) bad.push(`${relative(root, file)}: ${spec}`);
    }
  }
  expect(bad).toEqual([]);
});

test("only src/vitral/auth-client.ts imports @vitral-dev/auth, and only the Vitral adapters import it", () => {
  const reach: string[] = [];
  const c1Users: string[] = [];
  for (const file of files) {
    const rel = relative(root, file);
    for (const spec of importsOf(readFileSync(file, "utf8"))) {
      if (spec.includes("client/auth") || /^@vitral-dev\/auth(\/|$)/.test(spec)) reach.push(rel);
      if (/vitral\/auth-client$/.test(spec)) c1Users.push(rel);
    }
  }
  expect(reach).toEqual(["src/vitral/auth-client.ts"]);
  expect([...new Set(c1Users)].sort()).toEqual(["src/adapters/vitral-account.ts", "src/adapters/vitral-errors.ts", "src/adapters/vitral.ts"]);
});

test("core and the react entry do not load the auth client or an adapter", () => {
  for (const file of files) {
    const rel = relative(root, file);
    if (!rel.startsWith("src/core/") && !rel.startsWith("src/react/")) continue;
    for (const spec of importsOf(readFileSync(file, "utf8"))) {
      expect(spec.includes("adapters/") || spec.includes("vitral/auth-client")).toBe(false);
    }
  }
});

test("core has no React; the react entry starts with use client", () => {
  for (const file of files.filter((f) => relative(root, f).startsWith("src/core/"))) {
    for (const spec of importsOf(readFileSync(file, "utf8"))) expect(spec.startsWith("react")).toBe(false);
  }
  expect(readFileSync(join(root, "src/react/index.ts"), "utf8").startsWith('"use client";')).toBe(true);
});

test("src reaches other packages by name, never by a relative path outside the package", () => {
  const bad: string[] = [];
  for (const file of files) {
    for (const spec of importsOf(readFileSync(file, "utf8"))) {
      if (spec.startsWith(".") && !resolve(file, "..", spec).startsWith(root + "/")) bad.push(`${relative(root, file)}: ${spec}`);
    }
  }
  expect(bad).toEqual([]);
});

test("package.json: private 0.0.0 MIT, no dependencies, optional sibling peers, the exact dev dep versions", () => {
  const pkg = JSON.parse(readFileSync(join(root, "package.json"), "utf8"));
  expect(pkg.private).toBe(true);
  expect(pkg.version).toBe("0.0.0");
  expect(pkg.license).toBe("MIT");
  expect(pkg.publishConfig).toBeUndefined();
  expect(pkg.dependencies).toBeUndefined();
  expect(pkg.peerDependencies).toEqual({
    "@vitral-dev/auth": "0.0.0",
    "@vitral-dev/orgs": "0.0.0",
    react: "^19.2",
    "react-dom": "^19.2",
  });
  // Only the `vitral` adapter and the `orgs` entry need them: Better Auth users install neither.
  expect(pkg.peerDependenciesMeta).toEqual({
    "@vitral-dev/auth": { optional: true },
    "@vitral-dev/orgs": { optional: true },
  });
  expect(pkg.devDependencies).toEqual({
    "@happy-dom/global-registrator": "21.0.4",
    "@testing-library/dom": "10.4.2",
    "@testing-library/react": "16.3.3",
    "@types/react": "19.2.14",
    "@types/react-dom": "19.2.3",
    react: "19.2.4",
    "react-dom": "19.2.4",
  });
  // Every entry points at the build (scripts/sdk/build.ts) and has a source behind it.
  for (const [key, target] of Object.entries(pkg.exports as Record<string, string | { types: string; default: string }>)) {
    if (typeof target === "string") {
      expect(target.includes("*")).toBe(true);
      continue;
    }
    expect(Object.keys(target)).toEqual(["types", "default"]);
    expect(target.types).toMatch(/^\.\/dist\/.+\.d\.ts$/);
    expect(target.default).toBe(target.types.replace(/\.d\.ts$/, ".js"));
    const source = join(root, "src", target.default.slice("./dist/".length).replace(/\.js$/, ""));
    const found = [".ts", ".tsx"].some((ext) => existsSync(source + ext));
    if (!found) throw new Error(`${key}: no source for ${target.default}`);
  }
  expect(pkg.files).toEqual(["dist", "messages", "styles", "LICENSE", "README.md"]);
});

test("the Claude stylesheet has the classes and the colors of the button, and loads nothing", () => {
  const css = readFileSync(join(root, "styles/claude-button.css"), "utf8");
  for (const part of [".claude-button {", ".claude-button-dark {", "#D97757", "#87867F", "#73726C"]) expect(css).toContain(part);
  expect(css).not.toMatch(/@import|url\(|!important/);
  // The components never import it: the app does, once.
  for (const file of files) expect(importsOf(readFileSync(file, "utf8")).filter((spec) => spec.endsWith(".css"))).toEqual([]);
});

test("no source logs anything", () => {
  for (const file of files) expect(readFileSync(file, "utf8")).not.toMatch(/console\./);
});
