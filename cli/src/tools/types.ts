// What a tool is. One definition per tool; the MCP server (`mcp.ts`) and the CLI subcommands
// (`tools/args.ts`) are both built from the registry in `tools/index.ts` and define nothing of
// their own.
import type { z } from "zod";

import type { EngineApi } from "./engine-api.ts";
import type { Policy } from "./safety.ts";

/** What running the tool can do to the engine and to the data behind it. Read by `authorize`. */
export interface Safety {
  /** Changes engine state (an environment variable, application data). */
  mutates: boolean;
  /** Can return application data: rows, query results, function logs. Personal data may be in it. */
  readsData: boolean;
  /** Can return a secret (an environment variable's value) unless the tool masks it. */
  exposesSecrets?: boolean;
  /**
   * Runs even when the engine is blocked, but with an `api` that refuses every request: the tool
   * can only explain why (`status`).
   */
  offline?: boolean;
  /**
   * Creates or revokes server API keys: off unless `Policy.allowKeyManagement`. Neither the MCP
   * server lists it nor `authorize` lets it run until then.
   */
  keyManagement?: boolean;
}

/** How a tool is spelled on the command line. */
export interface CliSpec {
  /** `status`, `env get`, ... The words after `vitral`. */
  command: string;
  /** Other spellings of the same command (`env unset` for `env remove`). */
  aliases?: string[];
  /** Input fields taken from the words after the command, in order. A trailing `?` is optional. */
  positional?: string[];
  /** Flags other than the shared ones. Keys are flag names without `--`. */
  flags?: Record<string, FlagSpec>;
  /** An input field the command reads from standard input when its argument is `-` (`env set NAME -`). */
  stdin?: string;
  /** Lines of examples for `vitral <command> --help`. */
  examples?: string[];
  /**
   * The command can stream: with the boolean input `field` true, the CLI prints each item the
   * handler emits as it arrives (`format` for text, the item itself as one JSON object per line
   * with `--json`) and prints no result at the end. The MCP server cannot stream: it gives the
   * handler no sink, and the handler must refuse.
   */
  stream?: { field: string; format: (item: any) => string };
}

/** Where a streaming handler puts what it reads, and how it learns the caller wants to stop. */
export interface FollowSink {
  /** Aborted by SIGINT/SIGTERM, a closed stdout or a test: the handler must stop and return. */
  signal: AbortSignal;
  /** Hands one item to the caller (already scrubbed of secrets by `runTool`). */
  emit: (item: unknown) => void;
}

export interface FlagSpec {
  /** The input field the flag fills. */
  field: string;
  /** A one-letter spelling (`-n` for `--limit`), as the engine binary's `vitral logs` has. */
  short?: string;
  type: "string" | "number" | "json" | "list" | "boolean";
  /** `--filter a:eq:1` can be given several times: the values are collected into an array. */
  repeatable?: boolean;
  /** Turns the flag's text into the field's value (a repeated `--filter` into a filter object). */
  parse?: (text: string) => unknown;
  description: string;
}

/** What a handler gets besides its input. */
export interface ToolContext {
  /** The engine. Every request goes through it; it enforces the engine allow-list and the gate. */
  api: EngineApi;
  /** Engine URL, without a trailing slash. */
  url: string;
  /** The engine is on this machine (a loopback host in the URL). */
  local: boolean;
  /** What `authorize` decided for this call. */
  access: { allowed: boolean; reason: string | null; reveal: boolean };
  policy: Policy;
  /** Which credentials were given: never their values. */
  has: { adminToken: boolean; metricsToken: boolean; serverKey: boolean };
  /** Values that must not appear in the output (an environment value the tool handled). */
  secrets: Set<string>;
  /** Where a streaming tool puts its items; undefined where nothing can stream (the MCP server). */
  follow: FollowSink | undefined;
}

export interface ToolDef<S extends z.ZodType = z.ZodType, R = unknown> {
  /** `env_get`: letters, digits and `_`. The MCP tool name and the `--disable-tools` value. */
  name: string;
  /** One sentence for the MCP tool list and `vitral --help`. */
  title: string;
  description: string;
  input: S;
  safety: Safety;
  cli: CliSpec;
  handler: (ctx: ToolContext, input: z.output<S>) => Promise<R>;
  /** The human-readable output of the CLI (without `--json`). */
  format: (result: R) => string;
}

/** Any tool, for the registry (it holds tools with different inputs and results). */
export type AnyTool = ToolDef<any, any>;
