// Nothing secret leaves a tool: not the admin token, the metrics token, the server key, nor an
// environment value the tool handled. `runTool` passes every result and every error message
// through here as a last line of defence; the tools also avoid putting secrets in them to begin
// with.

/** Shorter values are not scrubbed: they would match ordinary text (`true`, `dev`). Tokens and keys
 * are far longer (the engine requires 16+ characters for its tokens). */
export const MIN_SECRET_CHARS = 8;

export const REDACTED = "[redacted]";

function scrubText(text: string, secrets: readonly string[]): string {
  let out = text;
  for (const secret of secrets) {
    if (out.includes(secret)) out = out.split(secret).join(REDACTED);
  }
  return out;
}

/** The secrets worth scrubbing, longest first so a secret that contains another goes first. */
export function scrubbable(secrets: Iterable<string | undefined>): string[] {
  const out = new Set<string>();
  for (const secret of secrets) {
    if (secret !== undefined && secret.length >= MIN_SECRET_CHARS) out.add(secret);
  }
  return [...out].sort((a, b) => b.length - a.length);
}

/** A copy of a JSON value with every secret in its strings (and keys) replaced. */
export function scrubValue<T>(value: T, secrets: Iterable<string | undefined>): T {
  const list = scrubbable(secrets);
  if (list.length === 0) return value;
  const walk = (node: unknown): unknown => {
    if (typeof node === "string") return scrubText(node, list);
    if (Array.isArray(node)) return node.map(walk);
    if (node !== null && typeof node === "object") {
      return Object.fromEntries(Object.entries(node).map(([key, item]) => [scrubText(key, list), walk(item)]));
    }
    return node;
  };
  return walk(value) as T;
}

export function scrubMessage(message: string, secrets: Iterable<string | undefined>): string {
  return scrubText(message, scrubbable(secrets));
}

/** What `env get` shows instead of a value: no character of it, only its length. */
export function maskValue(value: string): { value: string; length: number } {
  return { value: "••••", length: [...value].length };
}
