// Type test for `scenes/vitral.d.ts`: it is compiled, not run. It lives here and not in `scenes/`
// because the engine concatenates every `.ts` in that folder and would load this file as a scene.
//   cd client && npx -p typescript tsc -p tsconfig.scenes.json
export {};

type Equal<X, Y> = (<T>() => T extends X ? 1 : 2) extends <T>() => T extends Y ? 1 : 2 ? true : false;
function expectType<T extends true>(): T | void {}

// `args` is an object with one validator per field, as the engine reads it (`parse_args_schema`).
query("tasks:list", {
  args: { tenantId: v.string(), limit: v.optional(v.number()), tags: v.array(v.string()) },
  access: "user",
  handler: async (_ctx, args) => {
    expectType<Equal<typeof args, { tenantId: string; limit: number | undefined; tags: string[] }>>();
    return [];
  },
});

mutation("tasks:add", {
  args: { tenantId: v.string(), done: v.boolean() },
  access: "user",
  handler: async (_ctx, args) => {
    expectType<Equal<typeof args.done, boolean>>();
  },
});

internalQuery("tasks:count", { args: {}, handler: (_ctx, args) => expectType<Equal<typeof args, {}>>() });
internalMutation("tasks:touch", { args: { id: v.id("tasks") }, handler: (_ctx, args) => expectType<Equal<typeof args.id, string>>() });
internalAction("tasks:sync", { args: { n: v.int64() }, handler: (_ctx, args) => expectType<Equal<typeof args.n, number>>() });

// `v.object({ … })` as `args` does not load in the engine (`invalid validator`), so the type rejects it too.
// @ts-expect-error `args` is not a map of validators.
query("tasks:bad", { args: v.object({ tenantId: v.string() }), access: "user", handler: () => null });
