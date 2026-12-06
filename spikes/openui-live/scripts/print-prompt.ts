// Prints the system prompt the proxy sends to the model. `npm run prompt` runs it; to refresh the
// committed prompt.snapshot.txt after a change to the catalog or the library: `npm run prompt:snapshot`.
import { buildSystemPrompt } from "../src/prompt.ts";

process.stdout.write(`${buildSystemPrompt()}\n`);
