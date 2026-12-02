// The installation options the project passed to `stripe({ hooks })`, inlined by the CLI as
// `__VITRAL_OPTIONS__` when it bundles server.ts.

// Typed `| undefined` in scenes/vitral.d.ts because app scenes have none; the CLI always defines it
// in an app's own bundle (`{}` with no options).
const hooks = (__VITRAL_OPTIONS__?.hooks ?? {}) as Record<string, unknown>;

/** The app function bound to the `onResult` hook, or `null` when the project bound none. */
export const onResult: string | null = typeof hooks.onResult === "string" && hooks.onResult !== "" ? hooks.onResult : null;
