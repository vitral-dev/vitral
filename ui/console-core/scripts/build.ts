/**
 * Bundle the console UI into `dist/`:
 *
 *   dist/assets/main.js, dist/assets/main.css   (entry names, stable)
 *   dist/assets/grid.css                        (react-data-grid's stylesheet, unchanged)
 *   dist/favicon.svg                            (the official mark)
 *
 * Bun's CSS bundler inlines the fonts and logos referenced by `url()` into
 * main.css as `data:` URLs; the page CSP allows `data:` for fonts and images.
 *
 * `src/host/main.ts` serves these files.
 *
 * react-data-grid's stylesheet uses `@container … scroll-state(…)`, which
 * Bun's CSS parser rejects. The bundle stubs that one import and the file
 * is copied as is. It is entirely inside `@layer rdg`, so the unlayered
 * overrides in the data browser and console styles win in any order.
 */

import { copyFile, mkdir, rm } from "node:fs/promises";
import { join } from "node:path";
import type { BunPlugin } from "bun";

const root = join(import.meta.dir, "..");
const dist = join(root, "dist");
const GRID_CSS = "react-data-grid/lib/styles.css";

await rm(dist, { recursive: true, force: true });
await mkdir(join(dist, "assets"), { recursive: true });

const gridCssAsSeparateFile: BunPlugin = {
  name: "grid-css-as-separate-file",
  setup(build) {
    build.onResolve({ filter: /^react-data-grid\/lib\/styles\.css$/ }, () => ({ path: GRID_CSS, namespace: "grid-css" }));
    build.onLoad({ filter: /.*/, namespace: "grid-css" }, () => ({ contents: "", loader: "css" }));
  },
};

const result = await Bun.build({
  plugins: [gridCssAsSeparateFile],
  entrypoints: [join(root, "src/ui/main.tsx")],
  outdir: join(dist, "assets"),
  target: "browser",
  format: "esm",
  minify: true,
  sourcemap: "linked",
  naming: {
    entry: "[name].[ext]",
    chunk: "[name]-[hash].[ext]",
    asset: "[name]-[hash].[ext]",
  },
  publicPath: "/assets/",
  define: { "process.env.NODE_ENV": JSON.stringify("production") },
});

if (!result.success) {
  for (const log of result.logs) console.error(log);
  process.exit(1);
}

await copyFile(Bun.resolveSync(GRID_CSS, root), join(dist, "assets", "grid.css"));
await copyFile(join(root, "src/assets/brand/vitral-mark-traslape-a-ondark.svg"), join(dist, "favicon.svg"));

for (const output of result.outputs) {
  console.log(`${output.path.slice(root.length + 1)}  ${(output.size / 1024).toFixed(1)} KiB`);
}
