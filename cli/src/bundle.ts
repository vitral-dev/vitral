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
//
// A top-level file whose first statement is `"use node"` is not part of that script. Its actions run
// in a Node.js process, so the files that carry the directive are bundled apart, for `platform: "node"`
// as one ES module (`Bundle.node`): npm packages are bundled in and `node:*` stays external. A strict
// file cannot import a `"use node"` file (calls across tiers go through the engine by name): that is
// an error with the importing file and line. The same holds for a component's server entry, which
// can neither be a `"use node"` file nor import one: the Node module belongs to the app unit.
import { existsSync, readdirSync, readFileSync, statSync } from "node:fs";
import { dirname, isAbsolute, join, relative, resolve } from "node:path";

import type { Message, Plugin } from "esbuild";

import { OPTIONS_GLOBAL } from "./options.ts";

/** Largest bundle the engine accepts (`deploy::MAX_BUNDLE_BYTES`), in bytes of JS. */
export const MAX_BUNDLE_BYTES = 2 * 1024 * 1024;

/** Largest `"use node"` module the engine accepts (`deploy::MAX_NODE_BYTES`), in bytes of JS. */
export const MAX_NODE_BYTES = 4 * 1024 * 1024;

const NODE_ENTRY_NAME = "<vitral-node-entry>";

/** An ES module that has no `require` of its own needs one for the CommonJS packages bundled into it. */
const REQUIRE_SHIM =
  'import { createRequire as __vitralCreateRequire } from "node:module"; const require = __vitralCreateRequire(import.meta.url);';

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

export interface NodeBundle {
  /** One ES module: the `"use node"` files' exports are the actions. */
  js: string;
  bytes: number;
  /** Absolute paths of the `"use node"` files. */
  entries: string[];
}

export interface Bundle {
  js: string;
  bytes: number;
  /** Absolute paths of the top-level entry files of the script, in load order. */
  entries: string[];
  /** Absolute paths of every source file in the bundle (entries and what they import). */
  inputs: string[];
  /** The `"use node"` files, bundled apart. Absent when there are none. */
  node?: NodeBundle;
}

/**
 * Does the first statement of `source` read `"use node"`? Whitespace and comments may come before it.
 * A text check, like the engine's lint: it does not parse the file.
 */
