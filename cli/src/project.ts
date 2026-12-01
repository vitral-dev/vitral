// The project configuration (`vitral.config.ts`) and the component units it installs.
//
// The config is optional. Without it a deploy is the app unit alone, exactly as before. With it,
// each component listed in `defineProject({ components })` becomes one unit of the deploy body,
// in config order, before the app: its `vitral.component.json` as `manifest` and its server entry
// bundled into its own script (see bundle.ts).
//
// Loading: the config file is bundled with esbuild into one ESM file under the OS temp dir and
// imported. Local files it imports are bundled in. Bare imports (`@acme/hello/component`) stay
// external, but esbuild resolves them from the project first (node_modules, `exports`, the `import`
// condition) and the output imports them by absolute `file:` URL, so Node loads the package's real
// files from the project's node_modules and its `import.meta.url` points there. That is how a
// descriptor knows where its package lives (define.ts). `@vitral-dev/cli/config` itself resolves to
// this CLI's own copy, so a config works even where the CLI is not a direct dependency.
import { existsSync, mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { basename, dirname, join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

import type { Plugin } from "esbuild";

import { type Bundle, bundleEntry, isLocal } from "./bundle.ts";
import { type ComponentDescriptor, defineProject } from "./define.ts";
import type { DeployUnit } from "./http.ts";
import { checkOptions } from "./options.ts";

/** The config file names, in the order they are looked for. At most one may exist. */
export const CONFIG_FILES = ["vitral.config.ts", "vitral.config.js", "vitral.config.mjs"] as const;

/** The manifest file every component package ships at its root. */
export const MANIFEST_FILE = "vitral.component.json";

/** The config could not be read, or names a component the CLI cannot use. */
export class ConfigError extends Error {
  override name = "ConfigError";
}

/** The config file of `root`, or `null` without one. Two of them is an error. */
export function findConfig(root: string): string | null {
  const found = CONFIG_FILES.map((name) => join(root, name)).filter((path) => existsSync(path) && statSync(path).isFile());
  if (found.length > 1) {
    throw new ConfigError(`more than one project config in ${root}: ${found.map((p) => basename(p)).join(", ")} (keep one)`);
  }
  return found[0] ?? null;
}

/** The loaded config: where it came from and the component descriptors, in order. */
export interface LoadedConfig {
  file: string;
  components: ComponentDescriptor<object>[];
}

/** This CLI's `@vitral-dev/cli/config` module: `define.ts` from the sources, `config.js` from dist. */
function selfConfigModule(): string {
  for (const name of ["define.ts", "config.js"]) {
    const path = fileURLToPath(new URL(`./${name}`, import.meta.url));
    if (existsSync(path)) return path;
  }
  throw new ConfigError("@vitral-dev/cli/config: the CLI's own config module is missing (broken install?)");
}

const RESOLVING = { vitralResolving: true };

/** Bare imports: resolved from the project, kept external, imported by absolute `file:` URL. */
function projectPackages(): Plugin {
  return {
    name: "vitral-config-packages",
    setup(build) {
      build.onResolve({ filter: /^@vitral-dev\/cli\/config$/ }, () => ({ path: selfConfigModule() }));
      build.onResolve({ filter: /.*/ }, async (args) => {
        if (args.kind === "entry-point" || isLocal(args.path) || args.pluginData?.vitralResolving === true) return undefined;
        if (args.path.startsWith("node:")) return { path: args.path, external: true };
        const result = await build.resolve(args.path, {
          kind: args.kind,
          resolveDir: args.resolveDir,
          importer: args.importer,
          pluginData: RESOLVING,
        });
        if (result.errors.length > 0) {
          return {
            errors: [{ text: `cannot find package "${args.path}" (is it installed in this project? run your package manager's install)` }],
          };
        }
        // A Node built-in without the `node:` prefix.
        if (result.external) return { path: args.path, external: true };
        return { path: pathToFileURL(result.path).href, external: true };
      });
    },
  };
}

function display(root: string, file: string): string {
  return file.startsWith(`${root}/`) || file.startsWith(`${root}\\`) ? file.slice(root.length + 1) : file;
}

/** Loads `vitral.config.*` from `root`, or returns `null` without one. Throws `ConfigError`. */
export async function loadConfig(root: string): Promise<LoadedConfig | null> {
  const file = findConfig(root);
  if (file === null) return null;
  const name = display(root, file);
  const esbuild = await import("esbuild");
  let js: string;
  try {
    const result = await esbuild.build({
      entryPoints: [file],
      absWorkingDir: root,
      bundle: true,
      write: false,
      format: "esm",
      platform: "node",
      target: "node22",
      sourcemap: false,
      logLevel: "silent",
      plugins: [projectPackages()],
    });
    const output = result.outputFiles[0];
    if (output === undefined) throw new Error("no output");
    js = output.text;
  } catch (err) {
    const errors = (err as { errors?: { text: string; location?: { file: string; line: number; column: number } | null }[] }).errors;
    if (Array.isArray(errors) && errors.length > 0) {
      const lines = errors.map((e) => (e.location ? `${e.location.file}:${e.location.line}:${e.location.column + 1}: ${e.text}` : e.text));
      throw new ConfigError(`${name}: ${lines.join("\n")}`);
    }
    throw new ConfigError(`${name}: ${err instanceof Error ? err.message : String(err)}`);
  }
  const dir = mkdtempSync(join(tmpdir(), "vitral-config-"));
  let exported: unknown;
  try {
    const out = join(dir, "vitral.config.mjs");
    writeFileSync(out, js);
    const mod = (await import(pathToFileURL(out).href)) as { default?: unknown };
    exported = mod.default;
  } catch (err) {
    throw new ConfigError(`${name}: ${err instanceof Error ? err.message : String(err)}`);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
  if (exported === undefined) {
    throw new ConfigError(`${name}: no default export (export default defineProject({ components: [...] }))`);
  }
  let components: ComponentDescriptor<object>[];
  try {
    components = defineProject(exported as Parameters<typeof defineProject>[0]).components;
  } catch (err) {
    throw new ConfigError(`${name}: ${err instanceof Error ? err.message : String(err)}`);
  }
  // A descriptor module imported by relative path was bundled into the temp file, so its
  // `import.meta.url` points at the temp dir, not at the package.
  for (const [i, d] of components.entries()) {
    for (const url of [d.manifest, d.entry]) {
      let path: string;
      try {
        path = fileURLToPath(url);
      } catch {
        continue; // resolveComponent reports it
      }
      if (path === dir || path.startsWith(`${dir}/`) || path.startsWith(`${dir}\\`)) {
        throw new ConfigError(
          `${name}: components[${i}] was imported by relative path, so it points at the CLI's temp copy of the config ` +
            `(${path}); import the component by package name (\`import x from "<package>/component"\`)`,
        );
      }
    }
  }
  return { file, components };
}

/** One component, with its manifest read from disk. */
export interface ResolvedComponent {
  /** The unit name: the manifest's `name` (the namespace). */
  name: string;
  package: string;
  version: string;
  mode: string;
  /** The parsed `vitral.component.json`, sent as the unit's `manifest`. */
  manifest: Record<string, unknown>;
  /** Its text, part of the bundle cache key. */
  manifestText: string;
  manifestPath: string;
  /** The package root: the manifest's directory. */
  root: string;
  /** Absolute path of the server entry. */
  entry: string;
  /**
   * The installation options, checked (options.ts): a plain copy sent as the unit's `options`, or
   * `undefined` when there are none (the unit then has no `options` key, as before).
   */
  options: Record<string, unknown> | undefined;
  /** Their compact JSON (`"{}"` without options): `__VITRAL_OPTIONS__` in the bundle, part of its cache key. */
  optionsJson: string;
}

const COMPONENT_NAME = /^[a-z][a-z0-9]{0,31}$/;

function filePath(url: string, what: string): string {
  try {
    return fileURLToPath(url);
  } catch {
    throw new ConfigError(`component ${what} is not a local file: ${url}`);
  }
}

/**
 * Reads and minimally checks a component's manifest (`name`, `package`, `version`, `mode`). The
 * engine validates the rest and answers `invalid_manifest` with the reason.
 */
export function resolveComponent(descriptor: ComponentDescriptor<object>): ResolvedComponent {
  const manifestPath = filePath(descriptor.manifest, "manifest");
  const entry = filePath(descriptor.entry, "entry");
  let manifestText: string;
  try {
    manifestText = readFileSync(manifestPath, "utf8");
  } catch (err) {
    throw new ConfigError(`component manifest not found: ${manifestPath} (${err instanceof Error ? err.message : String(err)})`);
  }
  let manifest: unknown;
  try {
    manifest = JSON.parse(manifestText);
  } catch (err) {
    throw new ConfigError(`${manifestPath}: not valid JSON (${err instanceof Error ? err.message : String(err)})`);
  }
  if (manifest === null || typeof manifest !== "object" || Array.isArray(manifest)) {
    throw new ConfigError(`${manifestPath}: the manifest must be a JSON object`);
  }
  const record = manifest as Record<string, unknown>;
  const problems: string[] = [];
  const name = record.name;
  if (typeof name !== "string" || !COMPONENT_NAME.test(name) || name === "app") {
    problems.push('"name" must be a lowercase letter then lowercase letters or digits (up to 32), and not "app"');
  }
  for (const key of ["package", "version"] as const) {
    const value = record[key];
    if (typeof value !== "string" || value === "" || /\s/.test(value)) problems.push(`"${key}" must be a non-empty string without spaces`);
  }
  if (record.mode !== "library" && record.mode !== "isolated") problems.push('"mode" must be "library" or "isolated"');
  if (problems.length > 0) throw new ConfigError(`${manifestPath}: ${problems.join("; ")}`);
  let options: ReturnType<typeof checkOptions>;
  try {
    options = checkOptions(name as string, descriptor.options);
  } catch (err) {
    throw new ConfigError(err instanceof Error ? err.message : String(err));
  }
  return {
    name: name as string,
    package: record.package as string,
    version: record.version as string,
    mode: record.mode as string,
    manifest: record,
    manifestText,
    manifestPath,
    root: dirname(manifestPath),
    entry,
    options: options.value,
    optionsJson: options.json,
  };
}

/** Resolves every descriptor; two components with the same name are an error. */
export function resolveComponents(descriptors: readonly ComponentDescriptor<object>[]): ResolvedComponent[] {
  const components = descriptors.map(resolveComponent);
  const seen = new Map<string, ResolvedComponent>();
  for (const component of components) {
    const first = seen.get(component.name);
    if (first !== undefined) {
      throw new ConfigError(
        `two components are named "${component.name}": ${first.package} (${first.manifestPath}) and ` +
          `${component.package} (${component.manifestPath}); a project installs each component name once`,
      );
    }
    seen.set(component.name, component);
  }
  return components;
}

/** A component ready to send: its manifest and its bundled server entry. */
export interface ComponentUnit {
  component: ResolvedComponent;
  bundle: Bundle;
}

/** The unit as sent: `options` only when the component has some. */
export function deployUnit(unit: ComponentUnit): DeployUnit {
  const { name, manifest, options } = unit.component;
  const out: DeployUnit = { name, js: unit.bundle.js, manifest };
  if (options !== undefined) out.options = options;
  return out;
}

export interface ProjectOptions {
  load?: (root: string) => Promise<LoadedConfig | null>;
  /** Bundles a component entry; `optionsJson` replaces `__VITRAL_OPTIONS__` (see `bundleEntry`). */
  bundle?: (entry: string, cwd: string, label: string, optionsJson: string) => Promise<Bundle>;
}

/** `[path, mtimeMs, size]` of each file, or `null` for one that is gone. */
function fileStamps(paths: readonly string[]): [string, number, number][] | null {
  const stamps: [string, number, number][] = [];
  for (const path of paths) {
    try {
      const stat = statSync(path);
      stamps.push([path, stat.mtimeMs, stat.size]);
    } catch {
      return null;
    }
  }
  return stamps;
}

/**
 * The project's components across deploys. `vitral dev` keeps one: a save of an app file reuses
 * every component bundle whose package name, version, manifest text and options (inlined as
 * `__VITRAL_OPTIONS__`) did not change and whose source files (every file the bundle read, by path,
 * mtime and size) did not change.
 * `invalidate()` (the config file changed) reloads the config and rebundles every component on
 * the next build, including when it is called while a load is in flight.
 */
export class ProjectSession {
  private config: LoadedConfig | null | undefined = undefined;
  /** Bumped by `invalidate()`; a load started under an older generation is discarded. */
  private generation = 0;
  private readonly cache = new Map<string, { id: string; stamps: [string, number, number][]; unit: ComponentUnit }>();
  private readonly load: NonNullable<ProjectOptions["load"]>;
  private readonly bundle: NonNullable<ProjectOptions["bundle"]>;

  constructor(
    readonly root: string,
    options: ProjectOptions = {},
  ) {
    this.load = options.load ?? loadConfig;
    this.bundle = options.bundle ?? bundleEntry;
  }

  /** The config changed: reload it and rebundle every component on the next build. */
  invalidate(): void {
    this.generation += 1;
    this.config = undefined;
    this.cache.clear();
  }

  /** The config file in use after the last build (`null`: none). */
  get configFile(): string | null {
    return this.config?.file ?? null;
  }

  /** The component units of the current config, in config order (empty without a config). */
  async components(): Promise<ComponentUnit[]> {
    let config = this.config;
    while (config === undefined) {
      const generation = this.generation;
      this.cache.clear();
      const loaded = await this.load(this.root);
      // invalidate() during the await: the file may have changed after it was read. Load again.
      if (generation !== this.generation) continue;
      this.config = config = loaded;
    }
    if (config === null) return [];
    const components = resolveComponents(config.components);
    const units: ComponentUnit[] = [];
    for (const component of components) {
      if (!existsSync(component.entry)) {
        throw new ConfigError(`component "${component.name}": entry file not found: ${component.entry}`);
      }
      const id = JSON.stringify([component.package, component.version, component.manifestText, component.entry, component.optionsJson]);
      const cached = this.cache.get(component.name);
      if (cached !== undefined && cached.id === id) {
        const stamps = fileStamps(cached.unit.bundle.inputs);
        if (stamps !== null && JSON.stringify(stamps) === JSON.stringify(cached.stamps)) {
          // Same files and options: keep the bundle, take the freshly read descriptor.
          units.push({ component, bundle: cached.unit.bundle });
          continue;
        }
      }
      const bundle = await this.bundle(component.entry, this.root, `component "${component.name}": `, component.optionsJson);
      // A file gone already: an impossible stamp, so the next build rebundles.
      const stamps = bundle.inputs.map((path) => fileStamps([path])?.[0] ?? ([path, -1, -1] as [string, number, number]));
      const unit = { component, bundle };
      this.cache.set(component.name, { id, stamps, unit });
      units.push(unit);
    }
    for (const name of [...this.cache.keys()]) {
      if (!components.some((c) => c.name === name)) this.cache.delete(name);
    }
    return units;
  }
}
