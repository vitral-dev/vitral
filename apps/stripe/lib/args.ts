// Arguments as the engine hands them over. `v.optional(x)` accepts `null` as well as an absent
// field (src/registry.rs), and a scheduled job keeps the args as they were given, so an optional
// argument can arrive as `null`. For this app `null` means "not given", exactly like absent.

/** A copy of `args` without the keys whose value is `null`. */
export function dropNulls<T extends object>(args: T): T {
  const out: Record<string, unknown> = {};
  for (const [key, value] of Object.entries(args)) {
    if (value !== null) out[key] = value;
  }
  return out as T;
}
