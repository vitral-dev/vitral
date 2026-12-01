/**
 * Same-origin requests from the console UI to its own server.
 *
 * The UI never calls the engine. It calls relative `/api/...` paths on the
 * console origin; the session cookie (HttpOnly, invisible here) rides along
 * and the console server adds the admin token. A path that is not a plain
 * relative `/api/` path is refused before any request is made.
 */

import { CONSOLE_REQUEST_HEADER } from "../protocol";

export { CONSOLE_REQUEST_HEADER };

export type FetchLike = (input: string, init?: RequestInit) => Promise<Response>;

export class ConsolePathError extends Error {
  constructor(path: string) {
    super(`refusing non-console path: ${path}`);
    this.name = "ConsolePathError";
  }
}

/** True for `/api/...` relative paths only (no scheme, no `//host`, no backslash). */
export function isConsoleApiPath(path: string): boolean {
  return path.startsWith("/api/") && !path.startsWith("//") && !path.includes("\\") && !/[\u0000-\u001f]/.test(path);
}

export function consoleFetch(fetchImpl: FetchLike, path: string, init: RequestInit = {}): Promise<Response> {
  if (!isConsoleApiPath(path)) return Promise.reject(new ConsolePathError(path));
  const headers = new Headers(init.headers);
  headers.set(CONSOLE_REQUEST_HEADER, "1");
  if (!headers.has("accept")) headers.set("accept", "application/json");
  if (init.body !== undefined && !headers.has("content-type")) headers.set("content-type", "application/json");
  return fetchImpl(path, { ...init, headers, credentials: "same-origin", redirect: "error" });
}

export function defaultFetch(): FetchLike {
  return (input, init) => globalThis.fetch(input, init);
}

/** `{ error: { code } }` from a console or engine error body, if present. */
export async function readErrorCode(response: Response): Promise<{ code: string | null; body: unknown }> {
  let body: unknown = null;
  try {
    body = await response.json();
  } catch {
    return { code: null, body: null };
  }
  if (typeof body === "object" && body !== null && "error" in body) {
    const error = (body as { error?: unknown }).error;
    if (typeof error === "object" && error !== null && typeof (error as { code?: unknown }).code === "string") {
      return { code: (error as { code: string }).code, body };
    }
  }
  return { code: null, body };
}
