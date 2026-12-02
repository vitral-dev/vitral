// The "./component" entry of @vitral-dev/stripe, the Stripe app: the factory a project calls in
// vitral.config.ts (apps are installed through Vitral's components mechanism).
//
//   import stripe from "@vitral-dev/stripe/component";
//   export default defineProject({
//     components: [stripe({ hooks: { onResult: "billing:onStripeResult" } })],
//   });
//
// `server.ts` is the entry the CLI bundles: it imports actions/*.ts (no build step).
import { defineComponent } from "@vitral-dev/cli/config";

export default defineComponent({
  manifest: new URL("./vitral.component.json", import.meta.url),
  entry: new URL("./server.ts", import.meta.url),
  // The only installation option is the binding of the `onResult` hook.
  optionKeys: ["hooks"],
});
