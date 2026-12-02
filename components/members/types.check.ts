// Type-level check of component.d.ts (tsc -p tsconfig.json; never run, never shipped): the config
// line from the README compiles, and options do not.
import { type ComponentDescriptor, defineProject } from "@vitral-dev/cli/config";
import members from "@vitral-dev/members/component";

export const project = defineProject({ components: [members()] });
export const descriptor: ComponentDescriptor<object> = members();

// @ts-expect-error members takes no installation options
members({ hooks: {} });
