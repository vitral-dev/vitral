# @vitral-dev/resend: the Resend app

The Resend app sends an email through the [Resend](https://resend.com) API from a job. It declares
the secret it needs (`RESEND_API_KEY`) and exposes one action, `resend:sendEmail`. Your project
schedules the action from one of its mutations, the action calls `POST https://api.resend.com/emails`,
and the outcome comes back to your project through one optional hook, `onResult`.

The app is packaged and installed through Vitral's components mechanism (`vitral.config.ts`,
`vitral.component.json`): see [cli/README.md](../../cli/README.md#components).

The package is **not published** to npm (`private: true`, version `0.0.0`). See
[Using it from this repository](#using-it-from-this-repository).

## What it adds

| | |
|---|---|
| Action | `internalAction("resend:sendEmail")`, in [`actions/send-email.ts`](actions/send-email.ts). No client can call it: your project schedules it with `ctx.scheduler.runAt` |
| Hook | `onResult`, optional, kind `internalMutation`: the function of your project that receives the outcome |
| Env var | `RESEND_API_KEY` (secret, not required) |
| Tables, routes, crons | none |

## Configuration

```ts
// vitral.config.ts
import { defineProject } from "@vitral-dev/cli/config";
import resend from "@vitral-dev/resend/component";

export default defineProject({
  components: [resend({ hooks: { onResult: "mail:onResult" } })],
});
```

`resend()` with no options is valid: the action still sends, and nobody is told the outcome. The
only option is `hooks.onResult` (typed `ResendAppOptions`). Options are stored with the deployment
in clear, so the API key is never an option.

Set the key in the deployment's environment, not in the project:

```bash
# the engine's `vitral` (needs DATABASE_URL and VITRAL_MASTER_KEY); reads stdin, so the key stays
# out of shell history
printf %s "$RESEND_API_KEY" | vitral env set RESEND_API_KEY
# the developer CLI built from cli/ reads stdin only when the value is `-`:
#   printf %s "$RESEND_API_KEY" | vitral env set RESEND_API_KEY -
```

or `VITRAL_ENV_RESEND_API_KEY` in the container's settings (see
[docs/operations/env.md](../../docs/operations/env.md)). The value is read from `process.env` each
time an action runs, so `vitral env set` takes effect without a redeploy.

The variable is declared `secret: true` and **not** `required: true`. A required variable makes the
whole deploy fail while it is unset, which would block `vitral dev`, preview deployments and any
project that installs the Resend app before it has a key. A missing key is reported when an email is
sent instead (`ok: false`, code `api_key_not_set`), and it never blocks the rest of your project. The
sender domain in `from` must be verified in your Resend account.

## Actions

### `resend:sendEmail`

| arg | type | |
|---|---|---|
| `requestId` | `string` | Yours. Comes back unchanged in `onResult` so you can correlate the result |
| `from` | `string` | `"Name <address@your-domain>"` or a bare address |
| `to` | `string` or `string[]` | 1 to 50 recipients |
| `subject` | `string` | not empty |
| `html` | `string`, optional | at least one of `html` and `text` is required |
| `text` | `string`, optional | |
| `cc`, `bcc`, `replyTo` | `string` or `string[]`, optional | `replyTo` is sent as Resend's `reply_to` |
| `headers` | `Record<string, string>`, optional | custom email headers |
| `tags` | `{ name: string, value: string }[]`, optional | Resend tags. `name` and `value` are 1 to 256 ASCII letters, digits, `_` or `-` each |
| `idempotencyKey` | `string`, optional | 1 to 256 printable ASCII characters, with no leading or trailing space (it is sent as a header). Resend keeps a key for 24 hours. See [Retries and idempotency](#retries-and-idempotency) |

An optional argument given as `null` counts as absent, like `undefined`.

The action's return value is discarded by the job runner. What matters is what `onResult` receives:

```ts
{
  requestId: string;
  operation: "sendEmail";                                     // the action's name, without "resend:"
  ok: boolean;
  result?: { id: string };                                    // ok: true. Resend's email id
  error?: { status: number; code?: string; message: string }; // ok: false
}
```

An `error` is never more than that. `status` is the HTTP status Resend answered, or `0` when no
request was made or none was answered. `code` is Resend's error `name` (`validation_error`, …) or
one of this app's own codes (`invalid_request`, `api_key_not_set`, `api_key_not_header_safe`,
`unexpected_response`, `retries_exhausted`). The two key codes always come with `status: 0`: they
are not Resend's own `missing_api_key` and `invalid_api_key`, which arrive with Resend's 401 or 403. `message` is Resend's message, cut at 500 characters. There is no
`type`. The error never holds the request, the headers or the key, and a message that happens to
echo the key is rewritten with `[redacted]`.

### What happens on each outcome

| situation | what the action does |
|---|---|
| email accepted (2xx with an `id`) | `onResult({ ok: true, result: { id } })` |
| arguments break an invariant (no `html` or `text`, 0 or more than 50 recipients in `to`, an empty `from`, `subject` or `requestId`, a bad `idempotencyKey`, a bad tag) | nothing is sent. `onResult` gets `ok: false`, `status: 0`, `code: "invalid_request"` |
| `RESEND_API_KEY` unset, empty, or not usable as a header value | nothing is sent. `ok: false`, `status: 0`, `code: "api_key_not_set"` or `"api_key_not_header_safe"`. No throw, no retry loop |
| a 4xx other than 429 (bad request, bad key, unverified domain, an idempotency conflict: `invalid_idempotent_request` when the body changed, `concurrent_idempotent_requests`…) | no throw: a retry cannot fix it. `ok: false` with Resend's `status`, `code` and `message` |
| 2xx without an email id | `ok: false`, `code: "unexpected_response"` |
| HTTP 429, any 5xx, or no answer (network failure, timeout) | the action **throws**, so the job retries with backoff, except on the last attempt (below) |

### The last attempt

The engine fails a job at its 4th attempt (`JOB_FAIL_AT` is 4 in `src/limits.rs`), so `ctx.attempt`
runs from 0 to 3 and the app's `LAST_ATTEMPT` (`lib/attempts.ts`) is 3. A unit test reads
`src/limits.rs` and fails if `JOB_FAIL_AT` changes.

- Attempts 0 to 2: a transient failure (no answer, 429, 5xx) throws, and the job retries.
- Attempt 3, with `onResult` bound: the action does not throw. It calls the hook with
  `ok: false` and `error: { status, code: "retries_exhausted", message }`, where `status` is the
  last HTTP status Resend answered (`0` when nothing answered) and `message` is the last failure's
  message, scrubbed, and it returns normally. Your project learns the outcome, and no request stays
  pending in your tables.
- Attempt 3, with no hook bound: it throws, and the job ends `failed`, which you see in the console.

If the hook mutation itself throws, the action fails as any action does and the job retries.

## Worked example

A mutation that records a welcome email and schedules it, and the function that receives the
outcome.

```ts
// scenes/mail.ts
defineTable("welcomes", {
  email: v.string(),
  status: v.string(), // queued | sent | failed
  emailId: v.optional(v.string()),
  failure: v.optional(v.string()),
});

mutation("mail:welcome", {
  access: "member",
  args: { tenantId: v.string(), email: v.string() },
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId);
    const id = ctx.newId();
    await ctx.db.insert("welcomes", { id, tenantId: args.tenantId, email: args.email, status: "queued" });
    await ctx.scheduler.runAt(
      ctx.now(),
      "resend:sendEmail",
      {
        requestId: id, // the welcomes document id
        from: "Acme <hello@mail.acme.example>",
        to: args.email,
        subject: "Welcome to Acme",
        html: "<p>Thanks for joining.</p>",
        text: "Thanks for joining.",
        tags: [{ name: "category", value: "welcome" }],
      },
      { idempotencyKey: `welcome:${id}` }, // the job key: one set of stored steps per welcome
    );
    return { id };
  },
});

// The function bound to `onResult`. The hook sends requestId, operation, ok, result and error, and the
// engine checks at load that these validators accept every call.
internalMutation("mail:onResult", {
  args: {
    requestId: v.string(),
    operation: v.string(),
    ok: v.boolean(),
    result: v.optional(v.any()),
    error: v.optional(v.any()),
  },
  handler: async (ctx, args) => {
    const doc = await ctx.db.get("welcomes", args.requestId);
    if (!doc) return null; // deleted meanwhile
    if (args.ok) {
      await ctx.db.patch("welcomes", doc.id, { status: "sent", emailId: (args.result as { id: string }).id });
    } else {
      const error = args.error as { status: number; code?: string; message: string };
      await ctx.db.patch("welcomes", doc.id, { status: "failed", failure: `${error.code ?? error.status}: ${error.message}` });
    }
    return null;
  },
});
```

At load the engine refuses the deploy if `mail:onResult` is missing, is not an `internalMutation`,
or its validators would reject what the Resend app sends (for example `ok: v.string()`).

## Retries and idempotency

Every `ctx.fetch` of a job is a journaled step: the engine stores the response in `effects` and a
retry replays it instead of calling again. For a request, the engine also adds
`Idempotency-Key: <job key>:<step>` when the action sets none, and Resend de-duplicates a repeated
key for 24 hours. A retry after a lost answer therefore cannot send the email twice. The job key is
the `idempotencyKey` you pass to `ctx.scheduler.runAt`. Keep that job key printable ASCII and at most
about 250 characters (the engine does not check it, and the header is built from it plus `:<step>`):
a non-ASCII key cannot be sent as a header, so every attempt fails and the action ends as
`retries_exhausted`, and a longer one is refused by Resend. Scheduling the same key twice replays the
stored steps of the first job instead of calling Resend again, for as long as those steps exist
(see `VITRAL_EFFECTS_RETENTION_DAYS` below).

The action's own `idempotencyKey` argument replaces the engine's header with a key you choose.
Use it only when two different jobs must not send the same email (a user double-clicking, a
webhook delivered twice, with a job key that differs). Resend answers 409 `invalid_idempotent_request`
when the same key comes with a different body, and 409 `concurrent_idempotent_requests` while the
first request with that key is still running. Both are reported as `ok: false`: the engine keeps a
409 step and would replay it, so retrying the job cannot change the answer. The key is stable
across retries of one job.

Read `concurrent_idempotent_requests` as "the email **may have been sent**", not "it failed". It can
happen inside a single job: if attempt 0 times out after 30 s while Resend is still processing the
request, attempt 1 sends the same key and gets this 409. Check the email's status in Resend before
sending it again.

A 429 or 5xx answer is not kept as a finished step when the action then throws, so the retry really
calls Resend again. Backoff between the 4 attempts is 5 s, 10 s, then 20 s (the engine's job retry).
After the last one, see [The last attempt](#the-last-attempt). A 429 for a quota that does not
reset within seconds is retried like any other 429 and ends as `retries_exhausted`.

## What is stored

- `effects` keeps the response of the Resend call: status, headers and body. That is the email `id`
  or Resend's error JSON. It never holds the API key, so the call does not use `sensitive: true`
  (which would also hide the `id` from a retry). The request (recipients, content, the
  `Authorization` header) is not stored in `effects`.
- The **job** keeps the action's arguments, which are the email itself: addresses, subject, html and
  text. They stay in the `jobs` table until `VITRAL_JOB_RETENTION_DAYS`
  removes the finished job. Do not put things in an email that you would not keep in your database.
- `VITRAL_EFFECTS_RETENTION_DAYS` removes old steps ([docs/operations/effects.md](../../docs/operations/effects.md)).
  After that, a new job that reuses an old job key sends again. `VITRAL_EFFECTS_REDACT_SECRETS` has
  nothing to remove from a Resend answer.
- The `onResult` call is a second step, and your function's own writes are in your tables.

The app never logs: no `console` call, so neither the key nor the request headers reach the
function logs.

## Limits

- `to`: 1 to 50 recipients. The action checks it before sending.
- One `ctx.fetch` of 30 s at most, a response of 1 MiB at most, a job action of 120 s at most, 4
  attempts per job.
- The outbound call passes the engine's network guard and goes to `https://api.resend.com/emails`
  only. There is no base URL option on purpose.
- Resend's own limits (rate limit, daily quota, message size) apply. A rate limit is a 429 and is retried
  a bounded number of times; after that the failure is reported as above.

## What it does not do

- No batch send, no attachments, no `scheduled_at`, no templates.
- No domains, audiences or contacts API, and no inbound email or delivery webhooks: `ok: true` means
  Resend accepted the email, not that it was delivered.
- No way to call the action from a client: it is an `internalAction`, so `POST /api/action` answers
  404 for it, and there is no `useAction`. Only your own mutations and crons schedule it.
- No secret in options, no other host, no logging of requests.

## Layout

```
apps/resend/
  server.ts              the entry the CLI bundles; it only imports the action files
  actions/send-email.ts  resend:sendEmail
  lib/                   shared code: api.ts (the HTTP call), errors.ts, report.ts (onResult),
                         attempts.ts (LAST_ATTEMPT), types.ts
  vitral.component.json  the manifest (name, the RESEND_API_KEY secret, the onResult hook)
  component.js           the factory `resend()`
  component.d.ts         its types (ResendAppOptions)
```

One file per action, named after it in kebab case (`sendEmail` is `send-email.ts`). The relative
imports are bundled by the CLI; the files are committed source, with no build step.

## Using it from this repository

The package is not published to npm; the CLI that reads it is. To use it today:

1. Install the developer CLI in your project with `npm i -D @vitral-dev/cli` (the scoped name: the
   unscoped `vitral` on npm is a different, third-party package) and use it as your project's
   `vitral` command (see [cli/README.md](../../cli/README.md)). `@vitral-dev/cli` is a peer
   dependency of this package: your project resolves `@vitral-dev/cli/config` from it.
2. Put this directory in your project's `node_modules/@vitral-dev/resend`: a symlink to
   `apps/resend`, a workspace link, or a copy of the files listed in `package.json` `files`
   (including `actions/` and `lib/`). The CLI imports `@vitral-dev/resend/component` by package name
   and finds the manifest and `server.ts` from the descriptor's own location (see
   [cli/README.md](../../cli/README.md#components)).
3. Add the config above and run `vitral deploy` against an engine in push mode
   (`VITRAL_SCENES_SOURCE=push`, see [docs/operations/admin.md](../../docs/operations/admin.md#components)).

Tests:

```bash
(cd cli && bun install --frozen-lockfile)
cd apps/resend
bun test test/resend.test.ts                          # unit tests: no engine, no network
../../cli/node_modules/.bin/tsc -p tsconfig.json         # the public types
../../cli/node_modules/.bin/tsc -p tsconfig.server.json  # server.ts, actions/, lib/ against the scene globals
bun test                                              # also the engine test (Postgres + target/debug/vitral)
```

## License

MIT (see `LICENSE` in this directory). The engine and most of this repository are AGPL-3.0-only; see
the root [NOTICE](../../NOTICE).
