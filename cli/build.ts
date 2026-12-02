// Builds the CLI into dist/vitral.js: one ESM file for Node 22+ with a `#!/usr/bin/env node` line.
// esbuild stays a dependency (it ships a native binary per platform), never bundled.
// Also builds the `@vitral-dev/cli/config` entry (src/define.ts) into dist/config.js and its
// declarations into dist/config.d.ts: what vitral.config.ts and component packages import.
// And copies src/component-globals.d.ts (`__VITRAL_OPTIONS__`) for component server code.
//
//   cd cli && bun install --frozen-lockfile && bun run build
import { chmodSync, copyFileSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const dist = join(import.meta.dir, "dist");
rmSync(dist, { recursive: true, force: true });
const result = await Bun.build({
  entrypoints: [join(import.meta.dir, "src/main.ts")],
  outdir: dist,
  naming: "vitral.js",
  target: "node",
  format: "esm",
  packages: "external",
  minify: false,
  sourcemap: "none",
});
if (!result.success) {
  for (const log of result.logs) console.error(log);
  process.exit(1);
}
const out = join(dist, "vitral.js");
const js = readFileSync(out, "utf8");
if (!js.startsWith("#!/usr/bin/env node\n")) throw new Error(`${out}: no #!/usr/bin/env node line`);
if (/\bBun\./.test(js)) throw new Error(`${out}: uses a Bun API; the CLI must run on Node`);
chmodSync(out, 0o755);
console.log(`built ${out}`);

// `@vitral-dev/cli/config`: no imports, no Node or Bun APIs (component packages import it too).
const configResult = await Bun.build({
  entrypoints: [join(import.meta.dir, "src/define.ts")],
  outdir: dist,
  naming: "config.js",
  target: "node",
  format: "esm",
  minify: false,
  sourcemap: "none",
});
if (!configResult.success) {
  for (const log of configResult.logs) console.error(log);
  process.exit(1);
}
const configOut = join(dist, "config.js");
const configJs = readFileSync(configOut, "utf8");
if (/^\s*import\b|\brequire\(|\bBun\./m.test(configJs)) throw new Error(`${configOut}: must not import anything`);

const tmp = mkdtempSync(join(tmpdir(), "vitral-cli-dts-"));
try {
  const tsconfig = join(tmp, "tsconfig.json");
  writeFileSync(
    tsconfig,
    JSON.stringify({
      files: [join(import.meta.dir, "src/define.ts")],
      compilerOptions: {
        strict: true,
        target: "ES2022",
        module: "NodeNext",
        moduleResolution: "NodeNext",
        lib: ["ES2022", "DOM"],
        types: [],
        declaration: true,
        emitDeclarationOnly: true,
        outDir: tmp,
        skipLibCheck: true,
      },
    }),
  );
  const tsc = Bun.spawnSync([join(import.meta.dir, "node_modules/.bin/tsc"), "-p", tsconfig], {
    stdout: "inherit",
    stderr: "inherit",
  });
  if (tsc.exitCode !== 0) throw new Error("tsc failed: src/define.ts declarations");
  copyFileSync(join(tmp, "define.d.ts"), join(dist, "config.d.ts"));
} finally {
  rmSync(tmp, { recursive: true, force: true });
}
console.log(`built ${configOut} and ${join(dist, "config.d.ts")}`);

// `@vitral-dev/cli/component-globals`: declarations only (`__VITRAL_OPTIONS__`).
copyFileSync(join(import.meta.dir, "src/component-globals.d.ts"), join(dist, "component-globals.d.ts"));
console.log(`copied ${join(dist, "component-globals.d.ts")}`);
