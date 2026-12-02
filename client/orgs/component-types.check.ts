// Type-level check of component.d.ts (tsc -p tsconfig.component.json; never run, never shipped):
// the config line from the README compiles; a missing hook or another option does not.
import { type ComponentDescriptor, defineProject } from "@vitral-dev/cli/config";
import orgs from "@vitral-dev/orgs/component";

export const project = defineProject({ components: [orgs({ hooks: { sendInvitation: "mail:sendInvitation" } })] });
export const descriptor: ComponentDescriptor<object> = orgs({ hooks: { sendInvitation: "mail:sendInvitation" } });

// @ts-expect-error the sendInvitation hook has no default
orgs();
// @ts-expect-error the sendInvitation hook has no default
orgs({ hooks: {} });
// @ts-expect-error a hook is bound to a function name
orgs({ hooks: { sendInvitation: 1 } });
// @ts-expect-error hooks is the only option
orgs({ hooks: { sendInvitation: "mail:sendInvitation" }, other: true });
