// What every action of the OpenAI app produces: an outcome, a result or an error the app can read.

/** What the app finds in the hook's `error`: never a header, never the key. */
export interface OpenAiError {
  /** The HTTP status, or 0 when no request was made or none was answered (arguments, key, network). */
  status: number;
  /** OpenAI's `error.type` (`invalid_request_error`...) when it sent one. */
  type?: string;
  /**
   * OpenAI's `error.code`, or ours: `invalid_args`, `missing_api_key`, `unexpected_response`,
   * `retries_exhausted` (the last attempt of the job failed for a reason a retry could have fixed).
   */
  code?: string;
  message: string;
}

/**
 * A failure. `transient` marks one a retry may fix (network, a 429 that is a rate limit, a 5xx):
 * lib/report.ts throws it so the job retries, or reports `retries_exhausted` on the last attempt.
 */
export interface Failure {
  ok: false;
  error: OpenAiError;
  transient?: true;
}

export type Outcome<T> = { ok: true; result: T } | Failure;

export interface Usage {
  promptTokens: number;
  completionTokens?: number;
  totalTokens: number;
}

export function failure(status: number, code: string | undefined, message: string, type?: string): Failure {
  // Keys in a readable order: { status, type?, code?, message }.
  const error: OpenAiError = {
    status,
    ...(type === undefined ? {} : { type }),
    ...(code === undefined ? {} : { code }),
    message,
  };
  return { ok: false, error };
}

/** Arguments the action refuses before any request. */
export function invalid(message: string): Failure {
  return failure(0, "invalid_args", message);
}

export function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

export function parseJson(text: string): unknown {
  try {
    return JSON.parse(text);
  } catch {
    return undefined;
  }
}

/** A finite number, or 0 (OpenAI's `usage` fields). */
export function countOf(value: unknown): number {
  return typeof value === "number" && Number.isFinite(value) ? value : 0;
}
