// The life of one action: build the request, check the key, send it, tell your project.
//
// The key is read from process.env when the action runs, and it is never logged, returned, stored
// in an error or sent to the hook.
import { type Built, isFailure, local, type Outcome, type StripeFailure } from "./failure.ts";
import { call } from "./http.ts";
import { onResult } from "./options.ts";

/**
 * Tells your project how the request ended, through the `onResult` hook the project bound. Without a
 * bound hook there is nothing to tell. If your project's mutation throws, so does the action: the job
 * retries, replaying the saved fetch step.
 */
async function report(ctx: ActionCtx, requestId: string, action: string, outcome: Outcome): Promise<void> {
  if (onResult === null) {
    // Nobody to tell: leave a trace in the function logs. Messages are scrubbed and name no key.
    if (!outcome.ok) console.error(`stripe:${action}: ${outcome.error.code ?? `HTTP ${outcome.error.status}`}: ${outcome.error.message}`);
    return;
  }
  const payload: Record<string, unknown> = { requestId, operation: action, ok: outcome.ok };
  if (outcome.ok) payload.result = outcome.result;
  else payload.error = outcome.error;
  await ctx.runMutation(onResult, payload);
}

/**
 * Runs one action: `build` makes the request (or a failure for a bad argument), `pick` keeps the
 * fields of Stripe's object that your project receives. `action` is the camelCase action name and the
 * `operation` the hook receives.
 */
export async function runAction(
  ctx: ActionCtx,
  action: string,
  requestId: string,
  build: () => Built | StripeFailure,
  pick: (response: Record<string, unknown>) => Record<string, unknown>,
): Promise<{ ok: boolean }> {
  let outcome: Outcome;
  let built: Built | StripeFailure;
  try {
    built = build();
  } catch {
    // An argument of a shape the validators let through: a retry cannot fix it, so tell the app.
    built = local("invalid_args", "the arguments could not be read");
  }
  if (isFailure(built)) {
    outcome = { ok: false, error: built };
  } else {
    const key = process.env.STRIPE_SECRET_KEY;
    if (key === undefined || key === "") {
      outcome = { ok: false, error: local("missing_api_key", "STRIPE_SECRET_KEY is not set") };
    } else {
      const sent = await call(ctx, action, built, key);
      outcome = sent.ok ? { ok: true, result: pick(sent.result) } : sent;
    }
  }
  await report(ctx, requestId, action, outcome);
  return { ok: outcome.ok };
}
