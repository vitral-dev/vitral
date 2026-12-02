// stripe:createCheckoutSession -> POST /v1/checkout/sessions. Result: { id, url, mode }.
import { dropNulls } from "../lib/args.ts";
import { isFailure, local } from "../lib/failure.ts";
import { fieldPath, metadataFields } from "../lib/form.ts";
import { runAction } from "../lib/run.ts";

internalAction("stripe:createCheckoutSession", {
  args: {
    requestId: v.string(),
    mode: v.union(v.literal("payment"), v.literal("subscription"), v.literal("setup")),
    successUrl: v.string(),
    cancelUrl: v.optional(v.string()),
    lineItems: v.optional(v.array(v.object({ price: v.string(), quantity: v.number() }))),
    customer: v.optional(v.string()),
    customerEmail: v.optional(v.string()),
    clientReferenceId: v.optional(v.string()),
    currency: v.optional(v.string()),
    metadata: v.optional(v.record(v.string())),
  },
  handler: async (ctx, given) => {
    const args = dropNulls(given); // `null` means "not given"
    return runAction(
      ctx,
      "createCheckoutSession",
      args.requestId,
      () => {
        if (args.successUrl === "") return local("invalid_args", "successUrl must not be empty");
        if (args.customer !== undefined && args.customerEmail !== undefined) {
          return local("invalid_args", "customer and customerEmail cannot both be set");
        }
        const form: [string, string][] = [
          ["mode", args.mode],
          ["success_url", args.successUrl],
        ];
        const optional: [string, string | undefined][] = [
          ["cancel_url", args.cancelUrl],
          ["customer", args.customer],
          ["customer_email", args.customerEmail],
          ["client_reference_id", args.clientReferenceId],
          ["currency", args.currency],
        ];
        for (const [name, value] of optional) {
          if (value === undefined) continue;
          if (value === "") return local("invalid_args", `${name} must not be empty`);
          form.push([name, value]);
        }
        // Stripe requires `currency` in setup mode unless allowed_payment_method_types is set, which
        // this action does not expose: without it every setup session would be a 400.
        if (args.mode === "setup" && args.currency === undefined) {
          return local("invalid_args", 'currency is required when mode is "setup"');
        }
        const items = args.lineItems;
        if (items === undefined || items.length === 0) {
          if (args.mode !== "setup") return local("invalid_args", `lineItems is required when mode is "${args.mode}"`);
        } else if (args.mode === "setup") {
          // A setup session collects a payment method: Stripe takes no line items in this mode.
          return local("invalid_args", 'lineItems is not allowed when mode is "setup"');
        } else {
          for (const [i, item] of items.entries()) {
            if (item.price === "") return local("invalid_args", `lineItems[${i}].price must not be empty`);
            if (!Number.isInteger(item.quantity) || item.quantity < 1) {
              return local("invalid_args", `lineItems[${i}].quantity must be a whole number of at least 1`);
            }
            form.push([fieldPath("line_items", i, "price"), item.price]);
            form.push([fieldPath("line_items", i, "quantity"), String(item.quantity)]);
          }
        }
        const metadata = metadataFields(args.metadata);
        if (isFailure(metadata)) return metadata;
        form.push(...metadata);
        return { path: "/v1/checkout/sessions", form };
      },
      (session) => ({
        id: session.id,
        url: typeof session.url === "string" ? session.url : null,
        mode: typeof session.mode === "string" ? session.mode : null,
      }),
    );
  },
});
