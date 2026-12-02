// Error mapping of the Resend app: a message that is safe to hand to the app function bound to
// `onResult`. Nothing here ever sees a request header; the key is only used to scrub text.
import type { ResendError, ResendOutcome } from "./types";

/** Longest error message handed to the app. */
const MAX_MESSAGE = 500;

/** Text safe to hand to the app: no copy of the key, bounded. */
export function resendClean(text: string, key: string | undefined): string {
  let out = text;
  if (key !== undefined && key !== "") out = out.split(key).join("[redacted]");
  return out.length > MAX_MESSAGE ? `${out.slice(0, MAX_MESSAGE)}…` : out;
}

/** A failure that is the app's to know about and that a retry cannot fix. */
export function resendFail(status: number, code: string, message: string): ResendOutcome<never> {
  return { ok: false, error: { status, code, message } };
}

/** The `error` of a Resend answer that is not a success: its status, `name` and `message`. */
export function resendErrorOf(res: FetchResult, key: string): ResendError {
  let parsed: unknown;
  try {
    parsed = res.body === "" ? undefined : JSON.parse(res.body);
  } catch {
    parsed = undefined;
  }
  const obj = parsed !== null && typeof parsed === "object" ? (parsed as Record<string, unknown>) : {};
  const code = typeof obj.name === "string" ? obj.name : undefined;
  const message =
    typeof obj.message === "string" && obj.message !== ""
      ? resendClean(obj.message, key)
      : res.bodyTooLarge === true
        ? "the response was too large to read"
        : `Resend answered HTTP ${res.status}`;
  return code === undefined ? { status: res.status, message } : { status: res.status, code, message };
}
