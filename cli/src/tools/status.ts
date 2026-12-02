// `status`: which engine, whether it is allowed, reachable and accepts the admin token, what is
// deployed. It is the one tool that runs against a blocked engine, and then it does not touch the
// network at all (its `api` refuses every request): it only says why the engine is blocked.
import { z } from "zod";

import type { ApiResponse } from "./engine-api.ts";
import { ToolError } from "./errors.ts";
import { plural, renderFields } from "./format.ts";
import { hostOf } from "./locality.ts";
import type { ToolContext, ToolDef } from "./types.ts";

const input = z.object({});

export interface StatusResult {
  engine: {
    url: string;
    host: string;
    /** On this machine (a loopback host in the URL). */
    local: boolean;
    access: "allowed" | "blocked";
    /** Why the engine is blocked, naming the flag to change. */
    blockedReason: string | null;
    /** The URL is `http://` and not local: the admin token would cross the network in clear. */
    cleartextRemote: boolean;
  };
  policy: {
    dangerouslyAllowRemoteEngine: boolean;
    allowRemoteData: boolean;
    /** What is in force: the flag is honored for a local engine only. */
    revealEnvValues: boolean;
    /** `VITRAL_ALLOW_KEY_MANAGEMENT` or `--allow-key-management`: `keys_create` and `keys_revoke` are offered. */
    allowKeyManagement: boolean;
    disabledTools: string[];
  };
  /** Which credentials were given: never their values. */
  credentials: { adminToken: boolean; metricsToken: boolean; serverKey: boolean };
  /** Absent while the engine is blocked. */
  health: { reachable: boolean; ok: boolean; detail: string } | null;
  admin: { tokenAccepted: boolean | null; detail: string } | null;
  /** From `GET /admin/functions`: where the scenes come from and what is deployed. */
  scenes: {
    source: string;
    sha256: string | null;
    appliedAt: string | null;
    deployInProgress: boolean;
    lastError: string | null;
    functions: number;
    tables: number;
  } | null;
  components: { name: string; package: string; version: string; mode: string }[] | null;
}

const SOFT = [401, 403, 404, 429, 500, 502, 503, 504];

function record(value: unknown): Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value) ? (value as Record<string, unknown>) : {};
}

function str(value: unknown): string | null {
  return typeof value === "string" ? value : null;
}

async function attempt(ctx: ToolContext, route: string): Promise<ApiResponse | string> {
  try {
    return await ctx.api.request({ method: "GET", route, accept: SOFT });
  } catch (err) {
    if (err instanceof ToolError && err.status === 0) return err.message;
    throw err;
  }
}

async function handler(ctx: ToolContext): Promise<StatusResult> {
  const result: StatusResult = {
    engine: {
      url: ctx.url,
      host: hostOf(ctx.url),
      local: ctx.local,
      access: ctx.access.allowed ? "allowed" : "blocked",
      blockedReason: ctx.access.reason,
      cleartextRemote: !ctx.local && ctx.url.startsWith("http:"),
    },
    policy: {
      dangerouslyAllowRemoteEngine: ctx.policy.dangerouslyAllowRemoteEngine,
      allowRemoteData: ctx.policy.allowRemoteData,
      revealEnvValues: ctx.policy.revealEnvValues && ctx.local,
      allowKeyManagement: ctx.policy.allowKeyManagement,
      disabledTools: [...ctx.policy.disabledTools],
    },
    credentials: { adminToken: ctx.has.adminToken, metricsToken: ctx.has.metricsToken, serverKey: ctx.has.serverKey },
    health: null,
    admin: null,
    scenes: null,
    components: null,
  };
  if (!ctx.access.allowed) return result;

  const health = await attempt(ctx, "/health");
  if (typeof health === "string") {
    result.health = { reachable: false, ok: false, detail: health };
    return result;
  }
  result.health = {
    reachable: true,
    ok: health.status === 200,
    detail: health.status === 200 ? "ok" : `HTTP ${health.status}: ${health.text.trim().slice(0, 100)}`,
  };
  if (!ctx.has.adminToken) {
    result.admin = { tokenAccepted: null, detail: "no admin token given (set VITRAL_ADMIN_TOKEN or pass --token)" };
    return result;
  }
  const functions = await attempt(ctx, "/admin/functions");
  if (typeof functions === "string") {
    result.admin = { tokenAccepted: null, detail: functions };
    return result;
  }
  if (functions.status === 200) {
    result.admin = { tokenAccepted: true, detail: "the engine accepted the admin token" };
    const body = record(functions.json);
    const last = record(body.lastError);
    result.scenes = {
      source: str(body.source) ?? "unknown",
      sha256: str(body.sha256),
      appliedAt: str(body.appliedAt),
      deployInProgress: body.deployInProgress === true,
      lastError: str(last.message),
      functions: Array.isArray(body.functions) ? body.functions.length : 0,
      tables: Array.isArray(body.tables) ? body.tables.length : 0,
    };
  } else if (functions.status === 401) {
    result.admin = { tokenAccepted: false, detail: "the engine rejected the admin token (check VITRAL_ADMIN_TOKEN or --token)" };
    return result;
  } else if (functions.status === 404) {
    result.admin = {
      tokenAccepted: null,
      detail: "the admin routes are off: the engine needs VITRAL_ADMIN_TOKEN (16+ characters) set",
    };
    return result;
  } else {
    result.admin = { tokenAccepted: null, detail: `GET /admin/functions answered HTTP ${functions.status}` };
    return result;
  }
  const components = await attempt(ctx, "/admin/components");
  if (typeof components !== "string" && components.status === 200) {
    const list = record(components.json).components;
    result.components = Array.isArray(list)
      ? list.map((entry) => {
          const c = record(entry);
          return { name: str(c.name) ?? "", package: str(c.package) ?? "", version: str(c.version) ?? "", mode: str(c.mode) ?? "" };
        })
      : [];
  }
  return result;
}

