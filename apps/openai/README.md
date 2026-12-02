# @vitral-dev/openai

The OpenAI app for Vitral: **chat completions** and **embeddings** as two actions your app schedules
from a mutation, and one optional hook that hands the outcome back to a function of your app. MIT
licensed. The app is packaged and installed through Vitral's components mechanism (`vitral.config.ts`,
`vitral.component.json`; see [cli/README.md](../../cli/README.md#components)).

**Not published to npm** (`private`, `0.0.0`): see [Using it today](#using-it-today).

| action | calls | for |
|---|---|---|
| `openai:createChatCompletion` | `POST /v1/chat/completions` | one reply from a chat model |
| `openai:createEmbedding` | `POST /v1/embeddings` | vectors for Vitral's vector search |

That is all of it: no streaming, no Responses API, no images, audio or files, no function calling.

The source is one file per action in `actions/` (`create-chat-completion.ts`, `create-embedding.ts`),
the code they share in `lib/`, and `server.ts`, the entry the CLI bundles, which only imports the
action files.

## Using it today

The app is not on npm. `@vitral-dev/cli`, which it needs, is: install it from npm. Use the app from
a clone of this repository, in two steps:

1. Install the CLI in your project with `npm i -D @vitral-dev/cli` (the scoped name: the unscoped
   `vitral` on npm is a different, third-party package). The app's `component.js` imports
   `@vitral-dev/cli/config`, and Node resolves that from where the file really is.
2. **Copy** the files the package ships (`component.js`, `component.d.ts`, `vitral.component.json`,
   `server.ts`, `actions/`, `lib/`, `LICENSE`, `README.md`, plus `package.json`) into
   `<your project>/node_modules/@vitral-dev/openai/`. That is what an install would put there.

A symlink to `apps/openai/` is not enough: it loads `component.js` from the clone, and the deploy
fails with "Cannot find package '@vitral-dev/cli'" unless some folder above the clone has it in
`node_modules`. The CLI then finds the app by its package name from the project root; see
[cli/README.md](../../cli/README.md#components) for how the config is loaded.

The engine must run in push mode (`VITRAL_SCENES_SOURCE=push`): `vitral deploy` and `vitral dev`
send the app as its own unit, `openai`, next to your own code.

## Configure

```ts
// vitral.config.ts
import { defineProject } from "@vitral-dev/cli/config";
import openai from "@vitral-dev/openai/component";

export default defineProject({
  components: [openai({ hooks: { onResult: "ai:onResult" } })],
});
```

`hooks.onResult` is the only option. It names an `internalMutation` of your app (next section);
leave it out and the actions still run, only without telling you the outcome.

The API key is **not an option**: options are stored in clear, listed by the admin API and inlined
in the bundle. Give it to the engine as an environment variable:

```sh
printf %s "$OPENAI_KEY" | vitral env set OPENAI_API_KEY   # stored encrypted, applied without a restart
# or, in the container: VITRAL_ENV_OPENAI_API_KEY=...
```

(see [docs/operations/env.md](../../docs/operations/env.md): `vitral env set` needs `DATABASE_URL`
and `VITRAL_MASTER_KEY`). The manifest declares `OPENAI_API_KEY` with `secret: true` and **not**
`required: true`. A required variable makes the whole deploy fail while it is unset, which would
block the first deploy of an app that sets its secrets after the engine is up; instead, a call
made without a key reports `missing_api_key` through the hook (no retry loop). The key is read when
an action runs, never when the bundle loads, so changing it takes effect on the next call.

## How a call goes

1. A mutation of your app schedules the action: `ctx.scheduler.runAt(ctx.now(),
   "openai:createEmbedding", { requestId, input }, { idempotencyKey })`. Actions run as jobs only:
   a client cannot call them.
2. The action makes one `ctx.fetch` to `https://api.openai.com` (the host is fixed: there is no base
   URL option).
3. It calls your hook with the outcome, once, with `ctx.runMutation`. The action returns nothing
   (an action's return value is discarded).

Every call takes a `requestId: v.string()` that you choose (a document id works well). The hook
gets it back, so you know which request an answer belongs to.

### The `onResult` hook

Your function is called with `{ requestId, operation, ok, result?, error? }`:

| field | |
|---|---|
| `requestId` | the one you passed |
| `operation` | the action: `"openai:createChatCompletion"` or `"openai:createEmbedding"` |
| `ok` | `true` with `result`, `false` with `error` (never both) |
| `result` | the action's result (below) |
| `error` | `{ status, type?, code?, message }` |

The manifest declares the hook's argument types (`requestId`, `operation`: `string`, `ok`:
`boolean`, `result`, `error`: `any?`), and the engine checks your function's validators against
them when you deploy: a function that does not accept every call (a missing field, `ok: v.string()`,
a required `result`) is refused with `component_load_error` and nothing changes. It must be an
`internalMutation` of your app: not a public mutation, not an action, not in the `openai:`
namespace. Declare it like this:

```ts
internalMutation("ai:onResult", {
  args: {
    requestId: v.string(),
    operation: v.string(),
    ok: v.boolean(),
    result: v.optional(v.any()),
    error: v.optional(v.any()),
  },
  handler: async (ctx, args) => { /* ... */ },
});
```

**`error`** is `{ status, type?, code?, message }`:

- `status`: the HTTP status OpenAI answered, or `0` when no request was made (`invalid_args`,
  `missing_api_key`) or none was answered (`retries_exhausted` after a network failure), or `200`
  for an answer that is not what the API documents (`unexpected_response`).
- `type`, `code`: OpenAI's `error.type` and `error.code` when it sent them (`invalid_request_error`,
  `model_not_found`, `context_length_exceeded`, `insufficient_quota`, ...). Ours are `invalid_args`,
  `missing_api_key`, `unexpected_response` and `retries_exhausted`.
- `message`: OpenAI's `error.message`, cut to 500 characters. The request headers are never part of
  it, and **the key never is**: it is removed from any text, anything shaped like an OpenAI key is
  removed too (OpenAI quotes a masked copy of the key in its 401), and a 401 gets a fixed message
  instead of OpenAI's. OpenAI's `param` field is dropped.

### What is retried and what is reported

| outcome | the action | the hook |
|---|---|---|
| 2xx | returns | `ok: true` |
| 4xx other than 429 (400 bad request, 401 key, 403, 404 model, 422...) | returns | `ok: false` |
| 429 with `insufficient_quota` | returns | `ok: false` (a billing state, a retry cannot fix it) |
| 429 any other (rate limit) | **throws** (see the last attempt below) | not called |
| 5xx | **throws** (same) | not called |
| network failure, a call over the engine's 30 s limit | **throws** (same) | not called |
| the key is not set, the arguments are invalid (checked before any request) | returns | `ok: false` |
| a 2xx whose body is not what the API documents | returns | `ok: false`, `unexpected_response` |
| your hook throws | **throws** | (it is your function failing) |

A thrown action is a failed attempt: the job is retried with a backoff (5 s, then longer), up to 4
attempts in all. The thrown message is `openai:<action>: HTTP <status> (<code>): <message>` or
`openai:<action>: request failed: <reason>`, without headers or key.

**The last attempt.** The engine leaves a job `failed` at its 4th failure (`JOB_FAIL_AT` in
`src/limits.rs`), so `ctx.attempt` is 3 on the last try. On that attempt, if the failure is one a
retry could have fixed (network, rate limit, 5xx) and your hook is bound, the action does not
throw: it calls `onResult` with `ok: false` and `error: { status, code: "retries_exhausted",
message }`, where `status` is the last HTTP status (`0` for a network error) and `message` starts
with `gave up after 4 attempts:`. So your app normally learns the outcome instead of keeping a
request "pending" for ever. (Not always: if the engine itself dies during that last attempt, it
marks the job `failed` when it recovers it, without calling your hook.) **Without a bound hook** the action keeps throwing on the last attempt, the job
ends `failed` and shows in the console (and in the engine's `job_failed` alert,
[docs/operations/alerts.md](../../docs/operations/alerts.md)). The number 3 is
`LAST_ATTEMPT` in `lib/last-attempt.ts`; a unit test reads `src/limits.rs` and fails if
`JOB_FAIL_AT` stops being 4.

## Retries, idempotency and cost

- OpenAI **does not** de-duplicate by `Idempotency-Key`. The engine adds `Idempotency-Key:
  <jobKey>:<n>` to the call anyway (the app sets no such header itself); OpenAI ignores it.
- What protects you from paying twice is the engine's journal: every `ctx.fetch` and
  `ctx.runMutation` of a job is a stored step, and a retry **replays a finished step** instead of
  calling again. So when the OpenAI call succeeded and your `onResult` then failed, the retry
  replays the stored OpenAI response and only runs your hook again. A 429 or 5xx is stored too, and
  forgotten when the job fails, so that the retry really calls OpenAI again.
- A call **interrupted in flight** (the engine stopped, or the connection dropped, after OpenAI
  started working and before the answer was stored) has no stored step: the retry sends it again,
  and OpenAI may bill both.
- Schedule with `{ idempotencyKey: requestId }`: job keys are not unique, so scheduling the same
  request twice runs the second job too, but it **replays the first one's stored steps**, the
  OpenAI call and the hook call included (the hook is not run again). That holds while the steps
  exist: after `VITRAL_EFFECTS_RETENTION_DAYS` purged them, or if both jobs run at the same time
  (nothing stored yet), the second one calls OpenAI and your hook again. So keep `onResult`
  idempotent anyway: the example below only acts on a request that is still `pending`.

## `openai:createChatCompletion`

```ts
await ctx.scheduler.runAt(ctx.now(), "openai:createChatCompletion", {
  requestId,
  model: "gpt-5-mini",
  messages: [
    { role: "system", content: "Answer in one sentence." },
    { role: "user", content: question },
  ],
  maxCompletionTokens: 300,
}, { idempotencyKey: requestId });
```

| arg | |
|---|---|
| `requestId` | `string`, non-empty |
| `model` | `string`: any chat model your key can use |
| `messages` | one or more `{ role: "system" \| "user" \| "assistant" \| "developer", content: string }` |
| `temperature` | optional number, 0 to 2 (some models accept only their default; OpenAI says so with a 400) |
| `maxCompletionTokens` | optional integer, at least 1 (sent as `max_completion_tokens`) |
| `responseFormat` | optional `"text"` or `"json_object"` (OpenAI wants the word "JSON" in the messages for the latter) |

`result`:

```ts
{
  content: string,        // choices[0].message.content ("" when the model refused or sent none)
  finishReason: string,   // "stop", "length" (cut at maxCompletionTokens), "content_filter", ...
  model: string,          // the model that answered, e.g. "gpt-5-mini-2025-..."
  usage: { promptTokens: number, completionTokens: number, totalTokens: number },
  refusal?: string,       // present when the model declined
}
```

A `finishReason` of `"length"` is a result, not an error: the reply is cut. An answer that takes
more than 30 seconds fails the engine's `fetch` and is retried like a network failure (and
fails the same way again): ask for few tokens, and think twice before a slow reasoning model.

## `openai:createEmbedding`

| arg | |
|---|---|
| `requestId` | `string`, non-empty |
| `model` | optional `string`, default `text-embedding-3-small` |
| `input` | `string[]`, **1 to 64** non-empty texts per call |
| `dimensions` | optional integer, 1 to 3072: shortens the vectors (the `text-embedding-3` models; others get OpenAI's 400) |

`result`:

```ts
{
  model: string,
  embeddings: number[][],   // embeddings[i] is the vector of input[i], always in input order
  usage: { promptTokens: number, totalTokens: number },
}
```

### Size: why 64 texts, and why base64

The engine caps a `fetch` response at **1 MiB** and a 2xx over the cap fails the call (the action
reports it as `unexpected_response` with `status` 200, and does not retry). A vector is a long list of numbers, so the cap is on how many numbers
a call may return: **`inputs x width <= 98 304`** (64 texts of 1536). `width` is `dimensions`, or
the model's own: 1536 for `text-embedding-3-small` and `text-embedding-ada-002`, 3072 for
`text-embedding-3-large`, and 3072 for a model the app does not know. So 64 texts with the
default model, 32 with `text-embedding-3-large`, 64 with `dimensions: 1536`. Anything over is
reported as `invalid_args` before any request, with a message telling you to split the batch.

To fit that many numbers the action asks OpenAI for `encoding_format: "base64"` and decodes the
float32 values itself (scenes have no `atob` or `Buffer`; `DataView` is enough; `lib/base64.ts`).
Base64 is 5.33 bytes per number, a JSON float 10 to 20: the same 98 304 numbers are about 525 KB as
base64, half the cap, and would not fit as floats. Each decoded number is printed with 9
significant digits, which is exactly enough to be the same float32 (`Math.fround` gives back the
value OpenAI sent), and makes the arguments of your hook and the documents you store about 13
bytes per number (`-0.0123456789,`) instead of 20 or more. A largest batch still sends about 1.3 MB
of arguments to your hook. The vectors you get are therefore float32 values as plain numbers,
ready for a `vectorIndex`.

### Feeding vector search

`vectorIndex(table, field, dimension)` takes 1 to 2000 dimensions, the field is a `number[]`, and
every `vectorIndex` of a deployment shares one dimension (see "Choosing an embedding model" in
[docs/architecture.md](../../docs/architecture.md)). Declare the dimension of the model you call:
1536 for `text-embedding-3-small`. `text-embedding-3-large` answers 3072, which the engine cannot
index: pass `dimensions: 1536` (or less) to shorten it. Changing model or dimension later means
re-embedding everything.

## Worked example

An app that stores texts with their embeddings and searches them. `addChunks` schedules the
embedding, `ai:onResult` (bound in the config above) inserts one `chunks` row per text into a
table with a `vectorIndex`, `startSearch` embeds a question, and the subscribed query
`searchResults` runs `vectorSearch` as soon as the question's vector exists. The file is
type-checked against `scenes/vitral.d.ts` (`tsconfig.server.json`), and a test keeps this listing equal
to `test/example.app.ts`.

```ts
// The app of the README's worked example (the README quotes this file; a test keeps them equal):
// embed texts with openai:createEmbedding, store each vector in a table with a vectorIndex, and search
// it with the embedding of a question. It binds the OpenAI app's hook:
//
//   openai({ hooks: { onResult: "ai:onResult" } })
//
// The width of the vectors the index expects. text-embedding-3-small returns 1536 numbers when the
// call does not pass `dimensions`; pass `dimensions: 512` there and declare 512 here to shrink both.
const DIMENSION = 1536;

vectorIndex("chunks", "embedding", DIMENSION);

// One row per call to openai:createEmbedding: the texts to embed, then the outcome. Its id is the call's
// `requestId`, the key the hook uses to find its way back.
function startEmbedding(ctx: MutationCtx, tenantId: string, purpose: "index" | "search", texts: string[]): Promise<{ requestId: string }> {
  return (async () => {
    const requestId = ctx.newId();
    await ctx.db.insert("embed_requests", { id: requestId, tenantId, purpose, texts, status: "pending" });
    // The job's idempotency key is the requestId: a second job for the same request still runs, but
    // it replays the first one's stored steps (the OpenAI call and the hook call) while they exist.
    await ctx.scheduler.runAt(ctx.now(), "openai:createEmbedding", { requestId, input: texts }, { idempotencyKey: requestId });
    return { requestId };
  })();
}

// Index up to 64 texts (the most one call takes with this model). Each becomes a `chunks` row,
// searchable, once OpenAI has answered.
mutation("addChunks", {
  args: { tenantId: v.string(), texts: v.array(v.string()) },
  access: "member",
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId);
    if (args.texts.length < 1 || args.texts.length > 64) throw new Error("send between 1 and 64 texts");
    return startEmbedding(ctx, args.tenantId, "index", args.texts);
  },
});

// Embed a question. The client then subscribes to `searchResults` with the returned requestId.
mutation("startSearch", {
  args: { tenantId: v.string(), question: v.string() },
  access: "member",
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId);
    return startEmbedding(ctx, args.tenantId, "search", [args.question]);
  },
});

// The hook, bound with `hooks: { onResult: "ai:onResult" }`. Its arguments are exactly what the
// manifest says the app sends; the engine refuses the deploy if these validators do not
// accept them.
internalMutation("ai:onResult", {
  args: {
    requestId: v.string(),
    operation: v.string(),
    ok: v.boolean(),
    result: v.optional(v.any()),
    error: v.optional(v.any()),
  },
  handler: async (ctx, args) => {
    const request = await ctx.db.get("embed_requests", args.requestId);
    // Not a request of this app, or already handled (the action ran this mutation before): nothing to do.
    if (request === null || request.status !== "pending") return null;

    if (!args.ok) {
      // { status, type?, code?, message }: a 4xx that no retry fixes, a missing key, bad arguments.
      await ctx.db.patch("embed_requests", request.id, { status: "failed", error: args.error });
      return null;
    }
    const embeddings = args.result.embeddings as number[][];
    if (embeddings.some((vector) => vector.length !== DIMENSION)) {
      const error = { message: `expected vectors of ${DIMENSION} numbers` };
      await ctx.db.patch("embed_requests", request.id, { status: "failed", error });
      return null;
    }

    if (request.purpose === "search") {
      await ctx.db.patch("embed_requests", request.id, { status: "done", vector: embeddings[0] });
      return null;
    }
    // embeddings[i] is the vector of texts[i].
    const texts = request.texts as string[];
    for (let i = 0; i < texts.length; i++) {
      await ctx.db.insert("chunks", {
        id: ctx.newId(),
        tenantId: request.tenantId,
        requestId: request.id,
        text: texts[i],
        embedding: embeddings[i],
      });
    }
    await ctx.db.patch("embed_requests", request.id, { status: "done" });
    return null;
  },
});

// The five chunks closest to the question, once its embedding has arrived. Reactive: the client
// subscribes with the requestId that `startSearch` returned.
query("searchResults", {
  args: { tenantId: v.string(), requestId: v.string() },
  access: "member",
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId);
    const request = await ctx.db.get("embed_requests", args.requestId, { tenantId: args.tenantId });
    // Not found, or the id of an `addChunks` request: there is no question vector to search with.
    if (request === null || request.purpose !== "search") return null;
    if (request.status !== "done") return { status: request.status, error: request.error ?? null, hits: [] };
    const hits = await ctx.db.vectorSearch("chunks", {
      tenantId: args.tenantId,
      field: "embedding",
      vector: request.vector as number[],
      limit: 5,
    });
    return {
      status: "done",
      error: null,
      hits: hits.map((hit) => ({ id: hit.document.id, text: hit.document.text, distance: hit.distance })),
    };
  },
});
```

For a chat completion, schedule `openai:createChatCompletion` the same way and, if the app uses
both actions, branch on `args.operation` in the hook: it is one function for every result.

## What is stored

- **`effects`**: every `ctx.fetch` response of a job is stored in full (body and headers) until the
  job's steps are purged, because a retry replays it. Here that is **the model's reply**
  (`content`) and **the embeddings** (up to about 525 KB per embeddings call) in the `effects`
  table, in clear; your request (the prompt, the texts) is not stored there, but it is in the job's
  arguments. The key is not in a successful response; a 401 body, which is stored too, quotes OpenAI's
  masked copy of it (a prefix and the last 4 characters). The calls are **not** made `sensitive: true`: the
  retry after a failed hook needs the stored reply, and a `sensitive` step would give it back
  empty.
- `VITRAL_EFFECTS_RETENTION_DAYS=N` deletes the steps of finished jobs after N days (off by
  default, so they stay forever). Pick N above the longest time a `requestId` can come back.
- `VITRAL_EFFECTS_REDACT_SECRETS=1` stores a copy of each response with fields named like
  `access_token`, `api_key`, `password`... replaced by `[redacted]`. OpenAI's chat and embeddings
  responses have no such field, so it normally changes nothing here.
- The hook's `ctx.runMutation` is a stored step too; what is stored is its return value (keep it
  small: the example returns `null`).
- Function logs: one line per failed action (`openai:createEmbedding <requestId>: failed (status
  400, model_not_found)`), never a header, the key or OpenAI's text.

See [docs/operations/effects.md](../../docs/operations/effects.md).

## Limits

- `fetch` takes at most 30 s and a response at most 1 MiB (the embeddings budget above); a job
  action at most 120 s; 4 attempts per job.
- The actions have no `tenantId` argument, so their `fetch` (and your hook's `runMutation`) count
  against the shared `(no tenant)` bucket of the per-tenant limits (`fetchPerSec` 20/s with a
  burst of 40, `mutationsPerSec` 50/s: a step waits up to 10 s for a token and then fails the
  attempt). See [docs/operations/limits.md](../../docs/operations/limits.md). OpenAI's own rate
  limits come back as 429 and are retried.
- A document is limited to 1 MiB: one 1536-number vector is about 20 KB as stored, one of 3072 about 40 KB.

## What it does not do

- Streaming, the Responses API, images, audio, files, function or tool calling, structured outputs
  with a JSON schema (only `"json_object"`), moderation, fine-tuning.
- A base URL or an organization/project header: the host is `https://api.openai.com`, fixed.
- Call it from a client: actions are not callable from outside, only from jobs.
- Wait for the answer in the mutation that scheduled it: the answer arrives later, through the hook.
- Store or search the vectors: that is your table and your `vectorIndex`.
- Count tokens or spend, or keep you under OpenAI's rate limits.

## Development (in this repository)

```sh
(cd cli && bun install --frozen-lockfile)        # the tests use the CLI's sources
cd apps/openai
bun test test/openai.test.ts                     # no engine, no network, no key
bun test                                         # plus the engine test (Postgres, target/debug/vitral)
bunx -p typescript@5.9.3 tsc -p tsconfig.json         # component.d.ts, types.check.ts
bunx -p typescript@5.9.3 tsc -p tsconfig.server.json  # server.ts, actions/, lib/ and the worked example, against scenes/vitral.d.ts
```
