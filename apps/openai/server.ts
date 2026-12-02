// @vitral-dev/openai: the OpenAI app's server entry, the file the CLI bundles into its unit (the
// app is packaged and installed through Vitral's components mechanism). It only imports the files
// that declare the actions; the CLI bundler follows these relative imports.
//
//   actions/create-chat-completion.ts   openai:createChatCompletion
//   actions/create-embedding.ts         openai:createEmbedding
//   lib/                                what the actions share: HTTP, errors, reporting, base64
//
// The app schedules an action from one of its mutations
// (`ctx.scheduler.runAt(ctx.now(), "openai:createEmbedding", { requestId, input }, { idempotencyKey })`)
// and, if it bound the optional hook `onResult` (`openai({ hooks: { onResult: "ai:onResult" } })`),
// receives the outcome in that internalMutation: `{ requestId, operation, ok, result?, error? }`.
//
// Error policy (lib/report.ts, lib/http.ts):
//   - the key is not set, the arguments are wrong, OpenAI answers a 4xx (429 for lack of quota
//     included): nothing a retry can fix, so the action reports `ok: false` and returns;
//   - the network fails, or OpenAI answers a 429 (rate limit) or a 5xx: the action throws, the job
//     retries, and the journal of the engine (docs/operations/effects.md) replays what finished.
//     On the job's last attempt, with the hook bound, it reports `retries_exhausted` instead.
//
// The API key is read from `process.env.OPENAI_API_KEY` at call time. It goes in one request
// header and nowhere else: not in a result, an error, a thrown message or a log line.
//
// Types come from scenes/vitral.d.ts and cli/src/component-globals.d.ts (tsconfig.server.json).
import "./actions/create-chat-completion";
import "./actions/create-embedding";
