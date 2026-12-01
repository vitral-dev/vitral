/**
 * Operator session calls. The admin token is sent once, to `POST /api/session`
 * on the console origin. It is not kept in memory, storage, or a readable
 * cookie after this call returns.
 */

import { SESSION_PATH } from "../protocol";
import { consoleFetch, defaultFetch, readErrorCode, type FetchLike } from "./http";

export { SESSION_PATH };

export type SignInError =
  | "invalid_token"
  | "wrong_credential"
  | "admin_disabled"
  | "engine_unreachable"
  | "engine_error"
  | "rate_limited"
  | "network"
  | "unknown";

export type SignInResult = { ok: true; expiresAt: string } | { ok: false; error: SignInError };

const SIGN_IN_ERRORS: ReadonlySet<string> = new Set([
  "invalid_token",
  "wrong_credential",
  "admin_disabled",
  "engine_unreachable",
  "engine_error",
  "rate_limited",
]);

export interface SessionClient {
  signIn(token: string): Promise<SignInResult>;
  signOut(): Promise<void>;
  status(): Promise<{ authenticated: boolean; expiresAt?: string }>;
}

export function createSessionClient(options: { fetch?: FetchLike } = {}): SessionClient {
  const fetchImpl = options.fetch ?? defaultFetch();
  return {
    async signIn(token) {
      let response: Response;
      try {
        response = await consoleFetch(fetchImpl, SESSION_PATH, { method: "POST", body: JSON.stringify({ token }) });
      } catch {
        return { ok: false, error: "network" };
      }
      if (response.ok) {
        const body = (await response.json().catch(() => null)) as { expiresAt?: unknown } | null;
        return { ok: true, expiresAt: typeof body?.expiresAt === "string" ? body.expiresAt : "" };
      }
      const { code } = await readErrorCode(response);
      if (code !== null && SIGN_IN_ERRORS.has(code)) return { ok: false, error: code as SignInError };
      // A malformed token is refused before the engine is asked.
      if (code === "invalid_request") return { ok: false, error: "invalid_token" };
      return { ok: false, error: "unknown" };
    },
    async signOut() {
      await consoleFetch(fetchImpl, SESSION_PATH, { method: "DELETE" }).catch(() => undefined);
    },
    async status() {
      try {
        const response = await consoleFetch(fetchImpl, SESSION_PATH, { method: "GET" });
        if (!response.ok) return { authenticated: false };
        const body = (await response.json()) as { expiresAt?: unknown };
        return { authenticated: true, expiresAt: typeof body.expiresAt === "string" ? body.expiresAt : undefined };
      } catch {
        return { authenticated: false };
      }
    },
  };
}
