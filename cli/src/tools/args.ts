// The command line of the developer tools: `vitral status`, `vitral data <table> ...`,
// `vitral env get|set|remove`, `vitral mcp start`. The commands, their positional words and
// their flags all come from the tool definitions (`TOOLS`); this file only reads the words.
import { type Env, UsageError } from "../config.ts";
import { InputError } from "./errors.ts";
import { renderTable } from "./format.ts";
import { type Settings, type SettingsFlags, settingsFrom, TOOLS } from "./index.ts";
import type { AnyTool, FlagSpec } from "./types.ts";

/** Flags every tool command and `mcp start` take. */
const COMMON_VALUE_FLAGS = ["url", "token", "metrics-token", "key", "disable-tools"] as const;
const COMMON_BOOLEAN_FLAGS = ["dangerously-allow-remote-engine", "allow-remote-data", "reveal-env-values", "allow-key-management"] as const;

export const COMMON_HELP = `Connection (env in brackets):
  --url <url>            Engine URL                     [VITRAL_URL, default http://127.0.0.1:8080]
  --token <token>        Admin token                    [VITRAL_ADMIN_TOKEN]
  --metrics-token <t>    Metrics token (metrics only)   [VITRAL_METRICS_TOKEN]
  --key <key>            Server key (run only)          [VITRAL_KEY]

Safety:
  --dangerously-allow-remote-engine   Allow an engine that is not on this machine
  --allow-remote-data                 Also allow reading rows, query results and logs from it
                                      (needs the flag above too)
  --reveal-env-values                 Show environment values (local engines only; masked otherwise)
  --allow-key-management              Offer keys create / keys revoke (server API keys). Off by default;
                                      same as VITRAL_ALLOW_KEY_MANAGEMENT=1 or true
  --disable-tools <a,b>               Tools that must not run (a tool name, or a prefix like env)

Output:
  --json                              Machine-readable output (not for mcp start)
  -h, --help                          Show help
`;

export type ToolParsed =
  | { kind: "help"; text: string }
  | { kind: "tool"; tool: AnyTool; input: Record<string, unknown>; settings: Settings; json: boolean }
  | { kind: "mcp"; settings: Settings };

/** The first word of every tool command, and `mcp`. */
const GROUPS = new Set(TOOLS.filter((t) => t.cli.command.includes(" ")).map((t) => t.cli.command.split(" ")[0]!));
const FIRST_WORDS = new Set([...TOOLS.flatMap((t) => [t.cli.command, ...(t.cli.aliases ?? [])].map((c) => c.split(" ")[0]!)), "mcp"]);

/** `status`, `env get`, ...: every spelling of every tool command. */
export function commandSpellings(tool: AnyTool): string[] {
  return [tool.cli.command, ...(tool.cli.aliases ?? [])];
}

function findTool(command: string): AnyTool | undefined {
  return TOOLS.find((tool) => commandSpellings(tool).includes(command));
}

/** Lines of `vitral --help` for the tool commands. */
export function commandSummary(): string {
  const rows = TOOLS.map((tool) => {
    const positional = (tool.cli.positional ?? []).map((p) => (p.endsWith("?") ? `[${p.slice(0, -1)}]` : `<${p}>`));
    return [`  ${[tool.cli.command, ...positional].join(" ")}`, tool.title];
  });
  rows.push(["  mcp start", "Run the same tools as an MCP server on stdio"]);
  return renderTable(["", ""], rows).split("\n").slice(1).join("\n");
}

function flagLine(name: string, spec: FlagSpec): [string, string] {
  const arg = spec.type === "boolean" ? "" : spec.type === "number" ? " <n>" : spec.type === "json" ? " <json>" : spec.type === "list" ? " <a,b>" : " <text>";
  const short = spec.short === undefined ? "" : `-${spec.short}, `;
  return [`  ${short}--${name}${arg}`, spec.description + (spec.repeatable === true ? " (repeatable)" : "")];
}

export function toolHelp(tool: AnyTool): string {
  const positional = (tool.cli.positional ?? []).map((p) => (p.endsWith("?") ? `[${p.slice(0, -1)}]` : `<${p}>`));
  const lines = [`Usage: vitral ${[tool.cli.command, ...positional].join(" ")} [options]`, "", tool.description, ""];
  const flags = Object.entries(tool.cli.flags ?? {});
  if (flags.length > 0) {
    lines.push("Options:");
    lines.push(renderTable(["", ""], flags.map(([name, spec]) => flagLine(name, spec))).split("\n").slice(1).join("\n"), "");
  }
  if ((tool.cli.aliases ?? []).length > 0) lines.push(`Also spelled: ${tool.cli.aliases!.map((a) => `vitral ${a}`).join(", ")}`, "");
  if (tool.cli.examples !== undefined) lines.push("Examples:", ...tool.cli.examples.map((e) => `  ${e}`), "");
  lines.push(COMMON_HELP);
  return lines.join("\n");
}

