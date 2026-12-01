/**
 * Strict type check of this package.
 *
 * `@vitral-dev/data-browser` ships TypeScript sources, so `tsc` also checks
 * them, under this package's stricter flags. Diagnostics inside
 * `node_modules/` belong to that package and its own checks; only files of
 * this package fail the build here.
 */

import { join, relative } from "node:path";
import ts from "typescript";

const root = join(import.meta.dir, "..");
const configPath = join(root, "tsconfig.json");
const read = ts.readConfigFile(configPath, ts.sys.readFile);
if (read.error) {
  console.error(ts.flattenDiagnosticMessageText(read.error.messageText, "\n"));
  process.exit(1);
}
const parsed = ts.parseJsonConfigFileContent(read.config, ts.sys, root);
const program = ts.createProgram({ rootNames: parsed.fileNames, options: parsed.options });
const all = ts.getPreEmitDiagnostics(program);

const own = all.filter((diagnostic) => !diagnostic.file || !diagnostic.file.fileName.includes("/node_modules/"));
const skipped = all.length - own.length;

for (const diagnostic of own) {
  const message = ts.flattenDiagnosticMessageText(diagnostic.messageText, "\n");
  if (diagnostic.file && diagnostic.start !== undefined) {
    const { line, character } = diagnostic.file.getLineAndCharacterOfPosition(diagnostic.start);
    console.error(`${relative(root, diagnostic.file.fileName)}(${line + 1},${character + 1}): ${message}`);
  } else {
    console.error(message);
  }
}
if (skipped > 0) console.log(`typecheck: ignored ${skipped} diagnostic(s) inside node_modules/`);
if (own.length > 0) {
  console.error(`typecheck: ${own.length} error(s)`);
  process.exit(1);
}
console.log(`typecheck: ok (${parsed.fileNames.length} files)`);
