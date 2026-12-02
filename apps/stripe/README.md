# @vitral-dev/stripe

The Stripe **app** for Vitral. It needs one secret, `STRIPE_SECRET_KEY` (and optionally
`STRIPE_WEBHOOK_SECRET`), and exposes three **actions**: two call Stripe's REST API (create a
customer, create a Checkout Session) and one checks the signature of a webhook. MIT licensed. The app is not
published to npm (`private`, `0.0.0`): see
[Using it from this repository](#using-it-from-this-repository).

The app is packaged and installed through Vitral's components mechanism (`vitral.config.ts` and
`vitral.component.json`, see [cli/README.md](../../cli/README.md#components)).

**Use test-mode keys (`sk_test_…`, `whsec_…` from the test-mode dashboard) while you develop.** The
app calls `https://api.stripe.com` and nothing else; there is no option to point it elsewhere.

## Actions

| action | engine function kind | what it does |
|---|---|---|
| `stripe:createCustomer` | `internalAction` | `POST /v1/customers`; result `{ id, email }` |
| `stripe:createCheckoutSession` | `internalAction` | `POST /v1/checkout/sessions`; result `{ id, url, mode }` |
| `stripe:verifyWebhook` | `internalMutation` | checks a `Stripe-Signature` header against the raw body; writes nothing |

An action is not callable from a client: your own `mutation` schedules it with
`ctx.scheduler.runAt(ctx.now(), "stripe:createCustomer", args, { idempotencyKey })` (the engine runs
it as a job), and the Stripe app tells your project how it ended through **one optional hook**,
`onResult`. `verifyWebhook` is called by your own `httpAction` with `ctx.runMutation`. Each action
lives in its own file under `actions/`.

It does **not**: manage refunds, subscriptions (beyond creating a Checkout Session in
`subscription` mode), Connect, invoices or payment methods; serve a webhook route (the route lives
in your project); store anything of its own (it declares no table, route or cron); or give a client
a way to call Stripe.

## Configuration

```ts
// vitral.config.ts
import { defineProject } from "@vitral-dev/cli/config";
import stripe from "@vitral-dev/stripe/component";

export default defineProject({
  components: [stripe({ hooks: { onResult: "billing:onStripeResult" } })],
});
```

`vitral deploy` / `vitral dev` send it as its own unit, `stripe`, next to your own scenes. It
needs an engine in push mode (`VITRAL_SCENES_SOURCE=push`).

The only option is `hooks.onResult`, the name of an **`internalMutation` of your project**. Without it
the actions still run and report nothing. Options are stored in clear: never put a key in them.

The namespace `stripe` belongs to the Stripe app: your own scenes cannot declare a function, table or
route in it (including routes under `/http/stripe/`; use another path for your webhook, such as
`/billing/stripe-webhook`).

### Environment variables

| variable | used by | required |
|---|---|---|
| `STRIPE_SECRET_KEY` | the two actions | no |
| `STRIPE_WEBHOOK_SECRET` | `verifyWebhook` | no |

Both are secrets. Set them on the engine, not in the options:

```sh
# the engine's `vitral`: needs DATABASE_URL and VITRAL_MASTER_KEY
printf %s "$STRIPE_SECRET_KEY" | vitral env set STRIPE_SECRET_KEY
printf %s "$STRIPE_WEBHOOK_SECRET" | vitral env set STRIPE_WEBHOOK_SECRET
# or VITRAL_ENV_STRIPE_SECRET_KEY / VITRAL_ENV_STRIPE_WEBHOOK_SECRET in the container
```

(see [docs/operations/env.md](../../docs/operations/env.md)). The code reads each one from
`process.env` when a function runs, so changing it needs no redeploy.

**Why they are not `required`.** A `required` variable makes a deploy fail while it is unset, and
if it is unset later, the next start boots with no functions at all, your project's included. For a
payment key that is too sharp: a preview environment or a fresh checkout would not deploy.
Instead, an action that finds no key reports `ok: false` with code `missing_api_key` to your hook
(no request is made, nothing retries), and `verifyWebhook` answers `missing_secret`. With no hook
bound, the failure is written to the function logs instead (`stripe:<action>: missing_api_key: …`,
never the key), so it is not silent.
`GET /admin/components` shows `set: true | false` for each variable, so a missing one is easy to
spot.

## The `onResult` hook

Declare it in your project as an `internalMutation`. The engine checks the binding when it loads the
deploy: the function must exist, be an `internalMutation`, and accept these arguments (a wrongly
typed one is refused with `component_load_error`, and nothing changes):

```ts
internalMutation("billing:onStripeResult", {
  args: {
    requestId: v.string(),             // the one you passed to the action
    operation: v.string(),             // "createCustomer" | "createCheckoutSession"
    ok: v.boolean(),
    result: v.optional(v.any()),       // when ok
    error: v.optional(v.any()),        // when not ok
  },
  handler: async (ctx, args) => { /* … */ },
});
```

- `ok: true`: `result` is the action's result and `error` is absent.
- `ok: false`: `error` is `{ status, type?, code?, message, param? }` and `result` is absent.
  - From Stripe (a 4xx): `status` is the HTTP status, and `type`, `code`, `message` and `param`
    are the fields of Stripe's `error` object. A body that is not a Stripe error gives
    `{ status, message: "Stripe answered HTTP <status>" }`.
  - `code: "unexpected_response"` (type `"vitral_app"`): Stripe answered 2xx with something that is
    not an object with an `id`; `status` is that HTTP status. It is reported at once, not retried.
  - `code: "not_retryable"` (type `"vitral_app"`): Stripe answered 429 or 5xx with
    `Stripe-Should-Retry: false`; `status` is that status. See
    [After `retries_exhausted` or `not_retryable`](#after-retries_exhausted-or-not_retryable).
  - `code: "retries_exhausted"` (type `"vitral_app"`): every attempt failed with a transient error
    (network, 429, 5xx); `status` is the last HTTP status, `0` for a network error. See
    [Retries and idempotency](#retries-and-idempotency).
  - From the Stripe app itself, with **`status: 0`** (no request was made): `type` is
    `"vitral_app"` and `code` is `invalid_args` (a bad argument, see below) or
    `missing_api_key`.
  - It never holds a request header or the key. Stripe's own message is scrubbed of anything that
    looks like a secret key before it is passed on (Stripe echoes a masked key in its 401 answers).

If your hook throws, the action throws and the job retries (the Stripe call is replayed from its
saved step, not made again).

## Actions reference

An optional argument that is `null` counts as not given, exactly like an absent one (the engine
lets `v.optional` fields be `null`), so it is never sent to Stripe.

Every action takes `requestId: v.string()`: a value of your choosing (an id of your own
document works well) that comes back unchanged in the hook, so you can tell which request ended.

### `stripe:createCustomer`

| arg | type | Stripe field |
|---|---|---|
| `requestId` | `string` | (not sent) |
| `email`, `name`, `description` | `string?` | `email`, `name`, `description` |
| `metadata` | `Record<string, string>?` | `metadata[<key>]` |

`POST /v1/customers`. Result: `{ id, email }` (`email` is `null` if the customer has none). An
empty string for `email`, `name` or `description`, or a metadata key that is empty or contains `[`
or `]` (Stripe's nesting syntax), is `invalid_args`.
With no field at all it still creates an empty customer, as Stripe does.

### `stripe:createCheckoutSession`

| arg | type | Stripe field |
|---|---|---|
| `requestId` | `string` | (not sent) |
| `mode` | `"payment" \| "subscription" \| "setup"` | `mode` |
| `successUrl` | `string` | `success_url` |
| `cancelUrl` | `string?` | `cancel_url` |
| `lineItems` | `{ price: string, quantity: number }[]?` | `line_items[<i>][price]`, `line_items[<i>][quantity]` |
| `customer` | `string?` | `customer` |
| `customerEmail` | `string?` | `customer_email` |
| `clientReferenceId` | `string?` | `client_reference_id` |
| `currency` | `string?` | `currency` (required when `mode` is `"setup"`) |
| `metadata` | `Record<string, string>?` | `metadata[<key>]` |

`POST /v1/checkout/sessions`. Result: `{ id, url, mode }` (`url` is `null` when Stripe returns
none). Checked before any request, each failure being `invalid_args`:

- `lineItems` is required (and not empty) unless `mode` is `"setup"`, and not allowed when it is
  (a setup session collects a payment method; Stripe takes no line items there);
- `currency` is required when `mode` is `"setup"` (Stripe requires it there unless
  `allowed_payment_method_types` is set, which this action does not expose; give a lowercase ISO
  code such as `"usd"`). In the other modes leave it out: the price decides the currency;
- `customer` and `customerEmail` cannot both be set;
- every `price` is not empty and every `quantity` is a whole number of at least 1;
- `successUrl` and the other optional strings are not empty when given.

Everything else (an unknown price, a URL Stripe does not accept, a mode that does not fit the price)
is Stripe's to judge: it answers 400 and you get it as `ok: false`.

### `stripe:verifyWebhook`

Call it from your own `httpAction` (scene code cannot import from another app, so this is a
function you call by name). Arguments: `payload` (the **exact** request body), `signature` (the
`Stripe-Signature` header) and `toleranceSecs` (default 300). It returns, never throws on bad input:

```ts
{ ok: true, event }                          // event: the parsed JSON object
{ ok: false, error: { code, message } }
```

| `error.code` | meaning | suggested status |
|---|---|---|
| `missing_secret` | `STRIPE_WEBHOOK_SECRET` is unset or empty: a server problem | 500 |
| `bad_header` | no `t=` timestamp or no `v1=` signature | 400 |
| `no_match` | wrong secret, or the body is not the one that was signed | 400 |
| `outside_tolerance` | the signature's timestamp is more than `toleranceSecs` from now | 400 |
| `bad_payload` | a valid signature on something that is not a JSON object | 400 |
| `bad_args` | `toleranceSecs` is negative or not a number | 500 |

It follows Stripe's manual verification: the header is `t=<unix seconds>,v1=<hex>,v1=<hex>,…`
(other schemes such as `v0` are ignored); the expected value is HMAC-SHA256 of `"<t>.<payload>"`
keyed with the webhook secret; it matches if it equals any `v1`, compared in constant time; and
the timestamp must be within the tolerance of the engine's clock (`ctx.now()`, in milliseconds).
A tolerance cannot turn the timestamp check off (`0` means the same second).

**The signature is over exact bytes.** In an `httpAction`, `await req.text()` is the body as the
engine received it (it refuses a body that is not UTF-8 with 400 before your handler runs, and a
body over 1 MiB with 413). Pass that string as it is: do not `JSON.parse` and stringify it first.
The header name is lower case: `req.headers["stripe-signature"]`.

Verifying is a mutation that writes nothing; it counts against the usual mutation rate limit of
the tenant the call resolves to: the verify mutation has no `tenantId` argument, so that is the
caller's key scope or the no-tenant bucket, not a `?tenantId=` on the webhook URL
([docs/operations/limits.md](../../docs/operations/limits.md)). It does not
deduplicate: Stripe may deliver an event more than once, so record `event.id` in your own table.

## A complete example

Your project's side: a mutation that starts a checkout, the hook that stores the answer, a query the
client reads, and a webhook route. `stripe:*` names belong to the Stripe app; everything else is yours.

```ts
// scenes/billing.ts

// 1. Start a checkout: save a row, schedule the action. The `idempotencyKey` names the job and its
//    saved steps (and is the base of Stripe's Idempotency-Key): one key per operation.
mutation("startCheckout", {
  args: { tenantId: v.string(), orderId: v.string(), priceId: v.string() },
  access: "member",
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId);
    const requestId = ctx.newId();
    await ctx.db.insert("checkouts", {
      id: requestId,
      tenantId: args.tenantId,
      orderId: args.orderId,
      status: "requested",
      url: null,
    });
    await ctx.scheduler.runAt(
      ctx.now(),
      "stripe:createCheckoutSession",
      {
        requestId,
        mode: "payment",
        successUrl: "https://app.example.com/billing/done",
        cancelUrl: "https://app.example.com/billing/cancelled",
        lineItems: [{ price: args.priceId, quantity: 1 }],
        clientReferenceId: args.orderId,
        metadata: { tenantId: args.tenantId, orderId: args.orderId },
      },
      { idempotencyKey: `stripe-checkout:${requestId}` },
    );
    return { requestId };
  },
});

// 2. The hook (bound in vitral.config.ts): the Stripe app calls it when the action ends.
internalMutation("billing:onStripeResult", {
  args: {
    requestId: v.string(),
    operation: v.string(),
    ok: v.boolean(),
    result: v.optional(v.any()),
    error: v.optional(v.any()),
  },
  handler: async (ctx, args) => {
    if (args.operation !== "createCheckoutSession") return null;
    const row = await ctx.db.get("checkouts", args.requestId);
    if (row === null) return null;
    if (args.ok) {
      await ctx.db.patch("checkouts", args.requestId, { status: "ready", url: args.result.url, sessionId: args.result.id });
    } else {
      await ctx.db.patch("checkouts", args.requestId, { status: "failed", error: args.error.message });
    }
    return null;
  },
});

// 3. The client watches the row and sends the user to `url` when it is ready.
query("checkout", {
  args: { tenantId: v.string(), requestId: v.string() },
  access: "member",
  handler: async (ctx, args) => {
    await ctx.auth.requireMember(args.tenantId);
    const row = await ctx.db.get("checkouts", args.requestId, { tenantId: args.tenantId });
    return row === null ? null : { status: row.status, url: row.url ?? null };
  },
});

// 4. The webhook. The route is yours (not under /http/stripe/, which is the Stripe app's namespace);
//    Stripe calls POST <engine>/http/billing/stripe-webhook. It has no credential, so the signature
//    is the only authentication: `{ public }` says so on purpose.
httpAction({
  path: "/billing/stripe-webhook",
  method: "POST",
  access: { public: "Stripe webhook, authenticated by its signature" },
  handler: async (ctx, req) => {
    const verdict = (await ctx.runMutation("stripe:verifyWebhook", {
      payload: await req.text(),
      signature: req.headers["stripe-signature"] ?? "",
    })) as
      | { ok: true; event: { id: string; type: string; data: { object: Record<string, any> } } }
      | { ok: false; error: { code: string; message: string } };
    if (!verdict.ok) {
      return { status: verdict.error.code === "missing_secret" || verdict.error.code === "bad_args" ? 500 : 400, body: { error: verdict.error.code } };
    }
    await ctx.runMutation("billing:recordStripeEvent", {
      eventId: verdict.event.id,
      type: verdict.event.type,
      object: verdict.event.data.object,
    });
    return { status: 200, body: { received: true } };
  },
});

internalMutation("billing:recordStripeEvent", {
  args: { eventId: v.string(), type: v.string(), object: v.any() },
  handler: async (ctx, args) => {
    // Stripe may deliver an event twice: the event id is the key.
    if ((await ctx.db.get("billing_events", args.eventId)) !== null) return null;
    const metadata = (args.object.metadata ?? {}) as Record<string, string>;
    await ctx.db.insert("billing_events", { id: args.eventId, tenantId: metadata.tenantId ?? "unknown", type: args.type });
    if (args.type === "checkout.session.completed" && metadata.orderId !== undefined) {
      // mark the order paid here
    }
    return null;
  },
});
```

Create a customer the same way: schedule `"stripe:createCustomer"` with
`{ requestId, email, metadata }`, and read `args.result.id` in the hook.

## Retries and idempotency

An action runs as a job, and every `ctx.fetch` and `ctx.runMutation` in a job is a saved step
(`effects`): on a retry the engine replays the steps that already finished instead of running them
again.

| what Stripe (or the network) does | what the action does |
|---|---|
| 2xx | reports `ok: true` |
| network failure, HTTP 429, HTTP 5xx | **throws**: the job retries with backoff (4 attempts in all); on the **last** attempt it reports `ok: false` with `code: "retries_exhausted"` instead (see below) |
| HTTP 429 or 5xx with `Stripe-Should-Retry: false` | reports `ok: false` with `code: "not_retryable"` at once: Stripe says another attempt (which would send the same idempotency key) would get the same answer. Only an explicit `false` is honored |
| any other status, 4xx included (a retry cannot fix it) | reports `ok: false`; does not throw. A **409** (Stripe's "a request with this idempotency key is still in progress") is reported like any other 4xx, not retried: it can mean the same request is still running or already created the object, so [reconcile](#after-retries_exhausted-or-not_retryable) before you try again |
| a 2xx whose body is not a Stripe object, or is over 1 MiB | reports `ok: false` with `code: "unexpected_response"` at once: the engine saved that step as finished, so a retry would only replay the same body |
| no key, or a bad argument | reports `ok: false` (`status: 0`); does not throw |

- **Stripe is told to deduplicate.** The Stripe app sets no `Idempotency-Key`; the engine adds
  `Idempotency-Key: <job key>:<n>` to each `fetch` of a job (here `<job key>:0`, the one request an
  action makes), which Stripe honors. A retry of a request whose answer was lost therefore returns
  Stripe's original answer instead of creating a second customer or session. Stripe limits an
  idempotency key to 255 characters and keeps it for about 24 hours.
- **Pass an `idempotencyKey` when you schedule**, and make it specific to the operation:
  `stripe-customer:<your user id>`, `stripe-checkout:<requestId>`. The key is not unique in the engine: a
  second job scheduled with the same key replays the first one's saved steps while they are kept
  (so it neither calls Stripe nor your hook again), and a key reused for a different operation would
  replay the wrong answer. A different key means a new request to Stripe. See
  [docs/operations/effects.md](../../docs/operations/effects.md) and
  [docs/operations/idempotency.md](../../docs/operations/idempotency.md).
- **The last attempt reports instead of throwing.** The engine fails a job for good after 4
  attempts (`JOB_FAIL_AT` in `src/limits.rs`), so on the 4th run (`ctx.attempt === 3`) a transient
  failure no longer throws. With the `onResult` hook bound, the action calls it with `ok: false` and
  `error: { status, type: "vitral_app", code: "retries_exhausted", message }` and returns normally:
  `status` is the last HTTP status (`0` for a network error) and `message` says what failed
  (`Stripe answered HTTP 503`, `request failed: …`), scrubbed of any key. Your project learns the
  outcome instead of keeping a request `requested` forever. The attempt number is
  `LAST_ATTEMPT` in `lib/attempts.ts`; a unit test reads `src/limits.rs` and fails if
  `JOB_FAIL_AT` is no longer 4.
- **With no hook bound** the last attempt throws like the others: the job ends `failed`, stays in
  the engine's `jobs` table with its last error, and is visible in the console. Nobody is told
  through the app, because there is no function to tell.
- A hook that throws is retried like any step, and on the last attempt its failure ends the job
  `failed`: keep the hook short and idempotent (it may run again, replaying the saved Stripe step).
- The hook is a step too: once it ran, a retry does not run it again.

### After `retries_exhausted` or `not_retryable`

A 5xx (and a 409) does not tell you whether Stripe created the object: it may have, and answered
badly. Stripe also remembers the answer to a request that carried an idempotency key, and every
attempt of one job sends the same key, so retrying inside the job cannot change a cached 500. So
**do not schedule the action again with a new key as if nothing happened**: you could create a
second customer or session. Reconcile first: look the object up in Stripe (for a customer, search
by the email or by a `metadata` value you set, such as your own id), or wait for the webhook of the
object you expected (`customer.created`, `checkout.session.completed`) and match it by `metadata`
or `client_reference_id`. Only when you know it does not exist, schedule it again with a new
`idempotencyKey`.

## What is stored

`effects` keeps the full response of each `fetch` so a retry can replay it: here, Stripe's JSON for
the customer or the Checkout Session (the customer's email and name, the metadata you sent, the
session `url`), its response headers, and the HTTP status. The **request** (the form body, the
`Authorization` header) is not stored; the key never enters the table. The Stripe app does not use
`sensitive: true`, because a retry after the Stripe call (your hook failing, say) has to read the
body again to build `result`.

- `VITRAL_EFFECTS_RETENTION_DAYS=N` deletes finished jobs' steps after N days
  ([docs/operations/effects.md](../../docs/operations/effects.md)). Set it if you do not want
  customer details to stay in `effects`.
- `VITRAL_EFFECTS_REDACT_SECRETS=1` stores a copy where fields named `secret`, `token`,
  `client_secret` and the like are `"[redacted]"`. The Stripe app reads only `id`, `email`, `url`,
  `mode` and `error` from a response, none of which that list touches.
- The hook's step stores what the hook **returns**, not the arguments it received: return `null`
  (as the example does) or something small.
- The arguments you scheduled the action with (the customer's email and name, `customerEmail`,
  metadata, URLs) stay in the engine's `jobs` table until job retention removes them
  (`VITRAL_JOB_RETENTION_DAYS`). Keep secrets out of them.
- `vitral logs` replaces any `process.env` value of four bytes or more with `[redacted]`.

## Limits

- A call to Stripe has the engine's limits: 30 s per `fetch`, a response over 1 MiB is not read, an
  action over 120 s fails, and the `fetch` rate limit applies
  ([docs/operations/limits.md](../../docs/operations/limits.md)). The actions take no `tenantId`,
  so every Stripe call counts against the engine's no-tenant bucket, shared by all your tenants. The engine's outbound guard
  refuses private and internal addresses and follows no redirect.
- The webhook body: an `httpAction` body is limited to 1 MiB.
- The Stripe API version is your account's default; the Stripe app sends no `Stripe-Version` header.
  It reads only the fields named above, which are long-standing parts of the API. An account whose
  default version is old may reject a `setup` session that names no payment method types, which
  this action cannot send: if that happens, upgrade the account's default version in the Stripe
  dashboard.
- Metadata is sent as given. Stripe's own limits on it (number and length of keys and values)
  are enforced by Stripe, and a violation comes back as `ok: false`.

## Using it from this repository

This package is not on npm (`private`, `0.0.0`); `@vitral-dev/cli` is. To use the Stripe app in a
project today, install the CLI from npm and put the app where Node resolves it, in the project's
`node_modules/@vitral-dev/`:

1. Install the CLI: `npm i -D @vitral-dev/cli` (the scoped name: the unscoped `vitral` on npm is a
   different, third-party package). To use a build of this repository instead:
   `cd cli && bun install --frozen-lockfile && bun run build`, then link or copy the `cli/`
   directory to `node_modules/@vitral-dev/cli` (its `./config` export is `dist/config.js`).
2. Link or copy `apps/stripe/` (or just `package.json` and the files it lists under `files`) to
   `node_modules/@vitral-dev/stripe`.
3. Add the lines from [Configuration](#configuration) to the project's `vitral.config.ts`, set the
   environment variables, and run the CLI's `deploy`
   (`./node_modules/.bin/vitral deploy`)
   against an engine in push mode.

`test/stripe.integration.test.ts` does the same with a temporary project (copying the package's
files into `node_modules`) and deploys it to a real engine.

## Manifest

`vitral.component.json` (the manifest file name the CLI requires): name (namespace) `stripe`, mode
`library`, `schemaVersion` 1, no tables,
two `env` entries (both `secret`, neither `required`) and the one optional hook `onResult`
(`internalMutation`, arguments `requestId: string`, `operation: string`, `ok: boolean`,
`result: any?`, `error: any?`), which the engine checks against the function you bind.

## Development (in this repository)

The code is hand-written, with no build step:

```text
apps/stripe/
  server.ts                         the entry the CLI bundles: only imports the action files
  actions/create-customer.ts        stripe:createCustomer
  actions/create-checkout-session.ts  stripe:createCheckoutSession
  actions/verify-webhook.ts         stripe:verifyWebhook
  lib/                              what the actions share: form encoding, the HTTP call,
                                    reporting to the hook, error scrubbing
```

Imports are relative (the CLI refuses bare ones), and the code is checked against
`scenes/vitral.d.ts`.

```sh
(cd cli && bun install --frozen-lockfile)                 # the tests use the CLI's sources
cd apps/stripe
bun test test/stripe.test.ts                              # no engine, no network, no Postgres
bun test                                                  # plus the engine test (Postgres, target/debug/vitral)
../../cli/node_modules/.bin/tsc -p tsconfig.json          # the option types (component.d.ts)
../../cli/node_modules/.bin/tsc -p tsconfig.server.json   # server.ts, actions/ and lib/ against the scene globals
```

The unit tests drive the actions with a fake `ctx` (a recording `fetch`, canned answers) and a
fake key assembled at run time; no test calls Stripe.
