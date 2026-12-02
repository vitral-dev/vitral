// The server keys (`vtk_`, `/admin/keys`):
//   - `keys_list` lists them, as `vitral keys list` of the engine binary shows them, minus the key prefix;
//   - `keys_create` and `keys_revoke` are offered only with key management on
//     (`VITRAL_ALLOW_KEY_MANAGEMENT=1` or `--allow-key-management`; `Safety.keyManagement`).
//
// Why those two are off by default: a new key's secret passes through the tool's result, and a
// revoked key cannot be brought back. The secret rules for `keys_create`:
//   - the plaintext is returned once, in the result's `key`, and nowhere else: not logged, not in the
//     environment, not in a file. It is NOT added to `ctx.secrets` on success (`runTool` would then
//     replace it with `[redacted]` in the very result that is meant to carry it);
//   - if anything fails once the plaintext has been seen (a malformed answer, a later throw), the key
//     is added to `ctx.secrets` before the error leaves, so the error message, its stack and the
//     MCP server's error log cannot contain it.
// Data-browser keys (`vak_`, `/admin/admin-keys`) are not handled here.
import { z } from "zod";

import { ToolError } from "./errors.ts";
import { renderTable } from "./format.ts";
import type { ToolContext, ToolDef } from "./types.ts";

/** A key's name or tenant (and what the engine takes as a name or id in the path): 1-64 of `A-Za-z0-9_.-`. */
const NAME = /^[A-Za-z0-9_.-]{1,64}$/;
const NAME_RULE = "1-64 characters from A-Z a-z 0-9 _ . -";

const name = z
  .string()
  .regex(NAME, `the name is ${NAME_RULE}`)
  .describe(`The key's name (${NAME_RULE}). It must not be the name of another active key.`);
const tenant = z
  .string()
  .regex(NAME, `the tenant is ${NAME_RULE}`)
  .optional()
  .describe("Limit the key to one tenant. Omit it for a key for the whole project.");
// A key itself (`vtk_` plus 64 characters) is longer than 64, so it cannot pass: a secret never goes in a URL.
// None of these messages repeats the input.
const nameOrId = z
  .string()
  .regex(NAME, `the name or id is ${NAME_RULE}; a key itself is never an argument, only its name or id`)
  .refine((value) => value !== "." && value !== "..", "the name or id cannot be . or ..")
  // The 64-character limit already keeps out a whole key (`vtk_` / `vak_` plus 64 hex characters); this
  // also keeps out a cut-off one (8 or more hex characters): the plaintext is hex after the prefix.
  .refine((value) => !/^v[ta]k_[0-9a-fA-F]{8,}$/.test(value), "that looks like a key, not a name or id: a key itself is never an argument")
  .describe("The key's name (an active key's) or its id, as `keys_list` shows them.");

const listInput = z.object({});
const createInput = z.object({ name, tenant });
const revokeInput = z.object({ nameOrId });

export interface KeyInfo {
  id: string;
  name: string;
  project: string;
  /** `*` is a key for the whole project. */
  tenant: string;
  createdAt: string | null;
  revokedAt: string | null;
  lastUsedAt: string | null;
  active: boolean;
}

export interface KeysResult {
  keys: KeyInfo[];
}

function text(value: unknown): string | null {
  return typeof value === "string" ? value : null;
}

/** One key as the engine sends it, reduced to these fields: whatever else it adds (a prefix, a hash) is dropped. */
function keyInfo(row: unknown): KeyInfo {
  const e = (row ?? {}) as Record<string, unknown>;
  return {
    id: String(e.id ?? ""),
    name: String(e.name ?? ""),
    project: String(e.project ?? ""),
    tenant: typeof e.tenant === "string" ? e.tenant : "*",
    createdAt: text(e.createdAt),
    revokedAt: text(e.revokedAt),
    lastUsedAt: text(e.lastUsedAt),
    active: e.revokedAt === null || e.revokedAt === undefined,
  };
}

async function listHandler(ctx: ToolContext): Promise<KeysResult> {
  const res = await ctx.api.request({ method: "GET", route: "/admin/keys" });
  const keys = (res.json as { keys?: unknown } | undefined)?.keys;
  return { keys: (Array.isArray(keys) ? keys : []).map(keyInfo) };
}

