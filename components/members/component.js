// The "./component" entry of @vitral-dev/members: the factory a project calls in vitral.config.ts.
//
//   import members from "@vitral-dev/members/component";
//   export default defineProject({ components: [members()] });
//
// `server.ts` is generated from the repository's scenes/members.ts by build.ts (never edit it).
import { defineComponent } from "@vitral-dev/cli/config";

export default defineComponent({
  manifest: new URL("./vitral.component.json", import.meta.url),
  entry: new URL("./server.ts", import.meta.url),
  // No installation options: `members({ … })` with any key is an error.
  optionKeys: [],
});
