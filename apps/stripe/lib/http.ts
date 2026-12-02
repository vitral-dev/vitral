// The one HTTP call of the Stripe app's actions, and what each answer means.
//
//   network failure, HTTP 429, HTTP 5xx  -> throw: the job retries (the engine's Idempotency-Key
//                                           makes the retry safe) ...
//                                           except on the last attempt, when a bound hook gets
//                                           `ok: false` with code `retries_exhausted` instead;
//                                           with `Stripe-Should-Retry: false`: `ok: false` with code
//                                           `not_retryable` at once
//   a 2xx that is not a Stripe object    -> no throw: `ok: false`, code `unexpected_response` (the
//                                           engine saved the step: a retry would replay it)
//   any other answer that is not 2xx     -> no throw: an `ok: false` outcome for the hook
//                                           (409, "request in progress", included: reported, not retried)
//
// This code sets no Idempotency-Key of its own: the engine adds `<job key>:<n>` to each fetch.
import { LAST_ATTEMPT } from "./attempts.ts";
import { isNonEmptyString, type Built, type Outcome, scrub, type StripeFailure } from "./failure.ts";
import { formBody } from "./form.ts";
import { onResult } from "./options.ts";

const STRIPE_API = "https://api.stripe.com";

/**
 * A failure a retry may fix. It throws so the job retries; on the last attempt, with a hook bound
 * to tell, it returns the outcome instead (`status` is the last HTTP status, 0 for a network
 * error). With no hook the last attempt throws too: the job ends `failed`, visible in the console.
 * `message` is already scrubbed.
 */
function transient(ctx: ActionCtx, action: string, status: number, message: string): Outcome {
  if (onResult !== null && ctx.attempt >= LAST_ATTEMPT) {
    return { ok: false, error: { status, type: "vitral_app", code: "retries_exhausted", message } };
  }
  throw new Error(`stripe:${action}: ${message}`);
}

/** Sends `built` with the key and turns the answer into an outcome, or throws if a retry may help. */
export async function call(ctx: ActionCtx, action: string, built: Built, key: string): Promise<Outcome> {
  const secrets = [key];
  let res: FetchResult;
  try {
    res = await ctx.fetch(`${STRIPE_API}${built.path}`, {
      method: "POST",
      headers: {
        authorization: `Bearer ${key}`,
        "content-type": "application/x-www-form-urlencoded",
      },
      body: formBody(built.form),
    });
  } catch (err) {
    // The engine's message names the URL, never the headers; scrub it anyway.
    const text = err instanceof Error ? err.message : String(err);
    // A 2xx whose body is over the engine's limit is a fetch error, the same on every retry (the
    // step is saved and replayed): report it at once, with the status, instead of retrying.
    const tooLarge = /^fetch response \(status (\d{3})\) exceeds the limit/.exec(text);
    if (tooLarge !== null) {
      const status = Number(tooLarge[1]);
      return {
        ok: false,
        error: {
          status,
          type: "vitral_app",
          code: "unexpected_response",
          message: `Stripe answered HTTP ${status} with a body over the engine's size limit`,
        },
      };
    }
    return transient(ctx, action, 0, `request failed: ${scrub(text, secrets)}`);
  }
  if (res.status === 429 || res.status >= 500) {
    // Stripe says by itself when a retry is pointless: it caches the answer to a request that has an
    // idempotency key, and the engine sends the same key on every attempt, so the retry would get the
    // same answer. Only an explicit `Stripe-Should-Retry: false` is honored; anything else retries.
    if ((res.headers["stripe-should-retry"] ?? "").trim().toLowerCase() === "false") {
      const unknown = res.status >= 500 ? "; the object may have been created, so look it up before creating it again" : "";
      return {
        ok: false,
        error: {
          status: res.status,
          type: "vitral_app",
          code: "not_retryable",
          message: `Stripe answered HTTP ${res.status} and asked not to retry (Stripe-Should-Retry: false)${unknown}`,
        },
      };
    }
    // A retry may succeed, and the engine's Idempotency-Key makes it safe: let the job retry.
    return transient(ctx, action, res.status, `Stripe answered HTTP ${res.status}`);
  }
  let body: unknown = null;
  if (res.body !== "" && res.bodyTooLarge !== true) {
    try {
      body = JSON.parse(res.body);
    } catch {
      body = null;
    }
  }
  const record = body !== null && typeof body === "object" && !Array.isArray(body) ? (body as Record<string, unknown>) : null;
  if (res.status >= 200 && res.status < 300) {
    if (record === null || !isNonEmptyString(record.id)) {
      // The engine saved this 2xx as a finished step: a retry would replay the same body without
      // calling Stripe again, so retrying cannot help. Report it now.
      return {
        ok: false,
        error: { status: res.status, type: "vitral_app", code: "unexpected_response", message: `Stripe answered HTTP ${res.status} with an unexpected body` },
      };
    }
    return { ok: true, result: record };
  }
  // 3xx (the engine follows no redirect) and 4xx other than 429: a retry cannot fix them.
  const failure: StripeFailure = { status: res.status, message: `Stripe answered HTTP ${res.status}` };
  const err = record !== null && record.error !== null && typeof record.error === "object" ? (record.error as Record<string, unknown>) : null;
  if (err !== null) {
    if (isNonEmptyString(err.type)) failure.type = scrub(err.type, secrets);
    if (isNonEmptyString(err.code)) failure.code = scrub(err.code, secrets);
    if (isNonEmptyString(err.param)) failure.param = scrub(err.param, secrets);
    if (isNonEmptyString(err.message)) failure.message = scrub(err.message, secrets);
  }
  return { ok: false, error: failure };
}
