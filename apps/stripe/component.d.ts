// Types of the "./component" entry (component.js).
import type { ComponentFactory } from "@vitral-dev/cli/config";

/** The hooks of the Stripe app: each one names a function of your own project. */
export interface StripeAppHooks {
  /**
   * An `internalMutation` of your project, called with `{ requestId, operation, ok, result?, error? }`
   * when an action of the Stripe app finishes. Left out, the actions still run and report nothing.
   */
  onResult?: string;
}

/** Installation options of the Stripe app. They are stored in clear: never put a key here. */
export interface StripeAppOptions {
  hooks?: StripeAppHooks;
}

/**
 * The Stripe app: its actions `stripe:createCustomer`, `stripe:createCheckoutSession` and
 * `stripe:verifyWebhook` (internal functions). List it in `vitral.config.ts`:
 * `defineProject({ components: [stripe({ hooks: { onResult: "billing:onStripeResult" } })] })`.
 */
declare const stripe: ComponentFactory<StripeAppOptions>;
export default stripe;
