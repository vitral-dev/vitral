// Bundles the scene files into the one JavaScript *script* the engine evaluates as the `app` unit,
// and a component's server entry into the script of its own unit (`bundleEntry`), with the same rules.
// A component bundle also has its installation options inlined as `__VITRAL_OPTIONS__`.
//
// Entries are the top-level `*.ts` files of the scenes directory except `*.d.ts`, sorted by name,
// like the engine's `script::load_dir`. A synthetic entry imports them in that order, and esbuild
// follows their relative imports (subfolders too) and strips the types. The output is an IIFE: no
// `import` or `export` is left, and every top-level `query(...)`, `mutation(...)`, `defineTable(...)`
// still runs when the engine evaluates the script.
//
// npm packages (bare specifiers, including `node:*`) are not bundled yet: they fail here, before
// anything is sent, naming the specifier and the file. No source maps either.
import { existsSync, readdirSync, statSync } from "node:fs";
import { dirname, isAbsolute, join, relative, resolve } from "node:path";

import type { Message, Plugin } from "esbuild";

import { OPTIONS_GLOBAL } from "./options.ts";

/** Largest bundle the engine accepts (`deploy::MAX_BUNDLE_BYTES`), in bytes of JS. */
export const MAX_BUNDLE_BYTES = 2 * 1024 * 1024;

export const ENTRY_NAME = "<vitral-scenes-entry>";

export interface BundleMessage {
  text: string;
  /** Path as esbuild prints it (relative to the working directory). */
  file?: string;
  line?: number;
  column?: number;
  lineText?: string;
}

/** The scenes could not be bundled. `messages` carry file and line when esbuild has them. */
export class BundleError extends Error {
  override name = "BundleError";
  constructor(
    message: string,
    readonly messages: BundleMessage[] = [],
  ) {
    super(message);
  }
}

export interface Bundle {
  js: string;
  bytes: number;
  /** Absolute paths of the top-level entry files, in load order. */
  entries: string[];
  /** Absolute paths of every source file in the bundle (entries and what they import). */
  inputs: string[];
}

/** The top-level `*.ts` files of `dir` except `*.d.ts`, sorted like the engine sorts them. */
export function sceneEntries(dir: string): string[] {
  if (!existsSync(dir) || !statSync(dir).isDirectory()) {
    throw new BundleError(`scenes directory not found: ${dir}`);
  }
  const names = readdirSync(dir, { withFileTypes: true })
    .filter((entry) => entry.isFile() && entry.name.endsWith(".ts") && !entry.name.endsWith(".d.ts"))
    .map((entry) => entry.name);
  // Byte order, like Rust's `sort` over paths.
  names.sort((a, b) => Buffer.compare(Buffer.from(a), Buffer.from(b)));
  if (names.length === 0) throw new BundleError(`no scenes in ${dir} (expected top-level *.ts files)`);
  return names.map((name) => join(dir, name));
}

export function isLocal(specifier: string): boolean {
  return (
    specifier === "." ||
    specifier === ".." ||
    specifier.startsWith("./") ||
    specifier.startsWith("../") ||
    isAbsolute(specifier)
  );
}

export function npmNotSupported(specifier: string): string {
  return (
    `cannot import "${specifier}": npm packages and Node built-ins in functions are not supported yet. ` +
    "Import local files with a relative path (./file.ts)."
  );
}

/** Refuses every bare specifier: only relative (or absolute) local files are bundled. */
const localOnly: Plugin = {
  name: "vitral-local-only",
  setup(build) {
    build.onResolve({ filter: /.*/ }, (args) => {
      if (args.kind === "entry-point" || isLocal(args.path)) return undefined;
      return { errors: [{ text: npmNotSupported(args.path) }] };
    });
  },
};

function toMessage(message: Message): BundleMessage {
  const out: BundleMessage = { text: message.text };
  if (message.location) {
    out.file = message.location.file;
    out.line = message.location.line;
    out.column = message.location.column;
    out.lineText = message.location.lineText;
  }
  return out;
}

