// Types of the "./component" entry (component.js).
import type { ComponentDescriptor } from "@vitral-dev/cli/config";

/** The installation options of `@vitral-dev/orgs`. */
export interface OrgsOptions {
  /** The app functions the component calls, by hook name. */
  hooks: {
    /**
     * The app's `internalAction` that sends the invitation email (for example
     * `"mail:sendInvitation"`). `orgs:invite` and `orgs:resendInvitation` schedule it with
     * `{ tenantId, invitationId, token, email, orgName, inviterName, role, expiresAt, resend }`;
     * the engine refuses the deploy unless the app declares it as an `internalAction` whose `args`
     * accept those fields. `token` is the invitation secret: never log it.
     */
    sendInvitation: string;
  };
}

/**
 * The orgs component: organizations, invitations by email and the roles `owner`, `admin` and
 * `member` on the shared `members` table, with an audit row per write (`orgs:<verb>` functions).
 * List it in `vitral.config.ts`:
 * `defineProject({ components: [orgs({ hooks: { sendInvitation: "mail:sendInvitation" } })] })`.
 * It replaces `@vitral-dev/members`: the two cannot be installed together. Unlike a bare
 * `ComponentFactory`, the options are required: the hook has no default.
 */
declare const orgs: (options: OrgsOptions) => ComponentDescriptor<OrgsOptions>;
export default orgs;
