// Types of the "./component" entry (component.js).
import type { ComponentFactory } from "@vitral-dev/cli/config";

/** Installation options of the Resend app. They are stored in clear: never put a secret in them. */
export interface ResendAppOptions {
  hooks?: {
    /**
     * The project's `internalMutation` that receives the outcome of each Resend action:
     * `{ requestId, operation, ok, result?, error? }`. Unbound: the action still sends the email
     * and nobody is told the outcome.
     */
    onResult?: string;
  };
}

/**
 * The Resend app: the `resend:sendEmail` action. List it in `vitral.config.ts`:
 * `defineProject({ components: [resend({ hooks: { onResult: "mail:onResult" } })] })`.
 */
declare const resend: ComponentFactory<ResendAppOptions>;
export default resend;
