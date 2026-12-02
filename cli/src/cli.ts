// `vitral dev`, `vitral deploy` and `vitral codegen`, and the engine tools (`vitral status`,
// `vitral data`, `vitral env get`, ..., `vitral mcp start`; see `tools/`).
//
// None of them reads DATABASE_URL, starts an engine or Postgres, or reconciles anything itself:
// they talk to an engine that is already running, over its admin routes.
import { existsSync, statSync } from "node:fs";
import type { Readable, Writable } from "node:stream";

import { componentLines, type Deps, defaultDeps, displayPath, type Mode, runOnce, successLine } from "./commands.ts";
import { type Config, type Env, parseArgs, USAGE_HEAD, USAGE_TAIL, UsageError } from "./config.ts";
import type { StreamTransport, Transport } from "./http.ts";
import { ProjectSession } from "./project.ts";
import { Debouncer, DeployQueue } from "./queue.ts";
import { Reporter, type Stream } from "./report.ts";
import { commandSummary, missingStdin, parseToolArgs, type ToolParsed } from "./tools/args.ts";
import { ToolError } from "./tools/errors.ts";
import { formatResult, runTool, type Runtime, startupWarnings } from "./tools/index.ts";
import type { AnyTool } from "./tools/types.ts";
import { VERSION } from "./version.ts";
import { type Watcher, watchConfig, watchTree } from "./watch.ts";

export interface Io {
  stdout: Stream;
  stderr: Stream;
  env: Env;
  cwd: string;
  /** Standard input: `vitral env set NAME` reads the value from it, `vitral mcp start` the protocol. */
  stdin?: NodeJS.ReadableStream & { isTTY?: boolean };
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
  /** How the engine tools reach the engine; tests inject a fake one. */
  transport?: Transport;
  /** How a streaming tool (`vitral logs --follow`) reaches the engine; tests inject a fake one. */
  streamTransport?: StreamTransport;
  /** Resolves when `vitral mcp start` should stop (it also stops when stdin closes). */
  mcpStop?: Promise<unknown>;
  /**
   * Resolves when a streaming command (`vitral logs --follow`) should stop. Without it the command
   * stops on SIGINT or SIGTERM. A stream also ends when the engine closes it or stdout is gone.
   */
  followStop?: Promise<unknown>;
}

/** Writes the items of a streaming command as they arrive, and stops the stream when it cannot. */
class FollowOutput {
  private readonly abort = new AbortController();
  private readonly onSignal = () => this.abort.abort();
  private readonly onStdoutError = (err: Error) => this.writeFailed(err);
  private failure: Error | undefined;
  /** stdout was closed by the reader (`vitral logs --follow | head`): not an error. */
  brokenPipe = false;

  constructor(
    private readonly io: Io,
    private readonly format: (item: unknown) => string,
    private readonly json: boolean,
    stop: Promise<unknown> | undefined,
  ) {
    if (stop === undefined) {
      process.on("SIGINT", this.onSignal);
      process.on("SIGTERM", this.onSignal);
    } else {
      void stop.then(() => this.abort.abort());
    }
    // A pipe that closes reports EPIPE as an event on the stream, not as an exception of `write`.
    (this.io.stdout as { on?: (event: string, listener: (err: Error) => void) => unknown }).on?.("error", this.onStdoutError);
  }

  get signal(): AbortSignal {
    return this.abort.signal;
  }

  private writeFailed(err: Error): void {
    if ((err as NodeJS.ErrnoException).code === "EPIPE") this.brokenPipe = true;
    else this.failure ??= err;
    this.abort.abort();
  }

  /** One item, one write: nothing is held back. */
  emit = (item: unknown): void => {
    if (this.abort.signal.aborted) return;
    try {
      this.io.stdout.write(`${this.json ? JSON.stringify(item) : this.format(item)}\n`);
    } catch (err) {
      this.writeFailed(err instanceof Error ? err : new Error(String(err)));
    }
  };

  /** Ends the command: throws what stopped it, other than a closed pipe. */
  finish(): void {
    if (this.failure !== undefined) throw new ToolError(`cannot write to stdout: ${this.failure.message}`);
  }

  dispose(): void {
    process.off("SIGINT", this.onSignal);
    process.off("SIGTERM", this.onSignal);
    (this.io.stdout as { off?: (event: string, listener: (err: Error) => void) => unknown }).off?.("error", this.onStdoutError);
  }
}

/** `vitral --help`: the project commands, then the engine tools from the registry. */
export function fullUsage(): string {
  return `${USAGE_HEAD}\nEngine tools (also served by vitral mcp start):\n${commandSummary()}\n${USAGE_TAIL}`;
}

/** The value argument that means "read it from standard input" (`vitral env set NAME -`). */
const STDIN_MARK = "-";

/** The value of an input piped on stdin, without its one trailing newline; undefined if none. */
async function readStdin(stdin: Io["stdin"]): Promise<string | undefined> {
  if (stdin === undefined || stdin.isTTY === true) return undefined;
  const chunks: Buffer[] = [];
  for await (const chunk of stdin) chunks.push(typeof chunk === "string" ? Buffer.from(chunk) : chunk);
  const text = Buffer.concat(chunks).toString("utf8").replace(/\r?\n$/, "");
  return text === "" ? undefined : text;
}

