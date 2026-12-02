// The "./component" entry of @vitral-dev/resend: the factory a project calls in vitral.config.ts.
// (The Resend app is installed through Vitral's components mechanism; the entry name is fixed.)
//
//   import resend from "@vitral-dev/resend/component";
//   export default defineProject({ components: [resend({ hooks: { onResult: "mail:onResult" } })] });
//
// `server.ts` imports the action files (actions/*.ts); it is hand-written and committed.
import { defineComponent } from "@vitral-dev/cli/config";

export default defineComponent({
  manifest: new URL("./vitral.component.json", import.meta.url),
  entry: new URL("./server.ts", import.meta.url),
  // The only installation option is `hooks`; any other key is an error.
  optionKeys: ["hooks"],
});
