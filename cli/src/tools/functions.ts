// `functions` (what the engine runs now) and `run` (call one of its public queries or mutations).
//
// `GET /admin/functions` lists name, unit, kind, visibility and access, and carries the generated
// `api` declarations, where each public function has one line with its argument and return types.
// `functions` reads those lines so the tool can show types without a second route.
//
// `run` goes through `POST /api/query` and `POST /api/mutation`. Those routes take a server key
// (`vtk_…`, `VITRAL_KEY`), never the admin token (http_api.rs), so `run` needs one in addition. It
// does not call actions, although `POST /api/action` runs them: an action reaches outside the engine,
// so an agent that holds this tool is not given that (`tools.safety.test.ts`). It points at the mutation
// that schedules the action instead.
import { z } from "zod";

import { InputError, ToolError } from "./errors.ts";
import { plural, renderTable } from "./format.ts";
import type { ToolContext, ToolDef } from "./types.ts";

export interface FunctionSummary {
  name: string;
  /** `app`, or the name of the component that declared it. */
  unit: string;
  kind: string;
  /** `public`, `internal` (not callable from outside) or `http` (a route under /http). */
  visibility: string;
  access: string | null;
  /** TypeScript of the arguments, e.g. `{ id: Id<"notes">; }`. Public functions only. */
  args: string | null;
  returns: string | null;
}

export interface FunctionsResult {
  deploy: {
    source: string;
    sha256: string | null;
    appliedAt: string | null;
    deployInProgress: boolean;
    lastError: string | null;
  };
  functions: FunctionSummary[];
  tables: string[];
}

/**
 * Splits `A, B` at the first comma outside brackets and strings: the arguments and the return type
 * of one `FunctionRef<"kind", A, B>` line of the engine's `api` declarations.
 */
export function splitTypeArgs(text: string): [string, string] | null {
  let depth = 0;
  let quote = false;
  for (let i = 0; i < text.length; i++) {
    const ch = text[i]!;
    if (quote) {
      if (ch === "\\") i++;
      else if (ch === '"') quote = false;
      continue;
    }
    if (ch === '"') quote = true;
    else if ("{[(<".includes(ch)) depth++;
    else if ("}])>".includes(ch)) depth--;
    else if (ch === "," && depth === 0) return [text.slice(0, i).trim(), text.slice(i + 1).trim()];
  }
  return null;
}

const API_LINE = /^ {2}("(?:[^"\\]|\\.)*"): FunctionRef<"(?:query|mutation|action)", (.*)>;$/;

/** name -> { args, returns } from the engine's generated `api` text. Lines that do not parse are skipped. */
export function parseApiTypes(api: string): Map<string, { args: string; returns: string }> {
  const out = new Map<string, { args: string; returns: string }>();
  for (const line of api.split("\n")) {
    const m = API_LINE.exec(line);
    if (m === null) continue;
    let name: unknown;
    try {
      name = JSON.parse(m[1]!);
    } catch {
      continue;
    }
    const parts = splitTypeArgs(m[2]!);
    if (typeof name === "string" && parts !== null) out.set(name, { args: parts[0], returns: parts[1] });
  }
  return out;
}

interface FunctionsBody {
  functions?: Record<string, unknown>[];
  tables?: unknown[];
  api?: string;
  source?: string;
  sha256?: string | null;
  appliedAt?: string | null;
  deployInProgress?: boolean;
  lastError?: { message?: string } | null;
}

async function fetchFunctions(ctx: ToolContext): Promise<FunctionsResult> {
  const res = await ctx.api.request({ method: "GET", route: "/admin/functions" });
  const body = (res.json ?? {}) as FunctionsBody;
  const types = parseApiTypes(typeof body.api === "string" ? body.api : "");
  const functions = (Array.isArray(body.functions) ? body.functions : []).map((f): FunctionSummary => {
    const name = String(f.name ?? "");
    const t = types.get(name);
    return {
      name,
      unit: String(f.unit ?? ""),
      kind: String(f.kind ?? ""),
      visibility: String(f.visibility ?? ""),
      access: typeof f.access === "string" ? f.access : null,
      args: t?.args ?? null,
      returns: t?.returns ?? null,
    };
  });
  return {
    deploy: {
      source: typeof body.source === "string" ? body.source : "unknown",
      sha256: typeof body.sha256 === "string" ? body.sha256 : null,
      appliedAt: typeof body.appliedAt === "string" ? body.appliedAt : null,
      deployInProgress: body.deployInProgress === true,
      lastError: typeof body.lastError?.message === "string" ? body.lastError.message : null,
    },
    functions,
    tables: Array.isArray(body.tables) ? body.tables.map(String) : [],
  };
}

const KINDS = ["query", "mutation", "action"] as const;

const functionsInput = z.object({
  unit: z.string().min(1).optional().describe("Only functions of this unit: `app` or a component's name."),
  kind: z.enum(KINDS).optional().describe("Only this kind."),
  visibility: z.enum(["public", "internal", "http"]).optional().describe("Only this visibility."),
});

async function functionsHandler(ctx: ToolContext, args: z.output<typeof functionsInput>): Promise<FunctionsResult> {
  const all = await fetchFunctions(ctx);
  return {
    ...all,
    functions: all.functions.filter(
      (f) =>
        (args.unit === undefined || f.unit === args.unit) &&
        (args.kind === undefined || f.kind === args.kind) &&
        (args.visibility === undefined || f.visibility === args.visibility),
    ),
  };
}

