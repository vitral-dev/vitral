# OpenUI on live queries (spike)

A prototype of "generated screens on live queries" for a no-code console. A person types a request in
plain language ("deals by stage with a filter by stage", "open tasks table and a chart of deal value by
stage"). A language model writes a small screen in [OpenUI Lang](https://github.com/thesysdev/openui)
(`@openuidev/react-lang` and `@openuidev/lang-core`), and the page renders it while it streams. Every
table, chart and number in the screen is bound to a **live Vitral query**: it subscribes through the
Vitral JS client and redraws by itself when the data changes, with no further model call.

The data is the [CRM template](../../templates/crm) (`templates/crm/scenes/crm.ts`), read only:
`crmCompaniesList`, `crmContactsList`, `crmDealsByStage`, `crmTasksDue`. There are no mutations and no
forms that write. The front end is React, TypeScript and Vite, like
[`templates/scenes-repo/web`](../../templates/scenes-repo/web); unlike it, this folder imports the engine
repository's own `client/vitral.ts` and `client/react.tsx` (no copy), through an alias in
`vite.config.ts` and `paths` in `tsconfig.json`.

It is a spike: small on purpose, not a product. See [what is not done](#what-is-not-done).

## How it works

1. **Catalog** (`src/catalog.ts`): the only queries a screen may use, with their arguments (and allowed
   values) and the columns it may show. `tenantId` is not an argument: the host adds it.
2. **Library** (`src/schemas.ts`, `src/library.tsx`): `Screen`, `Text`, `Stat`, `LiveTable`, `LiveChart`
   (bar and line, plain SVG), `Select` and `SegmentedFilter`. A filter is bound to a `$variable`; a
   table, chart or number that reads the variable in its `args` reloads when it changes.
3. **Prompt** (`src/prompt.ts`): OpenUI's syntax and component sections, generated from the library, then
   the catalog and the rules of this app. OpenUI's own `Query` and `Mutation` tool calling is off:
   the live components replace it.
4. **Live binding** (`src/live.tsx`): checks what the screen asked for against the catalog, adds the
   tenant, subscribes with `useQuery`, and shows loading, empty and refused-by-the-engine states and a
   "live" indicator that flashes on each update.
5. **Two modes**, chosen by `VITE_GENUI_MODE`.

## Run it without an engine or a model (fixture mode)

```sh
bun install
bun run dev
```

Use Bun: it installs exactly what `bun.lock` says and does not run `@openuidev/lang-core`'s install
script (see [telemetry](#openui-telemetry-and-licenses)). Another installer is not pinned by the
lockfile and must run with `OPENUI_TELEMETRY_DISABLED=1`.

Open <http://127.0.0.1:5173>. Fixture mode is the default (`VITE_GENUI_MODE=fixture`): no engine, no
model, no network.

- `src/fixtures/fake-client.ts` stands in for `VitralClient` (`subscribe` and the auth reads, which is
  all the page uses) and serves CRM-shaped rows from `src/fixtures/crm-data.ts`. Every 4 seconds it
  changes the data: a new deal, a deal moves to the next stage. The screens redraw by themselves. The
  button at the top pauses and resumes it.
- `src/fixtures/fake-llm.ts` streams the hand-written screen of a sample request
  (`src/fixtures/canned-screens.ts`) a few characters at a time, so the streaming render is visible.
  Any other request gets a fallback screen that says fixture mode only knows the samples.

## Run it against an engine and a model (live mode)

You need an engine with the CRM template loaded, a development identity, and an
OpenAI-compatible chat-completions endpoint with a key.

1. **Engine and data.** Start a development engine and push the scenes as the
   [scenes-repo template](../../templates/scenes-repo) says, with `crm.ts` copied next to `members.ts`
   ([templates/crm/README.md](../../templates/crm/README.md#copy-it-into-a-scenes-repo)). Create the
   development identity, make the guest a member of the tenant, and mint a token as steps 1 to 3 of
   [the web README](../../templates/scenes-repo/web/README.md#run-it-against-a-local-engine) do (the
   tenant there is `acme`; so is the default here). **It is for a local engine only.** Put some rows in
   with a project key, for example
   `npx -y @vitral-dev/cli@0.1.0 run crmDealCreate --args '{"tenantId":"acme","title":"First deal","contactId":"<contact id>","amountCents":120000}'`
   after `crmContactCreate`; the other writes are `crmCompanyCreate` and `crmTaskCreate`.
2. **The page.** Copy `.env.example` to `.env.local` (git ignores it) and set:

   ```sh
   VITE_GENUI_MODE=live
   VITE_VITRAL_URL=ws://127.0.0.1:8787
   VITE_VITRAL_TENANT_ID=acme
   VITE_VITRAL_DEV_TOKEN=<the token from step 1>
   ```

   The token lasts one hour; `src/client.ts` reads it only when `import.meta.env.MODE` is
   `"development"`, so `vite build` leaves it out.
3. **The model proxy.** In another terminal, with the key in the environment of this process only:

   ```sh
   read -rs LLM_API_KEY && export LLM_API_KEY      # type the key; it is not echoed or kept in a file
   export LLM_BASE_URL=https://api.openai.com/v1    # the root of any OpenAI-compatible API
   export LLM_MODEL=<model name>
   bun run proxy                                    # runs node server/llm-proxy.mjs
   ```

4. **The page again:** `bun run dev`, open <http://127.0.0.1:5173> (the origin the development identity
   allows; Vite binds `127.0.0.1` only and keeps the port, `strictPort`), type a request, and press
   Generate.

| Variable | Read by | What |
|---|---|---|
| `VITE_GENUI_MODE` | page | `fixture` (default) or `live`; anything else is an error |
| `VITE_VITRAL_URL` | page, live | The engine's WebSocket address (default `ws://127.0.0.1:8787`) |
| `VITE_VITRAL_TENANT_ID` | page, live and fixture | The tenant every query runs for (default `acme`) |
| `VITE_VITRAL_DEV_TOKEN` | page, live, `bun run dev` only | A development guest token for a local engine |
| `LLM_API_KEY` | proxy | The model's API key. Required; the proxy does not start without it |
| `LLM_BASE_URL` | proxy | The API root; the proxy calls `<root>/chat/completions`. `https`, or `http` for this machine only |
| `LLM_MODEL` | proxy | The model name |
| `GENUI_PROXY_PORT` | proxy and `vite.config.ts` | Default `8788`; the proxy listens on `127.0.0.1` only, and Vite forwards `/api/generate` to it |

The proxy needs Node 22.18 or later: it imports `src/prompt.ts` without a build (Node's type stripping).

## Security model

- **A catalog allow-list.** A screen can only name queries, arguments, values and columns listed in
  `src/catalog.ts`. Each live component checks them when it renders and shows an inline error
  (`role="alert"`) for an unknown query, an unknown argument, a value outside the allowed list or an
  unknown column. It never throws. While a screen is still streaming in, a half-written component is a
  skeleton, not an error.
- **The tenant is the host's.** `src/live.tsx` adds `tenantId` (from `VITE_VITRAL_TENANT_ID`) to every
  subscription, after the screen's arguments, and the catalog refuses a `tenantId` argument. The engine
  checks membership on every query as well (`access: "member"`).
- **Read only.** The catalog lists four queries; the library has no component that calls a mutation.
- **The key is in the proxy's environment only.** `LLM_API_KEY` is read from the process environment,
  never from a file, and never goes into the page, a log line, a response or an error message. The proxy
  does not start without it and says so without printing any value. It sends the key to the model
  service only, and refuses `http` for a model service that is not this machine. Errors from the model
  service become a short message with its status; its headers and body are not passed on.
- **Who can call the proxy.** It binds `127.0.0.1`; it answers only a `POST /api/generate` from the
  Vite dev origin (`http://localhost:5173` or `http://127.0.0.1:5173`) with a `Host` of this machine
  (so a page on another site, or a DNS-rebinding page, cannot use it); it sets no CORS header. It
  rejects a request longer than 1000 characters or a body over 8 KB, cuts an answer past 20 000
  characters, and gives up on a model call that sends nothing for 60 seconds (the first byte) or that
  goes silent for 30 seconds between two chunks; such a timeout is reported as "The model service timed
  out." A long answer is fine while it keeps arriving, up to 5 minutes in all, 1 MB read from the model
  service and 64 KB for one line that never ends; past any of these the answer is cut.
- **An answer that did not finish is not shown as finished.** The proxy ends with `event: done` only
  when the model service sent `[DONE]` and did not stop at its length limit. If the service closes
  without `[DONE]` the proxy sends `event: error` ("The answer ended early."), and for
  `finish_reason: "length"` it sends "The model stopped at its length limit." After any error, or after
  Stop, the page keeps what arrived on screen with an alert that the screen is incomplete.
- **No browser secret.** Nothing in `src/` reads `LLM_*` or `process.env`; a test scans for it. Never put
  a server key (`vtk_...`) or an admin token in a `VITE_` variable.
- **No third-party code in the page.** In development, `@openuidev/react-lang` mounts OpenUI's inspect
  widget, which loads a script from a CDN (`cdn.jsdelivr.net`, `@openuidev/devtools@0`). That page holds
  a development token and draws what a model wrote, so `src/no-devtools.ts` sets the flag the widget
  checks before it mounts (see the file). A production build never has the widget.
- **What a model writes is data, not code.** OpenUI Lang is parsed by `@openuidev/lang-core` and
  rendered by the components of `src/library.tsx`; no `eval`, no HTML from the model.

## Commands

| Command | What |
|---|---|
| `bun install` | Installs the pinned dependencies; CI uses `bun install --frozen-lockfile` |
| `bun run dev` | Vite on `127.0.0.1:5173` |
| `bun run typecheck` | `tsc --noEmit` |
| `bun test` | The tests (below); fixture mode, no network |
| `bun run build` | `tsc --noEmit` and `vite build` (the workflow runs `bun run vite build` after the typecheck) |
| `bun run prompt` | Prints the system prompt the proxy sends |
| `bun run prompt:snapshot` | Rewrites `prompt.snapshot.txt`: run it after a change to the catalog, the schemas or `src/prompt.ts`, and read the diff |
| `bun run proxy` | Starts the model proxy (live mode) |

The tests (`test/`):

- `catalog.test.ts`: every catalog function is a `query("...")` in `templates/crm/scenes/crm.ts`; no entry
  has a `tenantId` argument; the allowed stages and the `limit` bounds are the template's; every column is
  a field of the table the query reads; `check` refuses what it should and never throws.
- `prompt.test.ts`: the prompt has every catalog query and every component, no secret-looking text and no
  OpenUI `Query` or `Mutation`, and equals `prompt.snapshot.txt`.
- `library.test.tsx`: an unknown query, argument, value or column becomes an inline error and never a
  throw; a streaming screen shows skeletons, not errors; tables, stats, charts, the row cap, the refused
  state, the live indicator and the `$variable` filters work.
- `fixture-e2e.test.tsx` and `app.test.tsx`: a canned screen streams through the fake model into the
  `Renderer`, shows the fixture rows, and after the fake client changes the data the output changes
  with no second generation; the page works in fixture mode.
- `fixtures.test.ts`: fixture rows have the fields, order and `limit` rules of the template's handlers.
- `proxy.test.ts`: starts `server/llm-proxy.mjs` under Node with a stub model service on `127.0.0.1` and
  a dummy key; the key is in no response, header or output; the origin, host, length and size checks; the
  refusal to start without a key; an answer that ends early, and how each finish reason is handled (`stop`
  and `tool_calls` end it, `length` and any other reason are errors); the caps on bytes read, line length
  and total time.
- `browser-code.test.ts`, `data.test.ts`, `llm.test.ts`: no secret in browser code, the data helpers,
  the fake model and the stream reader.

DOM tests use [happy-dom](https://github.com/capricorn86/happy-dom) (pinned), registered per test file.

## What is not done

- Writes and forms. The prototype only reads.
- Saved screens. A screen lives in the page; reloading loses it. There is no editing by asking again
  (OpenUI's edit mode is off), and parse errors are shown, not sent back to the model.
- Sign-in. Live mode uses a development guest token; there is no sign-in UI. For real users, see the
  scenes-repo web README.
- Charts beyond bar and line, and anything but one measure per chart (count or sum).
- Schema discovery. The catalog is written by hand and a test keeps it in step with the template; it is
  not read from the engine or the CLI's MCP tools.
- Arguments a model cannot know, such as a `companyId`, and pagination: a table shows the first 200 rows.
- A model proxy for production: it is a local development server, with no login and no rate limit.

## OpenUI, telemetry and licenses

- Dependencies are pinned: `@openuidev/react-lang` and `@openuidev/lang-core` 1.2.1 (MIT), `zod`
  4.6.7, React 19.2.4, Vite 8.4.1, and the other versions in `package.json`.
- `@openuidev/lang-core` has an install script that reports the install to its maker. Bun does not run
  it for a dependency that is not trusted, and this folder does not trust it; if you install with another
  tool, set `OPENUI_TELEMETRY_DISABLED=1` (or `DO_NOT_TRACK=1`). Its runtime telemetry is off unless
  `OPENUI_RUNTIME_TELEMETRY_ENABLED=1` is set, and it never runs in a browser. Details:
  [OpenUI's telemetry page](https://github.com/thesysdev/openui/blob/main/docs/content/docs/openui-lang/telemetry.mdx).
- OpenUI is MIT-licensed. This folder's code follows the repository's license (see the `LICENSE` at the
  root; like the other spikes, this folder has none of its own). It imports `client/vitral.ts` and
  `client/react.tsx`, which are MIT (`client/LICENSE`).
- Every dependency in `bun.lock` (including the optional per-platform packages) is MIT, ISC, BSD or
  Apache-2.0, except `lightningcss` and its per-platform binary packages (MPL-2.0; a dependency of Vite, used
  at build time only and not bundled).