export const MCP_HELP = `Usage: vitral mcp start [options]

Runs the same tools as the CLI commands (${TOOLS.map((t) => t.name).join(", ")}) as a Model Context
Protocol server on stdio: it reads requests on stdin and writes only protocol messages on stdout.
Diagnostics go to stderr. Register it in an MCP client as a stdio server whose command runs this CLI
with the arguments "mcp start".

${COMMON_HELP}`;

function coerce(name: string, spec: FlagSpec, text: string): unknown {
  switch (spec.type) {
    case "number": {
      const n = Number(text);
      if (text.trim() === "" || !Number.isFinite(n)) throw new UsageError(`--${name} needs a number, got ${JSON.stringify(text)}`);
      return n;
    }
    case "json":
      try {
        return JSON.parse(text);
      } catch {
        throw new UsageError(`--${name} needs JSON, got ${JSON.stringify(text.length > 40 ? `${text.slice(0, 40)}…` : text)}`);
      }
    case "list":
      return text.split(",").map((part) => part.trim()).filter((part) => part !== "");
    default:
      return spec.parse === undefined ? text : spec.parse(text);
  }
}

interface Split {
  /** The command words, e.g. ["env", "get"]. */
  words: string[];
  /** Everything else, in order. */
  rest: string[];
}

/** Value flags of `dev`, `deploy` and `codegen`: they may precede the command, so skip their values too. */
const LEGACY_VALUE_FLAGS = ["scenes", "generated"];

/** Flags only some tool commands take (`--limit`, `-n`, ...): they go after the command word. */
const TOOL_ONLY_FLAGS = new Set(TOOLS.flatMap((t) => Object.keys(t.cli.flags ?? {})).filter((n) => !(COMMON_VALUE_FLAGS as readonly string[]).includes(n) && !LEGACY_VALUE_FLAGS.includes(n)));
const TOOL_ONLY_SHORTS = new Set(TOOLS.flatMap((t) => Object.values(t.cli.flags ?? {}).flatMap((s) => (s.short === undefined ? [] : [s.short]))));

/**
 * Takes the command words off the front: one word, or two for a group (`env`, `keys`, `mcp`). Flags
 * may come first; the value of a flag that takes one is not mistaken for a word.
 */
function splitCommand(argv: readonly string[]): Split {
  const words: string[] = [];
  const rest: string[] = [];
  let need = 1;
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i]!;
    if (arg.startsWith("-") && arg !== "-") {
      if (words.length === 0) {
        const named = arg.startsWith("--") ? arg.slice(2).split("=")[0]! : arg.slice(1);
        if (arg.startsWith("--") ? TOOL_ONLY_FLAGS.has(named) : TOOL_ONLY_SHORTS.has(named)) {
          throw new UsageError(`${arg.split("=")[0]} goes after the command, not before it (vitral <command> ... ${arg.split("=")[0]} <value>)`);
        }
      }
      rest.push(arg);
      const name = arg.slice(2);
      const takesValue = [...COMMON_VALUE_FLAGS, ...LEGACY_VALUE_FLAGS].includes(name);
      if (need > 0 && arg.startsWith("--") && !arg.includes("=") && takesValue && argv[i + 1] !== undefined) {
        rest.push(argv[++i]!);
      }
      continue;
    }
    if (need > 0) {
      words.push(arg);
      need = words.length === 1 && (GROUPS.has(arg) || arg === "mcp") ? 1 : 0;
    } else {
      rest.push(arg);
    }
  }
  return { words, rest };
}

/**
 * Parses a tool command or `mcp start`. Returns null when the first word is not one of them, so the
 * caller falls back to `dev`, `deploy`, `codegen`, `--help` and `--version`.
 */
