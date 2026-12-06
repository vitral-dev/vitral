import { makeApi, type FunctionRef } from "@vitral-dev/client";

/** A row of `notes`, as scenes/hello.ts writes it. */
export interface Note {
  id: string;
  tenantId: string;
  text: string;
  at: number;
}

// The argument and result types of scenes/hello.ts, written by hand. After `deploy` or `codegen` has
// written generated/api.d.ts, `makeApi<Api>()` with `import type { Api } from "../../generated/api"`
// types the arguments of every function of scenes/ for you (the results of hello.ts come out as
// `unknown`, so keep `Note`). Rename the functions here when you replace hello.ts.
interface Functions {
  listNotes: FunctionRef<"query", { tenantId: string }, Note[]>;
  addNote: FunctionRef<"mutation", { tenantId: string; text: string }, { id: string }>;
}

export const api = makeApi<Functions>();
