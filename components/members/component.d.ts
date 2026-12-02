// Types of the "./component" entry (component.js).
import type { ComponentFactory } from "@vitral-dev/cli/config";

/** `@vitral-dev/members` takes no installation options: call it as `members()`. */
export type MembersOptions = Record<string, never>;

/**
 * The members component: the `members` table that `ctx.auth.requireMember` reads, and
 * `memberAdd`, `memberSetRole`, `memberRemove` and `membersList`. List it in `vitral.config.ts`:
 * `defineProject({ components: [members()] })`.
 */
declare const members: ComponentFactory<MembersOptions>;
export default members;
