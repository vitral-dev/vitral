/** "fixture": no engine, no model, no network. "live": a real engine and, through the proxy, a real model. */
export type Mode = "fixture" | "live";

export function parseMode(value: string | undefined): Mode {
  if (value === undefined || value === "" || value === "fixture") return "fixture";
  if (value === "live") return "live";
  throw new Error(`VITE_GENUI_MODE must be "fixture" or "live", not "${value}"`);
}

export const mode = parseMode(import.meta.env.VITE_GENUI_MODE);

/** The engine's WebSocket address (live mode). */
export const url = import.meta.env.VITE_VITRAL_URL ?? "ws://127.0.0.1:8787";

/** The tenant every query runs for. A generated screen cannot choose it. */
export const tenantId = import.meta.env.VITE_VITRAL_TENANT_ID ?? "acme";
