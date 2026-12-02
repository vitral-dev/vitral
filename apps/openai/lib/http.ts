// The one HTTP call the actions make, and the key it needs.
import { apiError, isTransient, scrub, textOf } from "./errors";
import { type Failure, type Outcome, failure, isRecord, parseJson } from "./result";

export const API_BASE = "https://api.openai.com";
export const KEY_NAME = "OPENAI_API_KEY";

/** The key, read when an action runs (never when the bundle loads): the variable's value, trimmed. */
export function readKey(): string | undefined {
  const raw = process.env[KEY_NAME];
  const key = typeof raw === "string" ? raw.trim() : "";
  return key === "" ? undefined : key;
}

export function missingKey(): Failure {
  return failure(0, "missing_api_key", `${KEY_NAME} is not set (vitral env set ${KEY_NAME})`);
}

/**
 * One POST to OpenAI through `ctx.fetch` (a journaled step: a retry replays a finished call and
 * does not make it again). Returns the parsed 2xx body, or a failure: transient (a network error,
 * a 429 that is a rate limit, a 5xx) or not (the rest). The engine adds
 * `Idempotency-Key: <jobKey>:<n>`; OpenAI ignores it, the journal is what prevents a second call.
 */
export async function post(ctx: ActionCtx, path: string, body: unknown, key: string): Promise<Outcome<Record<string, unknown>>> {
  let res: FetchResult;
  try {
    res = await ctx.fetch(API_BASE + path, {
      method: "POST",
      headers: { authorization: `Bearer ${key}`, "content-type": "application/json" },
      body: JSON.stringify(body),
    });
  } catch (err) {
    // A 2xx body over 1 MiB never reaches the script: the engine fails the fetch with
    // "fetch response (status 200) exceeds the limit of N bytes" and stores that failure, so every
    // retry would get the same one. It is not a network error: report it, do not retry.
    const over = /^fetch response \(status (\d+)\) exceeds the limit of \d+ bytes/.exec(textOf(err));
    if (over !== null) return failure(Number(over[1]), "unexpected_response", "OpenAI's response is over the 1 MiB fetch limit");
    return { ...failure(0, "network_error", scrub(textOf(err), key)), transient: true };
  }
  if (res.status >= 200 && res.status < 300) {
    const parsed = parseJson(res.body);
    if (!isRecord(parsed)) return failure(res.status, "unexpected_response", "OpenAI's response is not a JSON object");
    return { ok: true, result: parsed };
  }
  const error = apiError(res.status, res.bodyTooLarge === true ? "" : res.body, key, KEY_NAME);
  return isTransient(error) ? { ok: false, error, transient: true } : { ok: false, error };
}
