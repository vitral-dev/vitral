// Stripe's request encoding: `application/x-www-form-urlencoded`, with brackets for nested fields
// (`metadata[order]=42`, `line_items[0][price]=price_123`). Scene code has no `URLSearchParams`.
import { local, type StripeFailure } from "./failure.ts";

/** One form value: `encodeURIComponent` (which also escapes `&`, `=`, `+`, `[` and `]`). */
function enc(text: string): string {
  return encodeURIComponent(text);
}

/** `a=b&c[d]=e`: the brackets are Stripe's nesting syntax, so only the segments are escaped. */
export function formBody(fields: readonly [string, string][]): string {
  return fields.map(([name, value]) => `${name}=${enc(value)}`).join("&");
}

/** A field name like `metadata[order]`: each segment escaped, the brackets kept. */
export function fieldPath(base: string, ...segments: (string | number)[]): string {
  return base + segments.map((s) => `[${enc(String(s))}]`).join("");
}

/** `metadata[key]=value` fields; a bad shape is a `StripeFailure`. */
export function metadataFields(metadata: Record<string, string> | undefined): [string, string][] | StripeFailure {
  const out: [string, string][] = [];
  if (metadata === undefined) return out;
  for (const key of Object.keys(metadata)) {
    if (key === "") return local("invalid_args", "metadata keys must not be empty");
    // Stripe does not allow brackets in metadata keys, and they are its nesting syntax in a form.
    if (key.includes("[") || key.includes("]")) return local("invalid_args", "metadata keys must not contain [ or ]");
    const value = metadata[key];
    if (typeof value !== "string") return local("invalid_args", "metadata values must be strings");
    out.push([fieldPath("metadata", key), value]);
  }
  return out;
}
