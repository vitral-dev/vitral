// `env_list`, `env_get`, `env_set`, `env_remove`: the engine's scene environment variables
// (`/admin/env`, `/admin/env/{name}`). On the command line they are `vitral env list|get|set|remove`
// (`unset` is an alias of `remove`, as in the engine binary's own CLI).
//
// Values are masked by default: `env get` shows `••••` and the length, never a character. They are
// shown only with --reveal-env-values on an engine that is on this machine (`authorize` decides:
// `ctx.access.reveal`). `GET /admin/env` lists names and sources only; the engine never sends values
// there. A value the tool handled is added to `ctx.secrets`, so `runTool` also scrubs it from the
// result and from error messages.
import { z } from "zod";

import { ToolError } from "./errors.ts";
import { renderTable } from "./format.ts";
import { maskValue } from "./secrets.ts";
import type { ToolContext, ToolDef } from "./types.ts";

const name = z
  .string()
  .regex(/^[A-Za-z][A-Za-z0-9_]{0,255}$/, "a name starts with a letter and has only letters, digits and _ (up to 256)")
  .describe("Variable name, e.g. ACME_API_KEY.");

const listInput = z.object({});
const getInput = z.object({ name });
const setInput = z.object({
  name,
  value: z.string().max(8 * 1024, "a value is at most 8 KiB").describe("The new value."),
});
const removeInput = z.object({ name });

export interface EnvEntry {
  name: string;
  /** `container`, `table`, or `table (overrides container)`. */
  source: string;
  updatedAt: string | null;
}

export interface EnvListResult {
  vars: EnvEntry[];
}

export interface EnvGetResult {
  name: string;
  source: string;
  /** `••••` unless the value is revealed. */
  value: string;
  /** Characters in the value. */
  length: number;
  revealed: boolean;
}

export interface EnvSetResult {
  name: string;
  /** Always true; the value is never echoed. */
  set: true;
}

export interface EnvRemoveResult {
  name: string;
  removed: true;
}

async function listHandler(ctx: ToolContext): Promise<EnvListResult> {
  const res = await ctx.api.request({ method: "GET", route: "/admin/env" });
  const vars = (res.json as { vars?: unknown } | undefined)?.vars;
  return {
    vars: (Array.isArray(vars) ? vars : []).map((v): EnvEntry => {
      const e = (v ?? {}) as Record<string, unknown>;
      return {
        name: String(e.name ?? ""),
        source: String(e.source ?? ""),
        updatedAt: typeof e.updatedAt === "string" ? e.updatedAt : null,
      };
    }),
  };
}

export const envList: ToolDef<typeof listInput, EnvListResult> = {
  name: "env_list",
  title: "List environment variables",
  description:
    "List the scene environment variables the engine has: name, where each comes from (container or table) and when " +
    "it was last set. Never values.",
  input: listInput,
  safety: { mutates: false, readsData: false },
  cli: { command: "env list" },
  handler: listHandler,
  format: (r) =>
    r.vars.length === 0
      ? "no environment variables"
      : renderTable(["name", "source", "updated"], r.vars.map((v) => [v.name, v.source, v.updatedAt ?? "-"])),
};

async function getHandler(ctx: ToolContext, args: z.output<typeof getInput>): Promise<EnvGetResult> {
  let res;
  try {
    res = await ctx.api.request({ method: "GET", route: `/admin/env/${args.name}` });
  } catch (err) {
    // Only an answer that carries the engine's own message says the variable is missing; an empty
    // 404 is the engine without admin routes, and the generic error already says so.
    if (err instanceof ToolError && err.status === 404 && err.code === "" && err.detail !== "") {
      throw new ToolError(`${args.name} is not set (run \`vitral env list\`)`, 404, "not_set");
    }
    throw err;
  }
  const body = (res.json ?? {}) as Record<string, unknown>;
  const value = typeof body.value === "string" ? body.value : "";
  const source = typeof body.source === "string" ? body.source : "";
  if (ctx.access.reveal) return { name: args.name, source, value, length: [...value].length, revealed: true };
  ctx.secrets.add(value);
  return { name: args.name, source, ...maskValue(value), revealed: false };
}

export const envGet: ToolDef<typeof getInput, EnvGetResult> = {
  name: "env_get",
  title: "Read an environment variable",
  description:
    "Show one environment variable. The value is MASKED (`••••` and its length) unless the server was started with " +
    "--reveal-env-values and the engine is on this machine. Use `env_list` to see which variables exist.",
  input: getInput,
  safety: { mutates: false, readsData: false, exposesSecrets: true },
  cli: { command: "env get", positional: ["name"] },
  handler: getHandler,
  format: (r) => `${r.name} (${r.source}): ${r.revealed ? r.value : `${r.value} (${r.length} characters; --reveal-env-values shows it on a local engine)`}`,
};

async function setHandler(ctx: ToolContext, args: z.output<typeof setInput>): Promise<EnvSetResult> {
  ctx.secrets.add(args.value);
  await ctx.api.request({ method: "PUT", route: `/admin/env/${args.name}`, body: { value: args.value } });
  return { name: args.name, set: true };
}

export const envSet: ToolDef<typeof setInput, EnvSetResult> = {
  name: "env_set",
  title: "Set an environment variable",
  description:
    "Set an environment variable in the engine's table; the scenes see it at once, without a restart. CHANGES THE " +
    "ENGINE. The value is never echoed back. Blocked on an engine that is not on this machine unless " +
    "--dangerously-allow-remote-engine is set.",
  input: setInput,
  safety: { mutates: true, readsData: false },
  cli: {
    command: "env set",
    positional: ["name", "value"],
    stdin: "value",
    examples: [
      "printf %s \"$KEY\" | vitral env set ACME_API_KEY -   # - reads the value from stdin (not in ps or shell history)",
      "vitral env set LOG_LEVEL debug",
    ],
  },
  handler: setHandler,
  format: (r) => `set ${r.name}`,
};

async function removeHandler(ctx: ToolContext, args: z.output<typeof removeInput>): Promise<EnvRemoveResult> {
  try {
    await ctx.api.request({ method: "DELETE", route: `/admin/env/${args.name}` });
  } catch (err) {
    if (err instanceof ToolError && err.status === 404 && err.detail !== "") {
      throw new ToolError(
        `${args.name} is not in the engine's table (a variable that comes from the container cannot be removed here)`,
        404,
        "not_in_table",
      );
    }
    throw err;
  }
  return { name: args.name, removed: true };
}

export const envRemove: ToolDef<typeof removeInput, EnvRemoveResult> = {
  name: "env_remove",
  title: "Remove an environment variable",
  description:
    "Remove an environment variable from the engine's table (one that comes from the container stays). CHANGES THE " +
    "ENGINE. Blocked on an engine that is not on this machine unless --dangerously-allow-remote-engine is set.",
  input: removeInput,
  safety: { mutates: true, readsData: false },
  cli: { command: "env remove", aliases: ["env unset"], positional: ["name"] },
  handler: removeHandler,
  format: (r) => `removed ${r.name}`,
};
