// The "./component" entry of @vitral-dev/orgs: the factory a project calls in vitral.config.ts.
//
//   import orgs from "@vitral-dev/orgs/component";
//   export default defineProject({ components: [orgs({ hooks: { sendInvitation: "mail:sendInvitation" } })] });
//
// `server.ts` is generated from the repository's scenes/orgs/orgs.ts by build-component.ts (never
// edit it).
import { defineComponent } from "@vitral-dev/cli/config";

export default defineComponent({
  manifest: new URL("./vitral.component.json", import.meta.url),
  entry: new URL("./server.ts", import.meta.url),
  // `hooks` only: any other key is an error.
  optionKeys: ["hooks"],
});
