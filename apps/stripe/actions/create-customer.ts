// stripe:createCustomer -> POST /v1/customers. Result: { id, email }.
import { dropNulls } from "../lib/args.ts";
import { isFailure, local } from "../lib/failure.ts";
import { metadataFields } from "../lib/form.ts";
import { runAction } from "../lib/run.ts";

internalAction("stripe:createCustomer", {
  args: {
    requestId: v.string(),
    email: v.optional(v.string()),
    name: v.optional(v.string()),
    description: v.optional(v.string()),
    metadata: v.optional(v.record(v.string())),
  },
  handler: async (ctx, given) => {
    const args = dropNulls(given); // `null` means "not given"
    return runAction(
      ctx,
      "createCustomer",
      args.requestId,
      () => {
        const form: [string, string][] = [];
        for (const field of ["email", "name", "description"] as const) {
          const value = args[field];
          if (value === undefined) continue;
          if (value === "") return local("invalid_args", `${field} must not be empty`);
          form.push([field, value]);
        }
        const metadata = metadataFields(args.metadata);
        if (isFailure(metadata)) return metadata;
        form.push(...metadata);
        return { path: "/v1/customers", form };
      },
      (customer) => ({ id: customer.id, email: typeof customer.email === "string" ? customer.email : null }),
    );
  },
});
