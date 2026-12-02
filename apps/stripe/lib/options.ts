// The installation options the project passed to `stripe({ hooks })`, inlined by the CLI as
// `__VITRAL_OPTIONS__` when it bundles server.ts.

const hooks = (__VITRAL_OPTIONS__.hooks ?? {}) as Record<string, unknown>;

/** The app function bound to the `onResult` hook, or `null` when the project bound none. */
export const onResult: string | null = typeof hooks.onResult === "string" && hooks.onResult !== "" ? hooks.onResult : null;