export const keysList: ToolDef<typeof listInput, KeysResult> = {
  name: "keys_list",
  title: "List server keys",
  description:
    "List the engine's server keys: id, name, tenant scope, created, last used and whether revoked. Never the key " +
    "itself, a prefix of it or its hash. Creating and revoking keys (keys_create, keys_revoke) exist only when the " +
    "server was started with VITRAL_ALLOW_KEY_MANAGEMENT=1 (or --allow-key-management); otherwise use the engine " +
    "binary's own `vitral keys`.",
  input: listInput,
  safety: { mutates: false, readsData: false },
  cli: { command: "keys list" },
  handler: listHandler,
  format: (r) =>
    r.keys.length === 0
      ? "no keys"
      : renderTable(
          ["name", "tenant", "created", "last used", "status"],
          r.keys.map((k) => [k.name, k.tenant, k.createdAt ?? "-", k.lastUsedAt ?? "-", k.active ? "active" : `revoked ${k.revokedAt ?? ""}`.trim()]),
        ),
};

export interface CreatedKey {
  id: string;
  name: string;
  /** `*` is a key for the whole project. */
  tenant: string;
  /** The key itself (`vtk_...`). Shown this once: the engine keeps only its hash. */
  key: string;
}

/** The `key` field and every `vtk_` / `vak_` string of an answer: what must not leak if the answer is rejected. */
function keyMaterial(res: { json: unknown; text: string }): string[] {
  const found = new Set<string>();
  const field = (res.json as { key?: unknown } | null | undefined)?.key;
  if (typeof field === "string" && field !== "") found.add(field);
  for (const match of res.text.matchAll(/\bv[ta]k_[A-Za-z0-9_-]+/g)) found.add(match[0]);
  return [...found];
}

/** The created key out of a 2xx answer. The messages never repeat any of the answer's text. */
function issued(res: { json: unknown }, args: { name: string; tenant?: string | undefined }): CreatedKey {
  const body = res.json;
  if (body === null || typeof body !== "object" || Array.isArray(body)) {
    throw new ToolError("the engine answered the create request, but not with a key (the answer was not a JSON object)", 0, "bad_answer");
  }
  const row = body as Record<string, unknown>;
  if (typeof row.id !== "string" || row.id === "") throw new ToolError("the engine answered the create request without a key id", 0, "bad_answer");
  if (typeof row.key !== "string" || row.key === "") throw new ToolError("the engine answered the create request without the key", 0, "bad_answer");
  if (row.name !== args.name) {
    // The engine's name is not repeated: it could be the key itself, or most of it.
    throw new ToolError(
      `the engine created a key with a different name than ${JSON.stringify(args.name)}; check keys_list and revoke the stray key (keys_revoke) if it is not wanted`,
      0,
      "bad_answer",
    );
  }
  return { id: row.id, name: row.name, tenant: args.tenant ?? "*", key: row.key };
}

async function createHandler(ctx: ToolContext, args: z.output<typeof createInput>): Promise<CreatedKey> {
  const body: { name: string; tenant?: string } = { name: args.name };
  if (args.tenant !== undefined) body.tenant = args.tenant;
  let res;
  try {
    res = await ctx.api.request({ method: "POST", route: "/admin/keys", body });
  } catch (err) {
    // The engine answered with its own message: say what to do about it. (No key exists yet.)
    if (err instanceof ToolError && err.detail !== "") {
      if (err.status === 409) {
        throw new ToolError(
          `a key named ${JSON.stringify(args.name)} is already active: pick another name, or revoke that key first (keys_revoke)`,
          409,
          "name_taken",
        );
      }
      if (err.status === 400) throw new ToolError(`the engine refused the name or tenant: ${err.detail}`, 400, "invalid");
    }
    // The request may have reached the engine before the transport failed (a timeout, a dropped
    // connection): the key may exist, and its plaintext was never seen. (Not said for 400/409: no key was made.)
    if (err instanceof ToolError && err.status === 0 && err.code === "unreachable") {
      throw new ToolError(
        `${err.message}. The key may have been created before the connection failed: check keys_list and, if it is there, revoke it (keys_revoke) and create it again`,
        0,
        "unreachable",
      );
    }
    throw err;
  }
  // The plaintext is in hand from here on. A success returns it as it is (it must reach the caller,
  // so it is not a secret to scrub); a failure must not carry it, so it goes into `ctx.secrets` first.
  try {
    return issued(res, args);
  } catch (err) {
    for (const secret of keyMaterial(res)) ctx.secrets.add(secret);
    throw err;
  }
}

