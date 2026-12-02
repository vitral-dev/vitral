// The one place that decides whether a tool may run. The MCP server and every CLI subcommand call
// `authorize` through `runTool`, so they cannot disagree.
//
//   1. a tool named in --disable-tools never runs;
//   2. an engine that is not on this machine is blocked unless --dangerously-allow-remote-engine;
//   3. on such an engine a tool that can return application data (rows, query results, logs)
//      also needs --allow-remote-data: reading personal data from a remote engine takes both flags;
//   4. an environment value is shown only with --reveal-env-values AND a local engine.
import type { Safety } from "./types.ts";
import { UsageError } from "../config.ts";

export interface Policy {
  /** `--dangerously-allow-remote-engine`: talk to an engine that is not on this machine. */
  dangerouslyAllowRemoteEngine: boolean;
  /** `--allow-remote-data`: with the flag above, also read data from it. */
  allowRemoteData: boolean;
  /** `--reveal-env-values`: show environment values (a local engine only). */
  revealEnvValues: boolean;
  /** `--disable-tools`: tool names, or a prefix such as `env` for `env_get`, `env_set`, ... */
  disabledTools: readonly string[];
}

export const DEFAULT_POLICY: Policy = {
  dangerouslyAllowRemoteEngine: false,
  allowRemoteData: false,
  revealEnvValues: false,
  disabledTools: [],
};

export interface Decision {
  allowed: boolean;
  /** Why it is not allowed: `disabled` never runs; `engine` (a remote engine) still lets an offline tool explain. */
  denial: "disabled" | "engine" | null;
  /** Why not, in words that name the flag to change. Null when allowed. */
  reason: string | null;
  /** The tool may put a secret value in its output. */
  reveal: boolean;
}

/** `env` disables `env_get` and the other `env_*` tools; `env_get` disables only that one. */
export function isDisabled(name: string, disabled: readonly string[]): boolean {
  return disabled.some((entry) => name === entry || name.startsWith(`${entry}_`));
}

export function authorize(tool: { name: string; safety: Safety }, policy: Policy, local: boolean): Decision {
  const deny = (denial: "disabled" | "engine", reason: string): Decision => ({ allowed: false, denial, reason, reveal: false });
  if (isDisabled(tool.name, policy.disabledTools)) {
    return deny("disabled", `the tool ${tool.name} is disabled (--disable-tools)`);
  }
  if (!local && !policy.dangerouslyAllowRemoteEngine) {
    return deny(
      "engine",
      "this engine is not on this machine, so it is blocked; if you mean to use it, " +
        "start again with --dangerously-allow-remote-engine",
    );
  }
  if (!local && tool.safety.readsData && !policy.allowRemoteData) {
    return deny(
      "engine",
      `${tool.name} can return application data, and this engine is not on this machine; ` +
        "reading it needs --dangerously-allow-remote-engine and --allow-remote-data together",
    );
  }
  return {
    allowed: true,
    denial: null,
    reason: null,
    reveal: tool.safety.exposesSecrets === true && policy.revealEnvValues && local,
  };
}

/** Rejects `--disable-tools` names that match no tool: a typo must not leave a tool enabled. */
export function checkDisabled(names: readonly string[], known: readonly string[]): void {
  for (const name of names) {
    if (!known.some((tool) => tool === name || tool.startsWith(`${name}_`))) {
      throw new UsageError(`--disable-tools: unknown tool ${JSON.stringify(name)} (tools: ${known.join(", ")})`);
    }
  }
}

/** `a, b` or `a,b` into `["a", "b"]`. */
export function splitList(text: string): string[] {
  return text
    .split(",")
    .map((part) => part.trim())
    .filter((part) => part !== "");
}
