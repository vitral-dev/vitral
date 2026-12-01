// Builds the CLI into dist/vitral.js: one ESM file for Node 22+ with a `#!/usr/bin/env node` line.
// esbuild stays a dependency (it ships a native binary per platform), never bundled.
//
//   cd cli && bun install --frozen-lockfile && bun run build
import { chmodSync, readFileSync, rmSync } from "node:fs";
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