function format(r: StatusResult): string {
  const fields: [string, string][] = [
    ["engine", `${r.engine.url} (${r.engine.local ? "on this machine" : "NOT on this machine"})`],
    ["access", r.engine.access === "allowed" ? "allowed" : `blocked: ${r.engine.blockedReason ?? ""}`],
  ];
  if (r.engine.cleartextRemote) fields.push(["warning", "the URL is http://: the admin token would cross the network in clear"]);
  if (r.health !== null) fields.push(["health", r.health.reachable ? r.health.detail : `unreachable: ${r.health.detail}`]);
  if (r.admin !== null) {
    const state = r.admin.tokenAccepted === true ? "accepted" : r.admin.tokenAccepted === false ? "rejected" : "unknown";
    fields.push(["admin token", `${state} (${r.admin.detail})`]);
  }
  if (r.scenes !== null) {
    fields.push(["scenes source", r.scenes.source === "push" ? "push (development engine: vitral deploy / dev push here)" : r.scenes.source]);
    fields.push(["deployed", r.scenes.sha256 === null ? "nothing yet" : `${r.scenes.sha256.slice(0, 12)} at ${r.scenes.appliedAt ?? "?"}`]);
    fields.push(["surface", `${plural(r.scenes.functions, "function")}, ${plural(r.scenes.tables, "table")}`]);
    if (r.scenes.deployInProgress) fields.push(["deploy", "in progress"]);
    if (r.scenes.lastError !== null) fields.push(["last deploy error", r.scenes.lastError.split("\n")[0] ?? ""]);
  }
  if (r.components !== null) {
    fields.push([
      "components",
      r.components.length === 0 ? "none" : r.components.map((c) => `${c.name}@${c.version} (${c.mode})`).join(", "),
    ]);
  }
  const has = (given: boolean) => (given ? "given" : "not given");
  fields.push(["credentials", `admin token ${has(r.credentials.adminToken)}, metrics token ${has(r.credentials.metricsToken)}, server key ${has(r.credentials.serverKey)}`]);
  fields.push([
    "flags",
    `remote engine ${r.policy.dangerouslyAllowRemoteEngine ? "allowed" : "blocked"}, remote data ${r.policy.allowRemoteData ? "allowed" : "blocked"}, env values ${r.policy.revealEnvValues ? "shown" : "masked"}, key management ${r.policy.allowKeyManagement ? "on" : "off"}` +
      (r.policy.disabledTools.length > 0 ? `, disabled: ${r.policy.disabledTools.join(", ")}` : ""),
  ]);
  return renderFields(fields);
}

export const status: ToolDef<typeof input, StatusResult> = {
  name: "status",
  title: "Engine status",
  description:
    "Show which Vitral engine the tools talk to: its URL, whether it is on this machine, whether it is reachable, " +
    "whether the admin token is accepted, where its scenes come from (push mode is a development engine), what is " +
    "deployed and which components are installed. Reports which safety flags are in force. Start here. " +
    "Never shows a token. Against a blocked engine it makes no request at all.",
  input,
  safety: { mutates: false, readsData: false, offline: true },
  cli: { command: "status" },
  handler,
  format,
};
