// Type-level check of component.d.ts, the Stripe app's options (tsc -p tsconfig.json; never run,
// never shipped): the config lines from the README compile, and unknown options do not.
import { type ComponentDescriptor, defineProject } from "@vitral-dev/cli/config";
import stripe from "@vitral-dev/stripe/component";

export const project = defineProject({
  components: [stripe({ hooks: { onResult: "billing:onStripeResult" } })],
});
export const bare: ComponentDescriptor<object> = stripe();
export const empty: ComponentDescriptor<object> = stripe({ hooks: {} });

// @ts-expect-error an API key is not an option (it is an environment variable)
stripe({ apiKey: "x" });
// @ts-expect-error the app declares one hook only
stripe({ hooks: { onDone: "billing:onDone" } });
// @ts-expect-error a hook is bound to the name of a function
stripe({ hooks: { onResult: 42 } });