function formatFunctions(r: FunctionsResult): string {
  const lines = [
    `scenes source: ${r.deploy.source}` +
      (r.deploy.sha256 === null ? ", nothing deployed yet" : `, deployed ${r.deploy.sha256.slice(0, 12)} at ${r.deploy.appliedAt ?? "?"}`),
  ];
  if (r.deploy.lastError !== null) lines.push(`last deploy error: ${r.deploy.lastError.split("\n")[0]}`);
  if (r.functions.length === 0) lines.push("no functions");
  else {
    lines.push(
      renderTable(
        ["function", "kind", "visibility", "unit", "access"],
        r.functions.map((f) => [f.name, f.kind, f.visibility, f.unit, f.access ?? "-"]),
      ),
    );
    for (const f of r.functions) {
      if (f.args !== null) lines.push(`${f.name}: args ${f.args} -> ${f.returns ?? "unknown"}`);
    }
  }
  lines.push(`${plural(r.tables.length, "table")}: ${r.tables.join(", ") || "-"}`);
  return lines.join("\n");
}

export const functions: ToolDef<typeof functionsInput, FunctionsResult> = {
  name: "functions",
  title: "Functions the engine runs",
  description:
    "List the functions the engine runs now: name, kind (query, mutation, action), visibility (public, internal, http), " +
    "the unit that declared them (the app or a component), their `access` mode, and for public ones the TypeScript " +
    "types of their arguments and result. Also says where the scenes come from and what is deployed. " +
    "This is the live registry, not your local files.",
  input: functionsInput,
  safety: { mutates: false, readsData: false },
  cli: {
    command: "functions",
    flags: {
      unit: { field: "unit", type: "string", description: "Only this unit (app or a component name)" },
      kind: { field: "kind", type: "string", description: "Only query, mutation or action" },
      visibility: { field: "visibility", type: "string", description: "Only public, internal or http" },
    },
  },
  handler: functionsHandler,
  format: formatFunctions,
};

const runInput = z.object({
  function: z.string().min(1).describe("Function name as `functions` lists it, e.g. `listNotes` or `orgs:create`."),
  args: z.record(z.string(), z.unknown()).default({}).describe("The function's arguments, an object."),
  idempotencyKey: z
    .string()
    .regex(/^[A-Za-z0-9_.:-]{1,128}$/, "1-128 of A-Z a-z 0-9 _ . : -")
    .optional()
    .describe("Mutations only: a retry with the same key and arguments does not apply twice."),
});

export interface RunResult {
  function: string;
  kind: "query" | "mutation";
  value: unknown;
  /** The commit number the call read at (query) or produced (mutation). */
  commit: number | null;
  replayed: boolean;
  /** `console.*` lines of the call, if any. */
  logLines: unknown[];
}

async function runHandler(ctx: ToolContext, args: z.output<typeof runInput>): Promise<RunResult> {
  // Both credentials are checked before the first request, so nothing is sent without the second.
  ctx.api.requires("admin");
  ctx.api.requires("key");
  const registry = await fetchFunctions(ctx);
  const found = registry.functions.find((f) => f.name === args.function);
  if (found === undefined) {
    throw new ToolError(`no function named ${JSON.stringify(args.function)} on this engine (run \`vitral functions\`)`, 404, "not_registered");
  }
  if (found.visibility !== "public") {
    throw new ToolError(
      `${found.name} is ${found.visibility}: only public functions can be called from outside the engine`,
      400,
      "not_public",
    );
  }
  if (found.kind === "action") {
    throw new ToolError(
      `${found.name} is an action: this tool does not call actions (they reach outside the engine). ` +
        "A server calls one with POST /api/action; or call the mutation that schedules it",
      400,
      "action_over_http",
    );
  }
  if (found.kind !== "query" && found.kind !== "mutation") {
    throw new ToolError(`${found.name} has an unknown kind: ${found.kind}`, 0, "unknown_kind");
  }
  if (args.idempotencyKey !== undefined && found.kind !== "mutation") {
    throw new InputError("idempotencyKey only applies to a mutation");
  }
  const body: Record<string, unknown> = { path: found.name, args: args.args, format: "json" };
  if (args.idempotencyKey !== undefined) body.idempotencyKey = args.idempotencyKey;
  const res = await ctx.api.request({ method: "POST", route: `/api/${found.kind}`, body });
  const out = (res.json ?? {}) as Record<string, unknown>;
  return {
    function: found.name,
    kind: found.kind,
    value: out.value ?? null,
    commit: typeof out.commit === "number" ? out.commit : null,
    replayed: out.replayed === true,
    logLines: Array.isArray(out.logLines) ? out.logLines : [],
  };
}

function formatRun(r: RunResult): string {
  const lines = [JSON.stringify(r.value, null, 2) ?? "null"];
  if (r.replayed) lines.push("(replayed: the same idempotency key was already applied)");
  for (const line of r.logLines) lines.push(`log: ${typeof line === "string" ? line : JSON.stringify(line)}`);
  return lines.join("\n");
}

export const run: ToolDef<typeof runInput, RunResult> = {
  name: "run",
  title: "Call a function",
  description:
    "Call a public query or mutation by name with JSON arguments and return its result. A mutation CHANGES DATA. " +
    "Needs a server key (VITRAL_KEY / --key) in addition to the admin token: the engine's /api routes do not accept the " +
    "admin token. Actions are not called by this tool; call the mutation that schedules them. Returns application " +
    "data, possibly personal data. Blocked on an engine that is not on this machine unless both " +
    "--dangerously-allow-remote-engine and --allow-remote-data are set.",
  input: runInput,
  safety: { mutates: true, readsData: true },
  cli: {
    command: "run",
    positional: ["function"],
    flags: {
      args: { field: "args", type: "json", description: "Arguments as a JSON object (default {})" },
      "idempotency-key": { field: "idempotencyKey", type: "string", description: "Mutations: make a retry safe" },
    },
    examples: ['vitral run listNotes --args \'{"tenantId":"t1"}\' --json'],
  },
  handler: runHandler,
  format: formatRun,
};
