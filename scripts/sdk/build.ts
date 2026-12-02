// Builds the SDK packages into each package's `dist/`: ESM bundles (Bun.build, one file per entry
// plus shared chunks) and `.d.ts` files (tsc, declarations only). Nothing is published here: these
// packages stay `private: true` and `0.0.0` (the CLI is built by its own cli/build.ts);
// scripts/sdk/pack.sh packs and checks the tarballs.
//
//   cd scripts/sdk && bun install --frozen-lockfile && bun build.ts
//
// Sibling packages (`@vitral-dev/client`, `@vitral-dev/auth`, `@vitral-dev/orgs`) stay bare imports
// in the output: they are peer dependencies. For the declarations, they resolve to the sibling's
// freshly built `dist/*.d.ts`, so the packages build in dependency order.
import { existsSync, mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

const repo = resolve(import.meta.dir, "../..");
const tools = join(import.meta.dir, "node_modules");

interface Pkg {
  /** Package directory, relative to the repo root. */
  dir: string;
  /** Directory the entries (and the dist layout) are relative to, inside `dir`. */
  root: string;
  /** Entry sources, relative to `root`. `dist/<entry without extension>.{js,d.ts}`. */
  entries: string[];
  /** Node built-ins some entry loads lazily (kept external). */
  node?: boolean;
  /** Declarations of the sibling packages this one imports, from the repo root. */
  siblings?: Record<string, string>;
}

const client = { "@vitral-dev/client": "client/dist/vitral.d.ts" };

export const PACKAGES: Pkg[] = [
  { dir: "client", root: ".", entries: ["vitral.ts", "react.tsx", "http.ts"] },
  { dir: "client/orgs", root: ".", entries: ["index.ts"], siblings: client },
  { dir: "client/auth", root: ".", entries: ["index.ts", "react.tsx", "server/index.ts"], node: true, siblings: client },
  {
    dir: "ui/auth-ui",
    root: "src",
    entries: ["core/index.ts", "react/index.ts", "adapters/vitral.ts", "adapters/better-auth.ts", "orgs/index.ts"],
    siblings: {
      ...client,
      "@vitral-dev/auth": "client/auth/dist/index.d.ts",
      "@vitral-dev/orgs": "client/orgs/dist/index.d.ts",
    },
  },
];

const USE_CLIENT = /^\s*["']use client["'];?/;

async function bundle(pkg: Pkg, dist: string): Promise<void> {
  const root = join(repo, pkg.dir, pkg.root);
  const result = await Bun.build({
    entrypoints: pkg.entries.map((e) => join(root, e)),
    root,
    outdir: dist,
    target: "browser",
    format: "esm",
    splitting: true,
    // react, react-dom and the sibling `@vitral-dev/*` packages are peers: never bundled.
    packages: "external",
    external: ["@vitral-dev/*", ...(pkg.node ? ["node:*"] : [])],
    naming: { entry: "[dir]/[name].[ext]", chunk: "chunks/[name]-[hash].[ext]" },
    // `react/jsx-runtime`, not `react/jsx-dev-runtime`.
    jsx: { runtime: "automatic", importSource: "react", development: false },
    minify: false,
    sourcemap: "none",
  });
  if (!result.success) {
    for (const log of result.logs) console.error(log);
    throw new Error(`bundle failed: ${pkg.dir}`);
  }
  for (const output of result.outputs) {
    const js = await output.text();
    if (/jsx-dev-runtime/.test(js)) throw new Error(`${output.path}: imports react/jsx-dev-runtime`);
    // Bun turns `export * from "<external>"` inside a bundled module into a side-effect import plus
    // a `__reExport` of an undefined name. Re-export by name instead (ui/auth-ui/src/vitral/auth-client.ts).
    if (/^import\s*["'][^"'.][^"']*["'];?$/m.test(js) && /__reExport\(/.test(js)) {
      throw new Error(`${output.path}: \`export *\` from an external package; re-export by name`);
    }
  }
  // React Server Components need `"use client"` at the top of the entry file itself.
  for (const entry of pkg.entries) {
    const src = readFileSync(join(root, entry), "utf8");
    if (!USE_CLIENT.test(src)) continue;
    const out = join(dist, entry.replace(/\.tsx?$/, ".js"));
    const js = readFileSync(out, "utf8");
    if (!USE_CLIENT.test(js)) writeFileSync(out, `"use client";\n${js}`);
  }
}

function declarations(pkg: Pkg, dist: string): void {
  const root = join(repo, pkg.dir, pkg.root);
  const paths: Record<string, string[]> = {
    react: [join(tools, "@types/react/index.d.ts")],
    "react/*": [join(tools, "@types/react/*")],
    "react-dom": [join(tools, "@types/react-dom/index.d.ts")],
    "react-dom/*": [join(tools, "@types/react-dom/*")],
  };
  for (const [name, file] of Object.entries(pkg.siblings ?? {})) {
    const abs = join(repo, file);
    if (!existsSync(abs)) throw new Error(`${pkg.dir}: build ${name} first (${file} is missing)`);
    paths[name] = [abs];
  }
  const config = {
    files: pkg.entries.map((e) => join(root, e)),
    compilerOptions: {
      strict: true,
      target: "ES2022",
      module: "ESNext",
      moduleResolution: "Bundler",
      jsx: "react-jsx",
      lib: ["ES2022", "DOM", "DOM.Iterable"],
      types: pkg.node ? ["node"] : [],
      typeRoots: [join(tools, "@types")],
      resolveJsonModule: true,
      declaration: true,
      emitDeclarationOnly: true,
      rootDir: root,
      outDir: dist,
      skipLibCheck: true,
      paths,
    },
  };
  const tmp = mkdtempSync(join(tmpdir(), "vitral-sdk-tsc-"));
  try {
    const file = join(tmp, "tsconfig.json");
    writeFileSync(file, JSON.stringify(config, null, 2));
    const tsc = Bun.spawnSync([join(tools, ".bin/tsc"), "-p", file], { stdout: "inherit", stderr: "inherit" });
    if (tsc.exitCode !== 0) throw new Error(`tsc failed: ${pkg.dir}`);
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
}

/** Every `exports` target of package.json must exist after the build. */
function checkExports(pkg: Pkg): void {
  const dir = join(repo, pkg.dir);
  const manifest = JSON.parse(readFileSync(join(dir, "package.json"), "utf8"));
  const missing: string[] = [];
  for (const [key, target] of Object.entries(manifest.exports as Record<string, unknown>)) {
    const targets = typeof target === "string" ? [target] : Object.values(target as Record<string, string>);
    for (const t of targets) {
      if (t.includes("*")) {
        if (!existsSync(join(dir, t.slice(0, t.indexOf("*"))))) missing.push(`${key}: ${t}`);
      } else if (!existsSync(join(dir, t)) || !statSync(join(dir, t)).isFile()) {
        missing.push(`${key}: ${t}`);
      }
    }
  }
  if (missing.length) throw new Error(`${pkg.dir}: exports without a built file:\n  ${missing.join("\n  ")}`);
}

if (import.meta.main) {
  if (!existsSync(join(tools, ".bin/tsc"))) {
    throw new Error("run `bun install --frozen-lockfile` in scripts/sdk first");
  }
  for (const pkg of PACKAGES) {
    const dist = join(repo, pkg.dir, "dist");
    rmSync(dist, { recursive: true, force: true });
    await bundle(pkg, dist);
    declarations(pkg, dist);
    checkExports(pkg);
    console.log(`built ${pkg.dir}/dist`);
  }
}
