// Mapping OpenAI's errors to what the app may see. The key never leaves in any of them.
import { type OpenAiError, failure, isRecord, parseJson } from "./result";

const MAX_MESSAGE_CHARS = 500;
const REDACTED = "[redacted]";

export function textOf(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

/**
 * Text that may reach an app or a log: the key removed wherever it appears, anything shaped like an
 * OpenAI key (OpenAI masks the key it echoes in a 401, keeping its last characters) removed too,
 * and the length bounded.
 */
export function scrub(text: string, key: string | undefined): string {
  let out = text;
  if (key !== undefined && key !== "") out = out.split(key).join(REDACTED);
  out = out.replace(/\bsk-[A-Za-z0-9_*.-]{3,}/g, REDACTED);
  return out.length > MAX_MESSAGE_CHARS ? `${out.slice(0, MAX_MESSAGE_CHARS)}...` : out;
}

/** `{ status, type?, code?, message }` from OpenAI's `{ "error": { message, type, code, param } }`. */
export function apiError(status: number, bodyText: string, key: string, keyName: string): OpenAiError {
  const parsed = parseJson(bodyText);
  const inner = isRecord(parsed) && isRecord(parsed.error) ? parsed.error : undefined;
  const type = typeof inner?.type === "string" ? inner.type : undefined;
  const code = typeof inner?.code === "string" ? inner.code : undefined;
  let message = `OpenAI answered HTTP ${status}`;
  if (status === 401) {
    // OpenAI's own text quotes a masked copy of the key it received: say it without it.
    message = `OpenAI rejected the API key (HTTP 401): check ${keyName}`;
  } else if (typeof inner?.message === "string" && inner.message !== "") {
    message = scrub(inner.message, key);
  }
  return failure(status, code, message, type).error;
}

/** A 429 for lack of quota is a billing state, not a rate limit: a retry cannot fix it. */
export function isTransient(error: OpenAiError): boolean {
  if (error.status >= 500) return true;
  return error.status === 429 && error.code !== "insufficient_quota" && error.type !== "insufficient_quota";
}

/** How a transient failure reads in a thrown error or in `retries_exhausted`: no headers, no key. */
export function transientText(error: OpenAiError): string {
  if (error.status === 0) return `request failed: ${error.message}`;
  return `HTTP ${error.status}${error.code === undefined ? "" : ` (${error.code})`}: ${error.message}`;
}
