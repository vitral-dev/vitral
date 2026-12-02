// `keys_list`: the server keys the engine knows (`GET /admin/keys`), as `vitral keys list` of the
// engine binary shows them, minus the key prefix. Creating and revoking keys is not offered here:
// a new key's secret would pass through the tool's output, and a revoked key cannot be undone.
import { z } from "zod";

import { renderTable } from "./format.ts";
import type { ToolContext, ToolDef } from "./types.ts";

const input = z.object({});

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

async function handler(ctx: ToolContext): Promise<KeysResult> {
  const res = await ctx.api.request({ method: "GET", route: "/admin/keys" });
  const keys = (res.json as { keys?: unknown } | undefined)?.keys;
  // Only these fields are copied: whatever else the engine adds (a prefix, a hash) is dropped.
  return {
    keys: (Array.isArray(keys) ? keys : []).map((k): KeyInfo => {
      const e = (k ?? {}) as Record<string, unknown>;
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
    }),
  };
}

export const keysList: ToolDef<typeof input, KeysResult> = {
  name: "keys_list",
  title: "List server keys",
  description:
    "List the engine's server keys: id, name, tenant scope, created, last used and whether revoked. Never the key " +
    "itself, a prefix of it or its hash. Creating or revoking keys is done with the engine binary's own `vitral keys`.",
  input,
  safety: { mutates: false, readsData: false },
  cli: { command: "keys list" },
  handler,
  format: (r) =>
    r.keys.length === 0
      ? "no keys"
      : renderTable(
          ["name", "tenant", "created", "last used", "status"],
          r.keys.map((k) => [k.name, k.tenant, k.createdAt ?? "-", k.lastUsedAt ?? "-", k.active ? "active" : `revoked ${k.revokedAt ?? ""}`.trim()]),
        ),
};
