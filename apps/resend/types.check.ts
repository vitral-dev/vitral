// Type-level check of component.d.ts (tsc -p tsconfig.json; never run, never shipped): the config
// lines from the README compile, and unknown options do not.
import { type ComponentDescriptor, defineProject } from "@vitral-dev/cli/config";
import resend from "@vitral-dev/resend/component";

export const unbound = defineProject({ components: [resend()] });
export const bound = defineProject({ components: [resend({ hooks: { onResult: "mail:onResult" } })] });
export const descriptor: ComponentDescriptor<object> = resend({ hooks: {} });

// @ts-expect-error only `hooks` is an option
resend({ apiKey: "never" });
// @ts-expect-error the hook name is a string
resend({ hooks: { onResult: 1 } });
// @ts-expect-error the Resend app declares one hook, onResult
resend({ hooks: { onDone: "mail:onResult" } });
