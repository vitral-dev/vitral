// The registry and the one way to run a tool. `mcp.ts` and `tools/args.ts` (the CLI) both build
// from `TOOLS` and call `runTool`; neither defines a tool or decides what is allowed.
import { DEFAULT_URL, normalizeUrl, type Env } from "../config.ts";
import type { StreamTransport, Transport } from "../http.ts";
import { envGet, envList, envRemove, envSet } from "./env.ts";
import { data, query } from "./data.ts";
import { type Credentials, EngineApi } from "./engine-api.ts";
import { InputError, SafetyError } from "./errors.ts";
import { functions, run } from "./functions.ts";
import { keysCreate, keysList, keysRevoke } from "./keys.ts";
import { isLocalUrl } from "./locality.ts";
import { logs, metrics } from "./logs.ts";
import { authorize, checkDisabled, DEFAULT_POLICY, KEY_MANAGEMENT_ENV, keyManagementFromEnv, type Policy, splitList } from "./safety.ts";
import { scrubMessage, scrubValue } from "./secrets.ts";
import { status } from "./status.ts";
import { tables } from "./tables.ts";
import type { AnyTool, FollowSink, ToolContext } from "./types.ts";

/** Every tool, in the order the help and the MCP tool list show them. */
export const TOOLS: readonly AnyTool[] = [
  status,
  tables,
  data,
  query,
  functions,
  run,
  logs,
  metrics,
  envList,
  envGet,
  envSet,
  envRemove,
  keysList,
  // Offered only with key management on (`Safety.keyManagement`): see `isOffered` and `authorize`.
  keysCreate,
  keysRevoke,
];

export const TOOL_NAMES: readonly string[] = TOOLS.map((tool) => tool.name);

/** What the command line or the MCP server's flags and environment add up to. */
export interface Settings {
  /** Engine base URL without a trailing slash. */
  url: string;
  /** `VITRAL_ADMIN_TOKEN`. Never printed. */
  token?: string | undefined;
  /** `VITRAL_METRICS_TOKEN`. Never printed. */
  metricsToken?: string | undefined;
  /** `VITRAL_KEY`, a server key. Never printed. */
  key?: string | undefined;
  policy: Policy;
}

export interface SettingsFlags {
  url?: string | undefined;
  token?: string | undefined;
  "metrics-token"?: string | undefined;
  key?: string | undefined;
  "disable-tools"?: string | undefined;
  "dangerously-allow-remote-engine"?: boolean | undefined;
  "allow-remote-data"?: boolean | undefined;
  "reveal-env-values"?: boolean | undefined;
  "allow-key-management"?: boolean | undefined;
}

function envValue(env: Env, name: string): string | undefined {
  const value = env[name];
  return value === undefined || value === "" ? undefined : value;
}

/** Flags win over the environment, the environment over the defaults. */
export function settingsFrom(flags: SettingsFlags, env: Env): Settings {
  const disabled = splitList(flags["disable-tools"] ?? "");
  checkDisabled(disabled, TOOL_NAMES);
  return {
    url: normalizeUrl(flags.url ?? envValue(env, "VITRAL_URL") ?? DEFAULT_URL),
    token: flags.token ?? envValue(env, "VITRAL_ADMIN_TOKEN"),
    metricsToken: flags["metrics-token"] ?? envValue(env, "VITRAL_METRICS_TOKEN"),
    key: flags.key ?? envValue(env, "VITRAL_KEY"),
    policy: {
      ...DEFAULT_POLICY,
      dangerouslyAllowRemoteEngine: flags["dangerously-allow-remote-engine"] === true,
      allowRemoteData: flags["allow-remote-data"] === true,
      revealEnvValues: flags["reveal-env-values"] === true,
      // The flag or `VITRAL_ALLOW_KEY_MANAGEMENT` of exactly 1 / true; anything else is off.
      allowKeyManagement: flags["allow-key-management"] === true || keyManagementFromEnv(env[KEY_MANAGEMENT_ENV]),
      disabledTools: disabled,
    },
  };
}

/**
 * Things worth saying once, on stderr, before the first call. The MCP server also reports what the
 * first call would otherwise find out (a blocked engine, no token); a CLI command fails with that.
 */
