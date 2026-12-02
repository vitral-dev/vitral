// Type-level check of component.d.ts (tsc -p tsconfig.json; never run, never shipped): the config
// lines from the README compile, and unknown options or a wrong hook type do not.
import { type ComponentDescriptor, defineProject } from "@vitral-dev/cli/config";
import openai from "@vitral-dev/openai/component";

export const bare = defineProject({ components: [openai()] });
export const bound = defineProject({ components: [openai({ hooks: { onResult: "ai:onResult" } })] });
export const descriptor: ComponentDescriptor<object> = openai({ hooks: {} });

// @ts-expect-error there is no such option
openai({ apiKey: "never an option" });
// @ts-expect-error there is no such hook
openai({ hooks: { onDone: "ai:onResult" } });
// @ts-expect-error a hook is bound to a function name
openai({ hooks: { onResult: 1 } });
