// Command line and environment parsing. Flags win over the environment, the environment over the
// defaults. Paths resolve from the current working directory.
import { resolve } from "node:path";

export type Command = "dev" | "deploy" | "codegen";

export const COMMANDS: readonly Command[] = ["dev", "deploy", "codegen"];

export const DEFAULT_URL = "http://127.0.0.1:8080";

export interface Config {
  command: Command;
  /** Engine base URL without a trailing slash. */
  url: string;
  /** `VITRAL_ADMIN_TOKEN`. Never printed. */
  token: string;
  /** Absolute path of the scenes directory. */
  scenesDir: string;
  /** Absolute path of the directory `dataModel.d.ts` and `api.d.ts` go to. */
  generatedDir: string;
}

export type Parsed = { kind: "help" } | { kind: "version" } | { kind: "run"; config: Config };

/** A mistake in the command line or the environment. The CLI prints it and exits with 2. */
export class UsageError extends Error {
  override name = "UsageError";
}

export type Env = Record<string, string | undefined>;

/** The top of `vitral --help`; `cli.ts` adds the tool commands (from the registry) after it. */
export const USAGE_HEAD = `Usage: vitral <command> [options]

Developer CLI for Vitral: bundles the scene files, pushes them to a development
engine (VITRAL_SCENES_SOURCE=push) and writes their types, and inspects a running
engine with the same tools its MCP server offers.

Project commands:
  dev       Deploy once, then watch the scenes and deploy again on every save
  deploy    Lint, bundle and deploy once, then write the types
  codegen   Lint and bundle, ask the engine for the types (dry run), write them
`;

export const USAGE_TAIL = `
Options of dev, deploy and codegen:
  --url <url>         Engine URL           (env VITRAL_URL, default ${DEFAULT_URL})
  --token <token>     Admin token          (env VITRAL_ADMIN_TOKEN, required)
  --scenes <dir>      Scenes directory     (env VITRAL_SCENES_DIR, default ./scenes)
  --generated <dir>   Types output dir     (env VITRAL_GENERATED_DIR, default ./generated)
  -h, --help          Show this help
  -V, --version       Show the version

Engine tools take --url, --token, --json and the safety flags too (an engine that
is not on this machine is blocked; --dangerously-allow-remote-engine and
--allow-remote-data opt in; env values are masked unless --reveal-env-values on a
local engine). Run vitral <command> --help for the options of one command.

This is not the engine's operations CLI (vitral keys create, vitral export, ...), which
ships in the engine image under the same name. Run this one as node cli/dist/vitral.js,
or as ./node_modules/.bin/vitral in a project that installed the packed tarball.
`;

/** Help for the project commands alone; `vitral --help` also lists the engine tools (`cli.ts`). */
export const USAGE = `${USAGE_HEAD}${USAGE_TAIL}`;

const VALUE_FLAGS = ["url", "token", "scenes", "generated"] as const;
type ValueFlag = (typeof VALUE_FLAGS)[number];

function envValue(env: Env, name: string): string | undefined {
  const value = env[name];
  return value === undefined || value === "" ? undefined : value;
}

/** Validates the engine URL and drops trailing slashes. */
export function normalizeUrl(text: string): string {
  let url: URL;
  try {
    url = new URL(text);
  } catch {
    throw new UsageError(`invalid engine URL: ${JSON.stringify(text)}`);
  }
  if (url.protocol !== "http:" && url.protocol !== "https:") {
    throw new UsageError(`invalid engine URL: ${JSON.stringify(text)} (use http:// or https://)`);
  }
  if (url.username !== "" || url.password !== "") {
    throw new UsageError("invalid engine URL: credentials in the URL are not supported (use --token)");
  }
  if (url.search !== "" || url.hash !== "") {
    throw new UsageError(`invalid engine URL: ${JSON.stringify(text)} (no query or fragment)`);
  }
  return url.toString().replace(/\/+$/, "");
}

export function parseArgs(argv: readonly string[], env: Env, cwd: string): Parsed {
  const flags: Partial<Record<ValueFlag, string>> = {};
  let command: string | undefined;
  let help = false;
  let version = false;
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i]!;
    if (arg === "-h" || arg === "--help") {
      help = true;
      continue;
    }
    if (arg === "-V" || arg === "--version") {
      version = true;
      continue;
    }
    if (arg.startsWith("--")) {
      const eq = arg.indexOf("=");
      const name = (eq === -1 ? arg.slice(2) : arg.slice(2, eq)) as ValueFlag;
      if (!VALUE_FLAGS.includes(name)) {
        throw new UsageError(`unknown option: ${eq === -1 ? arg : arg.slice(0, eq)}`);
      }
      let value: string | undefined;
      if (eq !== -1) {
        value = arg.slice(eq + 1);
      } else {
        value = argv[i + 1];
        if (value === undefined) {
          throw new UsageError(`--${name} needs a value`);
        }
        i++;
      }
      if (value === "") throw new UsageError(`--${name} needs a value`);
      flags[name] = value;
      continue;
    }
    if (arg.startsWith("-") && arg !== "-") {
      throw new UsageError(`unknown option: ${arg}`);
    }
    if (command !== undefined) {
      throw new UsageError(`unexpected argument: ${arg}`);
    }
    command = arg;
  }
  if (help) return { kind: "help" };
  if (version) return { kind: "version" };
  if (command === undefined) throw new UsageError("missing command (see vitral --help)");
  if (!(COMMANDS as readonly string[]).includes(command)) {
    throw new UsageError(`unknown command: ${command} (use dev, deploy or codegen; see vitral --help for the engine tools)`);
  }
  const token = flags.token ?? envValue(env, "VITRAL_ADMIN_TOKEN");
  if (token === undefined) {
    throw new UsageError(
      `missing admin token: set VITRAL_ADMIN_TOKEN or pass --token (vitral ${command} talks to the engine's /admin routes)`,
    );
  }
  return {
    kind: "run",
    config: {
      command: command as Command,
      url: normalizeUrl(flags.url ?? envValue(env, "VITRAL_URL") ?? DEFAULT_URL),
      token,
      scenesDir: resolve(cwd, flags.scenes ?? envValue(env, "VITRAL_SCENES_DIR") ?? "scenes"),
      generatedDir: resolve(cwd, flags.generated ?? envValue(env, "VITRAL_GENERATED_DIR") ?? "generated"),
    },
  };
}
