// The HTTP helper of the Resend app: one authenticated JSON POST to the official API.
//
// The key is read from `process.env.RESEND_API_KEY` on each call (never at module load), is only
// ever put in the Authorization header, and is not logged, returned or put in an error. No request
// header is logged. There is no base URL option on purpose.
import { resendClean, resendErrorOf, resendFail } from "./errors";
import type { ResendOutcome, ResendTransient } from "./types";

/** The official API host. Not configurable. */
const API = "https://api.resend.com";

const HEADER_VALUE = /^[\x21-\x7e]+$/;

/**
 * POSTs `body` to `path` and reads the answer of an action that creates something with an `id`:
 * `{ ok: true, result: { id } }` on a 2xx, `{ ok: false, error }` on a 4xx other than 429, and a
 * `ResendTransient` on a 429, a 5xx or no answer, which the action may retry.
 *
 * `idempotencyKey` sets the header; without it the engine adds `Idempotency-Key: <jobKey>:<n>`.
 */
export async function resendPost(
  ctx: ActionCtx,
  path: string,
  body: Record<string, unknown>,
  idempotencyKey: string | undefined,
): Promise<ResendOutcome<{ id: string }> | ResendTransient> {
  const key = process.env.RESEND_API_KEY;
  if (key === undefined || key === "") {
    return resendFail(0, "missing_api_key", "RESEND_API_KEY is not set (vitral env set RESEND_API_KEY)");
  }
  if (!HEADER_VALUE.test(key)) {
    return resendFail(0, "invalid_api_key", "RESEND_API_KEY holds characters that cannot be sent in a header");
  }
  const headers: Record<string, string> = {
    Authorization: `Bearer ${key}`,
    "Content-Type": "application/json",
  };
  if (idempotencyKey !== undefined) headers["Idempotency-Key"] = idempotencyKey;
  let res: FetchResult;
  try {
    res = await ctx.fetch(`${API}${path}`, { method: "POST", headers, body: JSON.stringify(body) });
  } catch (err) {
    const text = err instanceof Error ? err.message : String(err);
    return { transient: true, error: { status: 0, code: "network_error", message: resendClean(text, key) } };
  }
  if (res.status >= 200 && res.status < 300) {
    let id: unknown;
    try {
      id = (JSON.parse(res.body) as { id?: unknown } | null)?.id;
    } catch {
      id = undefined;
    }
    if (typeof id === "string" && id !== "") return { ok: true, result: { id } };
    return resendFail(res.status, "unexpected_response", "Resend answered without an email id");
  }
  const error = resendErrorOf(res, key);
  if (res.status === 429 || res.status >= 500) return { transient: true, error };
  return { ok: false, error };
}
