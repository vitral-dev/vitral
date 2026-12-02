// What a failed action looks like, and how a text is scrubbed before it can leave the Stripe app.

/** What the `onResult` hook receives as `error`. */
export interface StripeFailure {
  /** The HTTP status; 0 when no request was made (bad arguments, no key). */
  status: number;
  /** Stripe's `error.type` (e.g. `invalid_request_error`); `vitral_app` for a local failure. */
  type?: string;
  /** Stripe's `error.code` (e.g. `resource_missing`); `invalid_args` or `missing_api_key` locally. */
  code?: string;
  message: string;
  /** Stripe's `error.param`: the field the error is about. */
  param?: string;
}

/** How an action ended: Stripe's object (`result`) or a failure to report. */
export type Outcome = { ok: true; result: Record<string, unknown> } | { ok: false; error: StripeFailure };

/** A request ready to send: the path under the API host and its form fields, in order. */
export interface Built {
  path: string;
  form: [string, string][];
}

/** A failure of the app itself: no request was made, so there is no HTTP status. */
export function local(code: string, message: string): StripeFailure {
  return { status: 0, type: "vitral_app", code, message };
}

export function isFailure(value: Built | [string, string][] | StripeFailure): value is StripeFailure {
  return !Array.isArray(value) && "message" in value;
}

/**
 * Removes anything key-shaped from a text that may go into an error, a result or a log: the exact
 * secrets in `secrets` and anything that looks like a Stripe secret key or webhook secret (Stripe
 * echoes a masked key in its 401 messages).
 */
export function scrub(text: string, secrets: readonly string[]): string {
  let out = text;
  for (const secret of secrets) {
    if (secret !== "") out = out.split(secret).join("[redacted]");
  }
  return out.replace(/\b(?:sk|rk)_(?:test|live)_[A-Za-z0-9*]+|\bwhsec_[A-Za-z0-9+/=*]+/g, "[redacted]");
}

export function isNonEmptyString(value: unknown): value is string {
  return typeof value === "string" && value !== "";
}
