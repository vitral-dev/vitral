// @vitral-dev/stripe: the server entry of the Stripe app, the file the CLI bundles into the app's own
// unit. It only imports the action files (relative imports: the CLI refuses any bare import); the
// code is hand-written, with no build step.
//
//   actions/create-customer.ts          internalAction   stripe:createCustomer
//   actions/create-checkout-session.ts  internalAction   stripe:createCheckoutSession
//   actions/verify-webhook.ts           internalMutation stripe:verifyWebhook
//   lib/*.ts                            what the actions share (form encoding, HTTP call, reporting)
//
// It type-checks against scenes/vitral.d.ts and cli/src/component-globals.d.ts (tsconfig.server.json).
import "./actions/create-customer.ts";
import "./actions/create-checkout-session.ts";
import "./actions/verify-webhook.ts";