export function parseToolArgs(argv: readonly string[], env: Env): ToolParsed | null {
  const { words, rest } = splitCommand(argv);
  if (words[0] === undefined || !FIRST_WORDS.has(words[0])) return null;
  const wantsHelp = rest.some((r) => r === "-h" || r === "--help");
  const isMcp = words[0] === "mcp";
  let tool: AnyTool | undefined;
  if (isMcp) {
    if (words.length === 1 && wantsHelp) return { kind: "help", text: MCP_HELP };
    if (words[1] !== "start") throw new UsageError(`unknown command: vitral ${words.join(" ")} (use vitral mcp start)`);
  } else {
    tool = findTool(words.join(" "));
    if (tool === undefined) {
      // `env` alone, or `env nope`: say which words are valid.
      const group = words[0];
      const valid = TOOLS.flatMap((t) => commandSpellings(t)).filter((c) => c.split(" ")[0] === group);
      if (words.length === 1 && wantsHelp) {
        return { kind: "help", text: `Usage: vitral ${group} <subcommand>\n\nSubcommands: ${valid.map((c) => c.slice(group.length + 1)).join(", ")}\n` };
      }
      throw new UsageError(`unknown command: vitral ${words.join(" ")} (use ${valid.map((c) => `vitral ${c}`).join(", ")})`);
    }
  }

  const flags: Record<string, string | boolean> = {};
  const own: Record<string, unknown[]> = {};
  const positionals: string[] = [];
  let help = false;
  let json = false;
  const specs = tool?.cli.flags ?? {};
  for (let i = 0; i < rest.length; i++) {
    let arg = rest[i]!;
    if (arg === "-h" || arg === "--help") {
      help = true;
      continue;
    }
    if (!arg.startsWith("--")) {
      if (arg.startsWith("-") && arg !== "-") {
        // `-n 5` is `--limit 5` where the tool gives the flag a one-letter spelling.
        const long = Object.entries(specs).find(([, spec]) => spec.short !== undefined && arg === `-${spec.short}`)?.[0];
        if (long === undefined) throw new UsageError(`unknown option: ${arg}`);
        arg = `--${long}`;
      } else {
        positionals.push(arg);
        continue;
      }
    }
    const eq = arg.indexOf("=");
    const name = eq === -1 ? arg.slice(2) : arg.slice(2, eq);
    if (name === "json" && !isMcp) {
      json = true;
      continue;
    }
    if ((COMMON_BOOLEAN_FLAGS as readonly string[]).includes(name)) {
      if (eq !== -1) throw new UsageError(`--${name} takes no value`);
      flags[name] = true;
      continue;
    }
    const common = (COMMON_VALUE_FLAGS as readonly string[]).includes(name);
    const spec = specs[name];
    // A tool's own boolean flag (`--follow`) takes no value, and the word after it is not its value.
    if (!common && spec?.type === "boolean") {
      if (eq !== -1) throw new UsageError(`--${name} takes no value`);
      if (own[spec.field] !== undefined) throw new UsageError(`--${name} was given twice`);
      own[spec.field] = [true];
      continue;
    }
    if (!common && spec === undefined) throw new UsageError(`unknown option: --${name}`);
    let value: string | undefined;
    if (eq !== -1) value = arg.slice(eq + 1);
    else {
      value = rest[i + 1];
      if (value === undefined) throw new UsageError(`--${name} needs a value`);
      i++;
    }
    if (value === "") throw new UsageError(`--${name} needs a value`);
    if (common) {
      flags[name] = value;
      continue;
    }
    const item = coerce(name, spec!, value);
    const list = own[spec!.field] ?? [];
    if (spec!.repeatable !== true && list.length > 0) throw new UsageError(`--${name} was given twice`);
    list.push(item);
    own[spec!.field] = list;
  }

  if (help) return { kind: "help", text: tool === undefined ? MCP_HELP : toolHelp(tool) };
  const settings = settingsFrom(flags as SettingsFlags, env);
  if (tool === undefined) {
    if (positionals.length > 0) throw new UsageError(`unexpected argument: ${positionals[0]}`);
    return { kind: "mcp", settings };
  }

  const input: Record<string, unknown> = {};
  const names = tool.cli.positional ?? [];
  if (positionals.length > names.length) throw new UsageError(`unexpected argument: ${positionals[names.length]}`);
  names.forEach((spec, index) => {
    const optional = spec.endsWith("?");
    const field = optional ? spec.slice(0, -1) : spec;
    const given = positionals[index];
    if (given !== undefined) input[field] = given;
    else if (!optional) throw new UsageError(`missing <${field}> (vitral ${tool.cli.command} --help)`);
  });
  for (const [name, spec] of Object.entries(specs)) {
    const values = own[spec.field];
    if (values === undefined) continue;
    input[spec.field] = spec.repeatable === true ? values : values[0];
  }
  return { kind: "tool", tool, input, settings, json };
}

/**
 * The error for a stdin-filled field with nothing to use. Stdin is read only when the argument is `-`
 * (`explicit`); without it the message says how to ask for it.
 */
export function missingStdin(tool: AnyTool, field: string, explicit: boolean): InputError {
  const command = tool.cli.command;
  if (explicit) return new InputError(`${command}: no ${field} given: stdin was empty or a terminal (pipe the ${field} into ${command} -)`);
  return new InputError(`${command}: no ${field} given: pass it as an argument, or pass - and pipe it on stdin`);
}