export function startupWarnings(settings: Settings, scope: "mcp" | "cli"): string[] {
  const local = isLocalUrl(settings.url);
  const out: string[] = [];
  if (scope === "mcp" && !local && !settings.policy.dangerouslyAllowRemoteEngine) {
    out.push(`${settings.url} is not on this machine: every tool is blocked (--dangerously-allow-remote-engine allows it)`);
  }
  if (!local && settings.policy.dangerouslyAllowRemoteEngine) {
    out.push(`${settings.url} is not on this machine and --dangerously-allow-remote-engine is set`);
    if (settings.url.startsWith("http:")) out.push("the URL is http://: the admin token would cross the network in clear");
    if (!settings.policy.allowRemoteData) out.push("reading rows, query results and logs stays blocked (--allow-remote-data)");
  }
  if (settings.policy.revealEnvValues && !local) out.push("--reveal-env-values is ignored: the engine is not on this machine");
  if (scope === "mcp") {
    out.push(
      settings.policy.allowKeyManagement
        ? "key management is ON: keys_create issues server API keys (the key is returned once, in the tool result) and keys_revoke revokes them for good"
        : `key management is off (the default): keys_create and keys_revoke are not offered (${KEY_MANAGEMENT_ENV}=1 or --allow-key-management turns them on)`,
    );
  }
  if (scope === "mcp" && settings.token === undefined) out.push("no admin token (VITRAL_ADMIN_TOKEN or --token): the /admin tools will fail");
  return out;
}

export interface Runtime {
  settings: Settings;
  /** Tests inject a fake one. */
  transport?: Transport;
  /** Tests inject a fake one for streams (`logs --follow`). */
  streamTransport?: StreamTransport;
  /**
   * Where a streaming tool puts its items. Only the CLI gives one: the MCP server never does, so
   * a tool asked to stream there refuses before it sends anything.
   */
  follow?: FollowSink;
}

export function credentialsOf(settings: Settings): Credentials {
  const out: Credentials = {};
  if (settings.token !== undefined) out.admin = settings.token;
  if (settings.metricsToken !== undefined) out.metrics = settings.metricsToken;
  if (settings.key !== undefined) out.key = settings.key;
  return out;
}

function describeIssues(issues: readonly { path: PropertyKey[]; message: string }[]): string {
  return issues.map((issue) => (issue.path.length === 0 ? issue.message : `${issue.path.map(String).join(".")}: ${issue.message}`)).join("; ");
}

/**
 * Validates the input, asks `authorize`, runs the handler and scrubs the result. Every entry point
 * calls this and nothing else, so the three of them cannot differ in what they allow or print.
 * Throws `InputError`, `SafetyError`, `ToolError` or `MissingCredentialError`: all have messages
 * that are safe to show.
 */
export async function runTool(tool: AnyTool, rawInput: unknown, runtime: Runtime): Promise<unknown> {
  const { settings } = runtime;
  const creds = credentialsOf(settings);
  const known = [creds.admin, creds.metrics, creds.key];
  const local = isLocalUrl(settings.url);
  const decision = authorize(tool, settings.policy, local);
  // An offline tool (`status`) may still run against a blocked engine, to say why; a disabled one never.
  if (!decision.allowed && (tool.safety.offline !== true || decision.denial === "disabled")) {
    throw new SafetyError(decision.reason ?? "not allowed", 0, "blocked");
  }
  const parsed = tool.input.safeParse(rawInput ?? {});
  if (!parsed.success) throw new InputError(`${tool.name}: ${describeIssues(parsed.error.issues)}`);
  const base = new EngineApi(settings.url, creds, runtime.transport, null, runtime.streamTransport, settings.policy.allowKeyManagement);
  const ctx: ToolContext = {
    api: decision.allowed ? base : base.blockedFor(decision.reason ?? "blocked"),
    url: settings.url,
    local,
    access: { allowed: decision.allowed, reason: decision.reason, reveal: decision.reveal },
    policy: settings.policy,
    has: { adminToken: creds.admin !== undefined, metricsToken: creds.metrics !== undefined, serverKey: creds.key !== undefined },
    secrets: new Set(),
    // What a stream emits is scrubbed here, as the final result is below.
    follow:
      runtime.follow === undefined
        ? undefined
        : { signal: runtime.follow.signal, emit: (item) => runtime.follow!.emit(scrubValue(item, [...known, ...ctx.secrets])) },
  };
  try {
    const value = await tool.handler(ctx, parsed.data);
    return scrubValue(value, [...known, ...ctx.secrets]);
  } catch (err) {
    if (err instanceof Error) {
      // The stack repeats the original message, and Node prints it for an uncaught error.
      const secrets = [...known, ...ctx.secrets];
      err.message = scrubMessage(err.message, secrets);
      if (err.stack !== undefined) err.stack = scrubMessage(err.stack, secrets);
    }
    throw err;
  }
}

/** The human-readable text of a result (the CLI without `--json`). */
export function formatResult(tool: AnyTool, result: unknown): string {
  return tool.format(result);
}
