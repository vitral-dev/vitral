import { existsSync, readdirSync, readFileSync, statSync } from "node:fs";
import { join } from "node:path";
import { expect, test } from "bun:test";

const root = join(import.meta.dir, "..");

function walk(dir: string, out: string[] = []): string[] {
  for (const name of readdirSync(dir)) {
    if (name === "node_modules" || name === "test") continue;
    const path = join(dir, name);
    if (statSync(path).isDirectory()) walk(path, out);
    else if (name === "bun.lock" || name === "package-lock.json") continue;
    else out.push(path);
  }
  return out;
}

test("the package pins the grid and keeps the core free of UI dependencies", () => {
  const pkg = JSON.parse(readFileSync(join(root, "package.json"), "utf8")) as {
    name: string;
    private: boolean;
    version: string;
    license: string;
    type: string;
    dependencies?: Record<string, string>;
    devDependencies?: Record<string, string>;
    peerDependencies?: Record<string, string>;
    peerDependenciesMeta?: Record<string, { optional?: boolean }>;
    exports: Record<string, string>;
    repository: { directory: string };
    scripts: { test: string };
  };
  expect(pkg.name).toBe("@vitral-dev/data-browser");
  expect(pkg.private).toBe(true);
  expect(pkg.version).toBe("0.0.0");
  expect(pkg.license).toBe("AGPL-3.0-only");
  expect(pkg.type).toBe("module");
  expect(pkg.repository.directory).toBe("ui/data-browser");
  expect(pkg.scripts.test).toBe("bun test");
  expect(pkg.exports["./core"]).toBe("./src/core/index.ts");
  expect(pkg.exports["./react"]).toBe("./src/react/index.ts");
  expect(pkg.exports["./styles.css"]).toBe("./src/styles.css");
  expect(pkg.exports["./messages/*"]).toBe("./messages/*");
  expect(pkg.dependencies).toEqual({ "react-data-grid": "7.0.0-beta.63" });
  expect(pkg.peerDependencies).toEqual({ react: "^19.2", "react-dom": "^19.2" });
  expect(pkg.peerDependenciesMeta).toEqual({ react: { optional: true }, "react-dom": { optional: true } });
  expect(pkg.devDependencies?.react).toBe("19.2.4");
  expect(pkg.devDependencies?.["react-dom"]).toBe("19.2.4");
  expect(existsSync(join(root, "bun.lock"))).toBe(true);
  expect(existsSync(join(root, "package-lock.json"))).toBe(false);
  const allowed = new Set([
    "react-data-grid",
    "react",
    "react-dom",
    "@happy-dom/global-registrator",
    "@testing-library/dom",
    "@testing-library/react",
    "@types/react",
    "@types/react-dom",
  ]);
  const listed = Object.keys({ ...pkg.dependencies, ...pkg.devDependencies, ...pkg.peerDependencies });
  for (const name of listed) expect(allowed.has(name)).toBe(true);
  const tsconfig = JSON.parse(readFileSync(join(root, "tsconfig.json"), "utf8")) as { compilerOptions: { strict: boolean } };
  expect(tsconfig.compilerOptions.strict).toBe(true);
  const coreDir = join(root, "src", "core");
  for (const path of walk(coreDir)) {
    const text = readFileSync(path, "utf8");
    expect(text.includes("react-data-grid")).toBe(false);
    expect(/from ["']react["']/.test(text)).toBe(false);
  }
});

test("no raw hex colors in the package", () => {
  const color = /#[0-9a-fA-F]{3,8}\b/;
  const hits: string[] = [];
  for (const path of walk(root)) {
    const text = readFileSync(path, "utf8");
    if (color.test(text)) hits.push(path);
  }
  expect(hits).toEqual([]);
  const css = readFileSync(join(root, "src", "styles.css"), "utf8");
  expect(css.includes("--rdg-color: var(--foreground)")).toBe(true);
  expect(css.includes("light-dark(")).toBe(false);
});
