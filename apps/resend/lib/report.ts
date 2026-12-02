// Reporting of the Resend app: how an action tells the app function bound to the `onResult` hook
// (`resend({ hooks: { onResult: "mail:onResult" } })`) what happened. Unbound, an action is fire
// and forget. `__VITRAL_OPTIONS__` is the constant the CLI inlines when it bundles the app.
import { LAST_ATTEMPT } from "./attempts";
import type { ResendOutcome, ResendTransient } from "./types";

/** The app function bound to `onResult`, or `undefined` when the install left it unbound. */
export function resendHookName(): string | undefined {
  // Always defined in the bundle the CLI builds for an installed app; the `typeof` guard is the one
  // scenes/vitral.d.ts asks for, since the identifier does not exist in any other kind of bundle.
  const options = typeof __VITRAL_OPTIONS__ === "undefined" ? undefined : __VITRAL_OPTIONS__;
  const hooks = options?.hooks;
  if (hooks === null || typeof hooks !== "object") return undefined;
  const name = (hooks as Record<string, unknown>).onResult;
  return typeof name === "string" && name !== "" ? name : undefined;
}

/**
 * Tells the app: `{ requestId, operation, ok, result? }` or `{ …, error }` (the shape the manifest
 * declares for the hook). Returns the outcome. A hook that throws fails the action.
 */
export async function resendReport<Result>(
  ctx: ActionCtx,
  requestId: string,
  operation: string,
  outcome: ResendOutcome<Result>,
): Promise<ResendOutcome<Result>> {
  const hook = resendHookName();
  if (hook === undefined) return outcome;
  const payload: Record<string, unknown> = { requestId, operation, ok: outcome.ok };
  if (outcome.ok) payload.result = outcome.result;
  else payload.error = outcome.error;
  await ctx.runMutation(hook, payload);
  return outcome;
}

/**
 * What every action does with what `resendPost` (or a validation) returned. A transient failure
 * throws, so the job retries (the engine forgets a 429/5xx step that has no later step). On the
 * last attempt (`LAST_ATTEMPT`), with a hook bound, it is reported instead and the action returns
 * normally: `ok: false`, `error.code = "retries_exhausted"`, `error.status` the last HTTP status
 * (0 when nothing answered) and the message as already scrubbed. Without a hook it throws.
 */
export async function resendFinish<Result>(
  ctx: ActionCtx,
  requestId: string,
  operation: string,
  sent: ResendOutcome<Result> | ResendTransient,
): Promise<ResendOutcome<Result>> {
  if (!("transient" in sent)) return await resendReport(ctx, requestId, operation, sent);
  if (ctx.attempt < LAST_ATTEMPT || resendHookName() === undefined) {
    const code = sent.error.code === undefined ? "" : ` ${sent.error.code}`;
    throw new Error(`resend:${operation}: transient failure (HTTP ${sent.error.status}${code}): ${sent.error.message}`);
  }
  const { status, message } = sent.error;
  return await resendReport(ctx, requestId, operation, { ok: false, error: { status, code: "retries_exhausted", message } });
}
