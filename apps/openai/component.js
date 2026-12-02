// The "./component" entry of @vitral-dev/openai: the factory a project calls in vitral.config.ts.
// (The OpenAI app is packaged and installed through Vitral's components mechanism, which is why
// this entry and vitral.component.json are named that way.)
//
//   import openai from "@vitral-dev/openai/component";
//   export default defineProject({
//     components: [openai({ hooks: { onResult: "ai:onResult" } })],
//   });
//
// `server.ts` is the hand-written entry the CLI bundles; it imports the files in actions/ and lib/.
import { defineComponent } from "@vitral-dev/cli/config";

export default defineComponent({
  manifest: new URL("./vitral.component.json", import.meta.url),
  entry: new URL("./server.ts", import.meta.url),
  // The only installation option is `hooks` (`{ onResult }`). Never put the API key in an option:
  // options are stored in clear. It is read from the OPENAI_API_KEY environment variable.
  optionKeys: ["hooks"],
});
