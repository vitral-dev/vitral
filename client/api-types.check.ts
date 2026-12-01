// Type test for `makeApi`: it is compiled, not run. It fails if the `api.d.ts` types get erased.
//   cd client && npx -p typescript@5 tsc -p tsconfig.types.json
import { makeApi, type ArgsOfRef, type FnLike, type ReturnsOfRef } from "./vitral";

// The shape `vitral codegen` writes to `api.d.ts` (`src/codegen.rs`).
interface FunctionRef<K extends "query" | "mutation" | "action", A, R> {
  kind: K;
  name: string;
  __args?: A;
  __returns?: R;
}

interface Api {
  listTasks: FunctionRef<"query", { tenantId: string }, { title: string }[]>;
  "crm:add": FunctionRef<"mutation", { tenantId: string; n: number }, null>;
}

type Equal<X, Y> = (<T>() => T extends X ? 1 : 2) extends <T>() => T extends Y ? 1 : 2 ? true : false;
function expectType<T extends true>(): T | void {}

const api = makeApi<Api>();

expectType<Equal<ArgsOfRef<typeof api.listTasks>, { tenantId: string }>>();
expectType<Equal<ReturnsOfRef<typeof api.listTasks>, { title: string }[]>>();
expectType<Equal<ArgsOfRef<(typeof api)["crm:add"]>, { tenantId: string; n: number }>>();
expectType<Equal<ReturnsOfRef<(typeof api)["crm:add"]>, null>>();

// The signature of `useQuery` (`react.tsx`).
declare function useQueryLike<F extends FnLike>(ref: F, args: ArgsOfRef<F> | "skip"): ReturnsOfRef<F> | undefined;

const rows = useQueryLike(api.listTasks, { tenantId: "t1" });
expectType<Equal<typeof rows, { title: string }[] | undefined>>();
// @ts-expect-error `tenantId` is a string.
useQueryLike(api.listTasks, { tenantId: 1 });
// @ts-expect-error missing `n`.
useQueryLike(api["crm:add"], { tenantId: "t1" });

// A `makeApi` ref is still `FnLike` and carries `name`.
const ref: FnLike = api.listTasks;
const name: string = api.listTasks.name;

// Without generated types (`unknown`) it behaves as before: any args and any result.
const loose = makeApi<{ list: unknown }>();
expectType<Equal<ArgsOfRef<typeof loose.list>, any>>();
expectType<Equal<ReturnsOfRef<typeof loose.list>, any>>();
const looseRef: FnLike = loose.list;

// A plain string still works.
expectType<Equal<ArgsOfRef<"listTasks">, Record<string, import("./vitral").Json>>>();

export { ref, name, looseRef };
