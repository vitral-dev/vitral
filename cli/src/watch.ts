// Watches the scenes tree (subfolders included) with `fs.watch({ recursive: true })` from the
// standard library (Node 22 and Bun support it on Linux, macOS and Windows).
import { type FSWatcher, watch } from "node:fs";
import { isAbsolute, relative, resolve, sep } from "node:path";

const SOURCE = /\.(ts|js|mts|mjs|cts|cjs)$/;
const IGNORED_DIRS = new Set(["node_modules", "generated", ".git"]);

/**
 * Whether a change to `file` (relative to the watched `root`, or `null` when the platform did not
 * say) should trigger a deploy. Types, editor junk, `node_modules/`, `generated/`, dot folders and
 * the generated-types directory are ignored.
 */
export function isRelevant(file: string | null, root: string, generatedDir?: string): boolean {
  if (file === null || file === "") return true;
  const parts = file.split(/[\\/]/);
  const name = parts[parts.length - 1]!;
  for (const dir of parts.slice(0, -1)) {
    if (IGNORED_DIRS.has(dir) || dir.startsWith(".")) return false;
  }
  if (generatedDir !== undefined) {
    const rel = relative(generatedDir, resolve(root, file));
    if (rel === "" || (!rel.startsWith("..") && !isAbsolute(rel))) return false;
  }
  if (name.startsWith(".") || name.startsWith("#") || name.endsWith("~")) return false;
  if (name.endsWith(".d.ts")) return false;
  return SOURCE.test(name);
}

export interface Watcher {
  close(): void;
}

/** Calls `onChange` for every relevant change under `root`; `onError` if the watcher dies. */
export function watchTree(
  root: string,
  onChange: (file: string | null) => void,
  onError: (err: Error) => void,
  generatedDir?: string,
): Watcher {
  const watcher: FSWatcher = watch(root, { recursive: true }, (_event, filename) => {
    const file = filename === null ? null : String(filename).split(sep).join("/");
    if (isRelevant(file, root, generatedDir)) onChange(file);
  });
  watcher.on("error", onError);
  return { close: () => watcher.close() };
}
