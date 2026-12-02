// Ending an action: handing its outcome to the app's `onResult` hook.
import { transientText } from "./errors";
import { LAST_ATTEMPT } from "./last-attempt";
import { type Outcome, failure, isRecord } from "./result";

/** The hook the app bound with `openai({ hooks: { onResult } })`, if any. */
export function boundHook(): string | undefined {
  // Always defined in this app's bundle (the CLI inlines the install options, `{}` with none); the
  // type from scenes/vitral.d.ts also allows `undefined`, for scenes bundled outside an app.
  const hooks = __VITRAL_OPTIONS__?.hooks;
  if (!isRecord(hooks)) return undefined;
  const name = hooks.onResult;
  return typeof name === "string" && name !== "" ? name : undefined;
}

/**
 * Ends an action. A transient failure is thrown, so the job retries it (the OpenAI call a finished
 * step made is replayed from the journal, not repeated), except on the last attempt: if the app
 * bound the hook, it is told `ok: false` with `error.code = "retries_exhausted"` and the action
 * returns; without a hook it throws again and the job ends `failed`. Anything else is logged
 * (status and code only, never OpenAI's text) if it is a failure, and handed to the hook. If the
 * hook's mutation throws, so does the action: the job retries.
 */
export async function finish(ctx: ActionCtx, requestId: string, operation: string, outcome: Outcome<unknown>): Promise<null> {
  const hook = boundHook();
  let reported = outcome;
  if (!outcome.ok && outcome.transient === true) {
    if (hook === undefined || ctx.attempt < LAST_ATTEMPT) throw new Error(`${operation}: ${transientText(outcome.error)}`);
    reported = failure(outcome.error.status, "retries_exhausted", `gave up after ${LAST_ATTEMPT + 1} attempts: ${transientText(outcome.error)}`);
  }
  if (!reported.ok) {
    const { status, code } = reported.error;
    console.log(`${operation} ${requestId.slice(0, 80)}: failed (status ${status}${code === undefined ? "" : `, ${code}`})`);
  }
  if (hook === undefined) return null;
  const payload: Record<string, unknown> = { requestId, operation, ok: reported.ok };
  if (reported.ok) payload.result = reported.result;
  else payload.error = reported.error;
  await ctx.runMutation(hook, payload);
  return null;
}