export const keysCreate: ToolDef<typeof createInput, CreatedKey> = {
  name: "keys_create",
  title: "Create a server key",
  description:
    "Create a server API key (vtk_...) with a name and, optionally, a tenant scope. CHANGES THE ENGINE. The key itself " +
    "is returned ONCE, in the `key` field of this result: the engine keeps only its hash and cannot show it again. " +
    "Treat it as a secret: hand it to the user, never log, store or repeat it. Only offered when the server was " +
    "started with VITRAL_ALLOW_KEY_MANAGEMENT=1 (or --allow-key-management).",
  input: createInput,
  safety: { mutates: true, readsData: false, keyManagement: true },
  cli: {
    command: "keys create",
    positional: ["name"],
    flags: { tenant: { field: "tenant", type: "string", description: "Limit the key to one tenant (default: the whole project)" } },
    examples: ["vitral keys create ci --tenant acme   # needs VITRAL_ALLOW_KEY_MANAGEMENT=1 or --allow-key-management"],
  },
  handler: createHandler,
  format: (r) =>
    [
      `created server key ${JSON.stringify(r.name)} (tenant ${r.tenant}, id ${r.id})`,
      `key: ${r.key}`,
      "This is the only time the key is shown: copy it now, the engine keeps only its hash. Keep it secret;",
      `if it leaks, revoke it with \`vitral keys revoke ${r.name}\`.`,
    ].join("\n"),
};

async function revokeHandler(ctx: ToolContext, args: z.output<typeof revokeInput>): Promise<KeyInfo> {
  let res;
  try {
    res = await ctx.api.request({ method: "DELETE", route: `/admin/keys/${encodeURIComponent(args.nameOrId)}` });
  } catch (err) {
    if (err instanceof ToolError && err.detail !== "") {
      if (err.status === 404) {
        throw new ToolError(`no key has the name or id ${JSON.stringify(args.nameOrId)} (keys_list shows them)`, 404, "not_found");
      }
      if (err.status === 409) {
        throw new ToolError(
          `${JSON.stringify(args.nameOrId)} is ambiguous: it is one key's id and another active key's name; revoke by id (keys_list shows the ids)`,
          409,
          "ambiguous",
        );
      }
    }
    throw err;
  }
  const row = res.json;
  if (row === null || typeof row !== "object" || Array.isArray(row)) {
    throw new ToolError("the engine answered the revoke request, but not with a key (the answer was not a JSON object)", 0, "bad_answer");
  }
  return keyInfo(row);
}

export const keysRevoke: ToolDef<typeof revokeInput, KeyInfo> = {
  name: "keys_revoke",
  title: "Revoke a server key",
  description:
    "Revoke a server API key by its name (an active key's) or its id. CHANGES THE ENGINE and CANNOT BE UNDONE: " +
    "every client that uses the key is refused from then on. Returns the key's metadata (never the key). Only offered " +
    "when the server was started with VITRAL_ALLOW_KEY_MANAGEMENT=1 (or --allow-key-management).",
  input: revokeInput,
  safety: { mutates: true, readsData: false, keyManagement: true },
  cli: {
    command: "keys revoke",
    positional: ["nameOrId"],
    examples: ["vitral keys revoke ci   # cannot be undone; needs VITRAL_ALLOW_KEY_MANAGEMENT=1 or --allow-key-management"],
  },
  handler: revokeHandler,
  format: (r) => `revoked server key ${JSON.stringify(r.name)} (id ${r.id}, revoked ${r.revokedAt ?? "now"}). This cannot be undone.`,
};