export function hasNodeDirective(source: string): boolean {
  let rest = source.replace(/^﻿/, "");
  for (;;) {
    rest = rest.replace(/^\s+/, "");
    if (rest.startsWith("//")) {
      const end = rest.indexOf("\n");
      rest = end < 0 ? "" : rest.slice(end + 1);
    } else if (rest.startsWith("/*")) {
      const end = rest.indexOf("*/");
      if (end < 0) return false;
      rest = rest.slice(end + 2);
    } else break;
  }
  return /^(["'])use node\1\s*(;|\r?\n|$)/.test(rest);
}

function isNodeFile(file: string): boolean {
  try {
    return statSync(file).isFile() && hasNodeDirective(readFileSync(file, "utf8"));
  } catch {
    return false;
  }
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

/**
 * A file of the script cannot import a `"use node"` file: that code would load in every strict
 * isolate, and the Node action is not reachable from there anyway. The error names the importing
 * file and the line of the import.
 */
function noNodeImports(cwd: string): Plugin {
  return {
    name: "vitral-no-node-imports",
    setup(build) {
      build.onResolve({ filter: /.*/ }, async (args) => {
        if (args.kind === "entry-point" || args.pluginData?.vitralProbe === true || !isLocal(args.path)) {
          return undefined;
        }
        // Where the specifier points, through esbuild's own resolution (extensions, index files).
        const found = await build.resolve(args.path, {
          kind: args.kind,
          importer: args.importer,
          resolveDir: args.resolveDir,
          pluginData: { vitralProbe: true },
        });
        if (found.errors.length > 0 || found.external || !isNodeFile(found.path)) return undefined;
        const text = existsSync(args.importer) ? readFileSync(args.importer, "utf8") : "";
        const lines = text.split("\n");
        const quoted = [`"${args.path}"`, `'${args.path}'`];
        const at = lines.findIndex((line) => quoted.some((q) => line.includes(q)));
        const lineText = at < 0 ? "" : (lines[at] ?? "").replace(/\r$/, "");
        const column = at < 0 ? 0 : Math.max(0, ...quoted.map((q) => lineText.indexOf(q)));
        return {
          errors: [
            {
              text:
                `${relative(cwd, found.path)} starts with "use node": a file without that directive cannot import it. ` +
                "Call its actions by name with ctx.runAction.",
              ...(at < 0
                ? {}
                : { location: { file: relative(cwd, args.importer), line: at + 1, column, length: args.path.length + 2, lineText } }),
            },
          ],
        };
      });
    },
  };
}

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
  extraPlugins: Plugin[] = [],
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
      plugins: [localOnly, ...extraPlugins],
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

/**
 * The module's entry is `export * from` each `"use node"` file. A name two files both export is
 * ambiguous under ES rules and is silently left out of the module, so the action would vanish from
 * the deploy; `export default` is not an action name either. Both are errors here, naming the files.
 * The exports come from esbuild's metafile, one entry per file (npm packages external: only the
 * project's own files matter for the names).
 */
async function checkNodeExports(entries: string[], cwd: string): Promise<void> {
  const esbuild = await import("esbuild");
  const result = await esbuild.build({
    entryPoints: entries,
    outdir: join(cwd, "<vitral-node-check>"),
    absWorkingDir: cwd,
    bundle: true,
    packages: "external",
    write: false,
    metafile: true,
    format: "esm",
    platform: "node",
    target: "node22",
    logLevel: "silent",
  });
  const owner = new Map<string, string>();
  const problems: BundleMessage[] = [];
  for (const output of Object.values(result.metafile.outputs)) {
    const file = output.entryPoint ?? "";
    for (const name of output.exports) {
      if (name === "default") {
        problems.push({
          text: `${file} has "export default": a "use node" file exports each action by name (export const sendMail = ...)`,
          file,
        });
        continue;
      }
      const first = owner.get(name);
      if (first === undefined) owner.set(name, file);
      else {
        problems.push({
          text: `"${name}" is exported by both ${first} and ${file}: an action name must be exported by one "use node" file`,
          file,
        });
      }
    }
  }
  if (problems.length > 0) {
    throw new BundleError(`"use node" bundling failed with ${problems.length} error(s)`, problems);
  }
}

/**
 * Bundles the `"use node"` files into one ES module for Node: every npm package is bundled in and
 * the `node:*` built-ins stay external. The module's exports are the actions. Throws `BundleError`.
 */
async function bundleNode(entries: string[], dir: string, cwd: string): Promise<{ node: NodeBundle; inputs: string[] }> {
  const contents = entries
    .map((file) => `export * from ${JSON.stringify(`./${relative(dir, file).split("\\").join("/")}`)};`)
    .join("\n");
  const esbuild = await import("esbuild");
  let result: Awaited<ReturnType<typeof esbuild.build<{ write: false; metafile: true }>>>;
  try {
    result = await esbuild.build({
      stdin: { contents, resolveDir: dir, sourcefile: NODE_ENTRY_NAME, loader: "ts" },
      absWorkingDir: cwd,
      bundle: true,
      write: false,
      metafile: true,
      format: "esm",
      platform: "node",
      target: "node22",
      sourcemap: false,
      legalComments: "none",
      charset: "utf8",
      logLevel: "silent",
      banner: { js: REQUIRE_SHIM },
    });
  } catch (err) {
    const failure = err as { errors?: Message[] };
    if (Array.isArray(failure.errors) && failure.errors.length > 0) {
      const messages = failure.errors.map(toMessage);
      throw new BundleError(`"use node" bundling failed with ${messages.length} error(s)`, messages);
    }
    throw new BundleError(`"use node" bundling failed: ${err instanceof Error ? err.message : String(err)}`);
  }
  const output = result.outputFiles[0];
  if (output === undefined) throw new BundleError('"use node" bundling produced no output');
  const bytes = Buffer.byteLength(output.text, "utf8");
  if (bytes > MAX_NODE_BYTES) {
    throw new BundleError(
      `"use node" bundle too large: ${bytes} bytes (the engine accepts up to ${MAX_NODE_BYTES} bytes of JS)`,
    );
  }
  // The packages bundled in are not the project's sources: watch and lint look at those only.
  const inputs = Object.keys(result.metafile.inputs)
    .filter((path) => !path.includes(NODE_ENTRY_NAME) && !path.split(/[\\/]/).includes("node_modules"))
    .map((path) => resolve(cwd, path));
  return { node: { js: output.text, bytes, entries }, inputs };
}

/**
 * Bundles the scenes of `scenesDir`: the files without a `"use node"` directive into one script (the
 * `app` unit) and the ones with it into a Node module (`Bundle.node`). Throws `BundleError`.
 */
export async function bundleScenes(scenesDir: string, cwd: string = process.cwd()): Promise<Bundle> {
  const dir = resolve(cwd, scenesDir);
  const all = sceneEntries(dir);
  const nodeEntries = all.filter(isNodeFile);
  const strictEntries = all.filter((file) => !nodeEntries.includes(file));
  const strict = await bundleFiles(strictEntries, dir, cwd, "", undefined, [noNodeImports(cwd)]);
  if (nodeEntries.length === 0) return strict;
  const { node, inputs } = await bundleNode(nodeEntries, dir, cwd);
  await checkNodeExports(nodeEntries, cwd);
  return { ...strict, inputs: [...new Set([...strict.inputs, ...inputs])], node };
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
  // A component's script is strict code. Node actions ride on the app unit (`bundleScenes`), so a
  // component's entry that carries the directive would be bundled as strict code and its actions would
  // never run in Node: refuse it, and refuse its importing one, with the file named.
  if (isNodeFile(file)) {
    const where = relative(cwd, file);
    const text = `${where} starts with "use node": a component cannot carry Node actions yet. Put them in the app's scenes directory.`;
    throw new BundleError(`${label}${text}`, [{ text, file: where, line: 1 }]);
  }
  return bundleFiles([file], dirname(file), cwd, label, { [OPTIONS_GLOBAL]: optionsJson }, [noNodeImports(cwd)]);
}
