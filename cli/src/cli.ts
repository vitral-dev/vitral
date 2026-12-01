// `vitral dev`, `vitral deploy` and `vitral codegen`.
//
// None of them reads DATABASE_URL, starts an engine or Postgres, or reconciles anything itself:
// they talk to an engine that is already running, over its admin routes.
import { existsSync, statSync } from "node:fs";

import { componentLines, type Deps, defaultDeps, displayPath, type Mode, runOnce, successLine } from "./commands.ts";
import { type Config, type Env, parseArgs, USAGE, UsageError } from "./config.ts";
import { ProjectSession } from "./project.ts";
import { Debouncer, DeployQueue } from "./queue.ts";
import { Reporter, type Stream } from "./report.ts";
import { VERSION } from "./version.ts";
import { type Watcher, watchConfig, watchTree } from "./watch.ts";

export interface Io {
  stdout: Stream;
  stderr: Stream;
  env: Env;
  cwd: string;
}

export type WatchFn = (
  root: string,
  onChange: (file: string | null) => void,
  onError: (err: Error) => void,
  generatedDir?: string,
) => Watcher;

export type WatchConfigFn = (root: string, onChange: () => void, onError: (err: Error) => void) => Watcher;

export interface DevOptions {
  /** Resolves when the user stops `vitral dev` (SIGINT or SIGTERM). */
  stop: Promise<unknown>;
  debounceMs?: number;
  watch?: WatchFn;
  /** Watches the project root for `vitral.config.*` changes. */
  watchConfig?: WatchConfigFn;
}

export const DEBOUNCE_MS = 150;

async function once(mode: Mode, config: Config, deps: Deps, report: Reporter): Promise<number> {
  const started = Date.now();
  const outcome = await runOnce(mode, config, deps, report);
  if (!outcome.ok) {
    report.failure(outcome.error);
    return 1;
  }
  report.success(successLine(mode, outcome, config, deps.cwd, Date.now() - started));
  // `vitral deploy` lists what the components add; `vitral dev` keeps its one success line.
  if (config.command === "deploy") {
    for (const line of componentLines(outcome)) report.info(line);
  }
  return 0;
}

/**
 * Deploys once, then on every quiet save. One deploy at a time: a save during a deploy queues a
 * single trailing deploy of the latest tree, and an in-flight deploy is never aborted.
 *
 * A save in the scenes rebundles the app only; component bundles are reused while their package
 * files do not change (`ProjectSession`). A change to `vitral.config.*` reloads the config and
 * rebundles every component.
 */
export async function dev(config: Config, deps: Deps, report: Reporter, options: DevOptions): Promise<number> {
  if (!existsSync(config.scenesDir) || !statSync(config.scenesDir).isDirectory()) {
    report.failure(`scenes directory not found: ${config.scenesDir}`);
    return 1;
  }
  const project = deps.project ?? new ProjectSession(deps.cwd);
  deps = { ...deps, project };
  const queue = new DeployQueue(async () => {
    report.attempt("change detected, deploying");
    await once("deploy", config, deps, report);
  });
  const debounce = new Debouncer(options.debounceMs ?? DEBOUNCE_MS, () => queue.trigger());
  let died: (err: Error) => void = () => {};
  const watcherDied = new Promise<Error>((resolvePromise) => {
    died = resolvePromise;
  });
  const scenes = displayPath(deps.cwd, config.scenesDir);
  report.info(`vitral dev: watching ${scenes}/ and deploying to ${config.url} (Ctrl-C to stop)`);
  queue.trigger();
  const watcher = (options.watch ?? watchTree)(
    config.scenesDir,
    () => debounce.poke(),
    (err) => died(err),
    config.generatedDir,
  );
  const configWatcher = (options.watchConfig ?? watchConfig)(
    deps.cwd,
    () => {
      project.invalidate();
      debounce.poke();
    },
    (err) => died(new Error(`${err.message} (watching the project root for vitral.config.*)`)),
  );
  try {
    const stopped = await Promise.race([
      options.stop.then(() => null),
      watcherDied,
    ]);
    if (stopped !== null) {
      report.failure(`watching ${scenes}/ failed: ${stopped.message}`);
      return 1;
    }
    report.info("vitral dev: stopped");
    return 0;
  } finally {
    debounce.cancel();
    watcher.close();
    configWatcher.close();
  }
}

export interface MainOptions {
  deps?: Deps;
  dev?: Omit<DevOptions, "stop"> & { stop?: Promise<unknown> };
}

/** Runs the CLI and returns the exit code: 0 ok, 1 failure, 2 usage error. */
export async function main(argv: readonly string[], io: Io, options: MainOptions = {}): Promise<number> {
  let parsed;
  try {
    parsed = parseArgs(argv, io.env, io.cwd);
  } catch (err) {
    if (err instanceof UsageError) {
      io.stderr.write(`vitral: ${err.message}\n\n${USAGE}`);
      return 2;
    }
    throw err;
  }
  if (parsed.kind === "help") {
    io.stdout.write(USAGE);
    return 0;
  }
  if (parsed.kind === "version") {
    io.stdout.write(`${VERSION}\n`);
    return 0;
  }
  const config = parsed.config;
  const deps = options.deps ?? defaultDeps(config, io.cwd);
  const report = new Reporter(io.stdout, io.stderr);
  switch (config.command) {
    case "deploy":
    case "codegen":
      return once(config.command, config, deps, report);
    case "dev":
      return dev(config, deps, report, {
        ...options.dev,
        stop: options.dev?.stop ?? stopSignal(),
      });
  }
}

/** Resolves on the first SIGINT or SIGTERM. */
export function stopSignal(): Promise<NodeJS.Signals> {
  return new Promise((resolvePromise) => {
    const done = (signal: NodeJS.Signals) => {
      process.off("SIGINT", done);
      process.off("SIGTERM", done);
      resolvePromise(signal);
    };
    process.on("SIGINT", done);
    process.on("SIGTERM", done);
  });
}
