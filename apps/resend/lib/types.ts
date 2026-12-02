// Types shared by the actions of the Resend app. `ActionCtx` and `FetchResult` are the scene
// globals of scenes/vitral.d.ts.

/** What the app function bound to `onResult` receives as `error`. */
export interface ResendError {
  /** The HTTP status of Resend's answer, or `0` when no request was made or none was answered. */
  status: number;
  /**
   * Resend's error `name` (`validation_error`, …) or one of this app's own codes: `invalid_request`,
   * `api_key_not_set`, `api_key_not_header_safe`, `unexpected_response`, `retries_exhausted`.
   */
  code?: string;
  message: string;
}

/** The outcome of an action, as `onResult` receives it. */
export type ResendOutcome<Result = unknown> = { ok: true; result: Result } | { ok: false; error: ResendError };

/** A transient failure: HTTP 429 or 5xx, or no answer at all. The action decides what to do. */
export interface ResendTransient {
  transient: true;
  error: ResendError;
}