/** Formats one message as `file:line:column: text`, plus the source line when there is one. */
export function formatBundleMessage(message: BundleMessage): string {
  if (message.file === undefined || message.line === undefined) return `error: ${message.text}`;
  const where = `${message.file}:${message.line}:${(message.column ?? 0) + 1}`;
  let out = `${where}: error: ${message.text}`;
  if (message.lineText !== undefined && message.lineText !== "") {
    out += `\n    ${message.lineText}`;
    if (message.column !== undefined) out += `\n    ${" ".repeat(message.column)}^`;
  }
  return out;
}

/**
 * Bundles `entries` (absolute files, imported in that order) into one script. `dir` is where the
 * synthetic entry resolves them from. `label` prefixes the error messages (empty for the app).
 * Throws `BundleError`.
 */
async function bundleFiles(
  entries: string[],
  dir: string,
  cwd: string,
  label: string,
  define?: Record<string, string>,
): Promise<Bundle> {
  const contents = entries
    .map((file) => `import ${JSON.stringify(`./${relative(dir, file).split("\\").join("/")}`)};`)
    .join("\n");
  // Loaded lazily so `vitral --help` does not pay for esbuild.
  const esbuild = await import("esbuild");
  let result: Awaited<ReturnType<typeof esbuild.build<{ write: false; metafile: true }>>>;
  try {
    result = await esbuild.build({
      stdin: { contents, resolveDir: dir, sourcefile: ENTRY_NAME, loader: "ts" },
      absWorkingDir: cwd,
      bundle: true,
      write: false,
      metafile: true,
      format: "iife",
      platform: "neutral",
      target: "es2022",
      sourcemap: false,
      legalComments: "none",
      charset: "utf8",
      logLevel: "silent",
      plugins: [localOnly],
      ...(define === undefined ? {} : { define }),
    });
  } catch (err) {
    const failure = err as { errors?: Message[] };
    if (Array.isArray(failure.errors) && failure.errors.length > 0) {
      const messages = failure.errors.map(toMessage);
      throw new BundleError(`${label}bundling failed with ${messages.length} error(s)`, messages);
    }
    throw new BundleError(`${label}bundling failed: ${err instanceof Error ? err.message : String(err)}`);
  }
  const output = result.outputFiles[0];
  if (output === undefined) throw new BundleError(`${label}bundling produced no output`);
  const js = output.text;
  const bytes = Buffer.byteLength(js, "utf8");
  if (bytes > MAX_BUNDLE_BYTES) {
    throw new BundleError(
      `${label}bundle too large: ${bytes} bytes (the engine accepts up to ${MAX_BUNDLE_BYTES} bytes of JS)`,
    );
  }
  const inputs = Object.keys(result.metafile.inputs)
    // Not files: the synthetic entry, and the module esbuild injects for an object `define`.
    .filter((path) => !path.includes(ENTRY_NAME) && !/^<define:[^>]*>$/.test(path))
    .map((path) => resolve(cwd, path));
  return { js, bytes, entries, inputs };
}

/** Bundles the scenes of `scenesDir` into one script (the `app` unit). Throws `BundleError`. */
export async function bundleScenes(scenesDir: string, cwd: string = process.cwd()): Promise<Bundle> {
  const dir = resolve(cwd, scenesDir);
  return bundleFiles(sceneEntries(dir), dir, cwd, "");
}

/**
 * Bundles one entry file (a component's server entry) into one script, with the same rules as the
 * scenes: relative imports only, an IIFE, no source maps. `label` (`component "hello": `) prefixes
 * its error messages. `optionsJson` (the component's checked installation options, `{}` without
 * any) replaces the global identifier `__VITRAL_OPTIONS__` as a constant literal (esbuild `define`).
 * Throws `BundleError`.
 */
export async function bundleEntry(
  entry: string,
  cwd: string = process.cwd(),
  label = "",
  optionsJson = "{}",
): Promise<Bundle> {
  const file = resolve(cwd, entry);
  if (!existsSync(file) || !statSync(file).isFile()) throw new BundleError(`${label}entry file not found: ${file}`);
  return bundleFiles([file], dirname(file), cwd, label, { [OPTIONS_GLOBAL]: optionsJson });
}