/** Runs one engine tool. 0 ok, 1 the tool failed, 2 the input or a credential is wrong. */
async function toolCommand(parsed: Extract<ToolParsed, { kind: "tool" }>, io: Io, options: MainOptions): Promise<number> {
  const { tool, settings, json } = parsed;
  const input = { ...parsed.input };
  const streams = tool.cli.stream !== undefined && input[tool.cli.stream.field] === true;
  const fail = (err: unknown): number => {
    if (!(err instanceof Error)) throw err;
    const usage = err instanceof UsageError;
    if (!usage && !(err instanceof ToolError)) throw err;
    if (json) {
      const code = err instanceof ToolError ? err.code : "usage";
      // A stream's stdout is one JSON object per line, so its error is one line too.
      io.stdout.write(`${JSON.stringify({ error: { message: err.message, code, status: err instanceof ToolError ? err.status : 0 } }, null, streams ? undefined : 2)}\n`);
    } else {
      io.stderr.write(`vitral ${tool.cli.command}: ${err.message}\n`);
    }
    return usage ? 2 : 1;
  };
  try {
    // Stdin is read only when the command line asks for it with `-`: a command that waited on any
    // stdin that is not a terminal would hang for good in a shell whose stdin is an open pipe.
    const stdinField = tool.cli.stdin;
    if (stdinField !== undefined) {
      if (input[stdinField] === STDIN_MARK) {
        const piped = await readStdin(io.stdin);
        if (piped === undefined) throw missingStdin(tool, stdinField, true);
        input[stdinField] = piped;
      } else if (input[stdinField] === undefined) {
        throw missingStdin(tool, stdinField, false);
      }
    }
    for (const warning of startupWarnings(settings, "cli")) io.stderr.write(`vitral: warning: ${warning}\n`);
    const runtime: Runtime = {
      settings,
      ...(options.transport === undefined ? {} : { transport: options.transport }),
      ...(options.streamTransport === undefined ? {} : { streamTransport: options.streamTransport }),
    };
    if (tool.cli.stream !== undefined && streams) return await streamCommand(tool, input, runtime, io, json, options.followStop);
    const result = await runTool(tool, input, runtime);
    io.stdout.write(json ? `${JSON.stringify(result, null, 2)}\n` : `${formatResult(tool, result)}\n`);
    return 0;
  } catch (err) {
    return fail(err);
  }
}

/**
 * Runs a tool that streams (`vitral logs --follow`): each item is printed as it arrives, and the
 * command ends on Ctrl-C (SIGINT/SIGTERM), when the engine closes the stream, or when stdout is a
 * closed pipe. All three exit 0; a failure (the engine's error line, a dropped connection) throws.
 * The final result is not printed: the items already were, and a trailer would look like one.
 */
async function streamCommand(tool: AnyTool, input: Record<string, unknown>, runtime: Runtime, io: Io, json: boolean, stop: Promise<unknown> | undefined): Promise<number> {
  const out = new FollowOutput(io, tool.cli.stream!.format, json, stop);
  try {
    await runTool(tool, input, { ...runtime, follow: { signal: out.signal, emit: out.emit } });
    out.finish();
    return 0;
  } finally {
    out.dispose();
  }
}

/** Runs the CLI and returns the exit code: 0 ok, 1 failure, 2 usage error. */
export async function main(argv: readonly string[], io: Io, options: MainOptions = {}): Promise<number> {
  let tools: ToolParsed | null;
  try {
    tools = parseToolArgs(argv, io.env);
  } catch (err) {
    if (err instanceof UsageError) {
      io.stderr.write(`vitral: ${err.message}\nRun vitral --help for the commands, or vitral <command> --help.\n`);
      return 2;
    }
    throw err;
  }
  if (tools !== null) {
    if (tools.kind === "help") {
      io.stdout.write(tools.text);
      return 0;
    }
    if (tools.kind === "tool") return toolCommand(tools, io, options);
    // A dynamic import, so running from source loads the MCP SDK only for `vitral mcp start`
    // (the bundler may hoist it into dist/vitral.js, where it is a normal import).
    const { startMcp } = await import("./mcp.ts");
    return startMcp({
      runtime: { settings: tools.settings, ...(options.transport === undefined ? {} : { transport: options.transport }) },
      stdin: (io.stdin ?? process.stdin) as unknown as Readable,
      stdout: io.stdout as unknown as Writable,
      stderr: io.stderr,
      stop: options.mcpStop ?? stopSignal(),
    });
  }
  let parsed;
  try {
    parsed = parseArgs(argv, io.env, io.cwd);
  } catch (err) {
    if (err instanceof UsageError) {
      io.stderr.write(`vitral: ${err.message}\n\n${fullUsage()}`);
      return 2;
    }
    throw err;
  }
  if (parsed.kind === "help") {
    io.stdout.write(fullUsage());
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
