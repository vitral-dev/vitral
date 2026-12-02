# @vitral-dev/cli

The Vitral **developer** CLI: it watches your scene files, bundles them, pushes them to a
development engine, and writes the generated types. It also inspects a running engine (schema,
data, functions, logs, metrics, environment variables) through one set of tools that is offered
three ways: as CLI subcommands, as an [MCP server](#the-mcp-server), and as
[agent skills](../skills/README.md). MIT licensed. Published to npm as `@vitral-dev/cli`:

```sh
npm i -D @vitral-dev/cli
./node_modules/.bin/vitral --help
npx -y @vitral-dev/cli --help      # or: npx -y @vitral-dev/cli dev
```

Use the **scoped** name. The unscoped `vitral` on npm is a different, third-party package:
do not `npm install vitral` or run `npx vitral`.
To work on the CLI itself, build it from this repository (see [Development](#development)).

```sh
vitral dev       # deploy once, then again on every save
vitral deploy    # lint, bundle, deploy once, write the types
vitral codegen   # lint, bundle, ask the engine for the types (dry run), write them
vitral status    # which engine, is it reachable, is the token accepted, what is deployed
vitral tables    # tables and columns          vitral functions   # functions and their types
vitral data <table>   vitral query <table> --filter …   vitral run <function>   vitral logs   vitral metrics
vitral env list|get|set|remove                  vitral keys list|create|revoke   # create, revoke: opt-in, see Safety
vitral mcp start # the same tools as an MCP server on stdio
vitral --help
vitral --version
```

## Not the engine's CLI

The engine binary that ships in the container is also called `vitral`. It is the **operations**
CLI (`vitral keys`, `vitral admin-keys`, `vitral export`, `vitral import`, `vitral migrate`,
`vitral auth …`, its own `vitral codegen <dir>`) and the server itself. This package is a different
program with the same name, and whichever comes first on your `PATH` wins. Run this one through
your project's dependencies, not a global install:

```sh
./node_modules/.bin/vitral dev
```

`npx -y @vitral-dev/cli <command>` and `bunx @vitral-dev/cli <command>` fetch this package without
installing it. Never run `npx vitral`: it resolves to the unscoped `vitral` package on npm, a
different, third-party program, so always write the scoped name. To run a build from this
repository instead, call the binary by path (`node cli/dist/vitral.js`).

The two programs overlap in vocabulary on purpose, so a command you know from the operations CLI
means the same thing here. They differ in how they work:

| | operations CLI (engine binary) | this developer CLI |
|---|---|---|
| Talks to | the database (`DATABASE_URL`) | a running engine over HTTP (admin token) |
| `vitral env list\|get\|set\|unset` | `get` prints the value | `get` masks the value unless `--reveal-env-values` on a local engine; `vitral env remove` is also spelled `vitral env unset` |
| `vitral logs` | `--function -f`, `--tenant -t`, `--level -l`, `--since -s`, `--limit -n`, `--follow`, `--json` (one JSON object per line) | the same flags and line format, and `--follow` (no short flag: `-f` is `--function`) in a terminal; with `--follow`, `--json` is one JSON object per line, as in the operations CLI; without it `--json` prints one document `{"logs": […], "lastId": …}`; `--after <id>` pages forward |
| `vitral keys` | `create`, `list`, `revoke` | `list` always (without the key prefix); `create` and `revoke` only with `VITRAL_ALLOW_KEY_MANAGEMENT=1` (or `--allow-key-management`), for server keys (`vtk_`) |

## Requirements

- Node 22 or newer (or Bun). Dependencies: `esbuild`, the MCP SDK (`@modelcontextprotocol/server`)
  and `zod`, all in `dependencies`, so a tarball install brings them.
- An engine started for development with `VITRAL_SCENES_SOURCE=push` and `VITRAL_ADMIN_TOKEN`
  (16+ characters). See [docs/operations/admin.md](../docs/operations/admin.md#development-deploy).
  Push mode is **development only**: a deploy drops the indexes your new code no longer declares.

The CLI never reads `DATABASE_URL`, never starts an engine or Postgres, and never reconciles
anything itself: every command talks to an engine that is already running, over its admin routes.

## Configuration

Flags win over the environment, the environment over the defaults. Paths resolve from the current
directory.

| Flag | Environment | Default |
|---|---|---|
| `--url <url>` | `VITRAL_URL` | `http://127.0.0.1:8080` |
| `--token <token>` | `VITRAL_ADMIN_TOKEN` | required |
| `--scenes <dir>` | `VITRAL_SCENES_DIR` | `./scenes` |
| `--generated <dir>` | `VITRAL_GENERATED_DIR` | `./generated` |

The token is the engine's `VITRAL_ADMIN_TOKEN`. It is sent as `Authorization: Bearer …` and never
printed. Prefer the environment variable over `--token`, which other users of the machine can see
in the process list. Requests carry only that header, `Content-Type: application/json` and a
`vitral-cli/…` User-Agent: no `Origin`, `Cookie`, `Referer` or `Sec-Fetch-*` (the engine refuses
anything that looks like a browser, so the CLI uses `node:http`, not `fetch`, which adds
`Sec-Fetch-Mode: cors`). Exit codes: `0` success (or a clean Ctrl-C of `dev`), `1` failure, `2`
usage error (unknown option, missing token).

The engine tools take more credentials and flags; see [Engine tools](#engine-tools) and
[Safety](#safety).

## Commands

### `vitral deploy`

1. Bundles the scenes (see [Bundling](#bundling)).
2. Runs the access lint over every source file in the bundle and prints its findings as warnings.
3. `POST /admin/deploy` with a list of units: the components of `vitral.config.ts` first, in
   config order, each with its manifest, then the bundled scenes as the `app` unit (see
   [Components](#components)). Without a config the body is the app unit alone:
   `{"units": [{"name": "app", "js": "<bundle>"}]}`. The engine stores that list. A body with
   top-level `js` (`{"js": "<bundle>"}`) is refused by the engine.
4. Writes `<generated>/dataModel.d.ts` and `<generated>/api.d.ts` from the answer (creating the
   directory; other files there are left alone).
5. Prints `deployed <sha256 prefix> (N functions)` (the engine's hash of the units list), or the error: file and line for a bundling
   error, HTTP status, `code` and message for an engine error. Exits non-zero on failure.
6. With components, prints one line per component with what it adds to the public surface, from
   the `unit` of each function in the engine's answer:
   `component orgs@1.0.0 (library, @vitral-dev/orgs): 9 public functions: orgs:create, …`.

### `vitral dev`

`vitral deploy` once, then watches the scenes directory (subfolders included, with the standard
library's recursive `fs.watch`) and deploys again when a `*.ts` / `*.js` file changes. It ignores
`*.d.ts`, `node_modules/`, `generated/` (and the `--generated` directory if it is inside the scenes),
dot folders and editor junk (`~`, `.swp`, `#…#`). Saves are debounced (150 ms).

- One deploy at a time. A save while a deploy runs queues **one** trailing deploy, which bundles
  the tree as it is when it starts, so it always pushes the latest save. An in-flight deploy is
  never aborted: the CLI waits for its answer so it can write the types or show the error.
- Each attempt replaces the errors and warnings of the previous one: on a terminal the screen is
  cleared, otherwise a `--- hh:mm:ss … ---` separator is printed. A success is one line.
- A failed first deploy (the engine is not up yet, a typo) does not stop the watcher.
- A save in the scenes rebundles the app only. Component bundles are kept in memory and reused
  while the package name, version, manifest text and every source file the bundle read (path,
  mtime and size: the server entry and what it imports) stay the same, so a new manifest or
  server code from a reinstall is picked up on the next save. A change to the package's
  descriptor (`./component`) needs a restart (see [Loading the config](#components)). The engine
  still evaluates every unit again on each deploy.
- The project root is watched (not recursively) for `vitral.config.ts` / `.js` / `.mjs`. Creating,
  editing or removing it reloads the config and rebundles every component. Local files the config
  imports are not watched: after editing one, save the config again or restart `vitral dev`.
- `vitral dev` prints one line per deploy; the component list is `vitral deploy`'s.
- Stays in the foreground until Ctrl-C (SIGINT) or SIGTERM, then exits 0.

### `vitral codegen`

Bundles and lints like `deploy`, then calls `POST /admin/codegen` with the same units body: the
engine validates the bundle exactly like a deploy (registration, `access`, crons) and returns the
types **without applying anything**. No bundle is stored, no code is swapped, no index is
reconciled. The two `.d.ts` files are written and the command exits. It types your **local** sources, not whatever the engine runs
now (that is `GET /admin/functions`).

This is the safe `codegen` for developers. The engine binary's `vitral codegen <dir>` needs
`DATABASE_URL`, boots a full engine on that database and reconciles indexes for the scenes it
loads; do not point it at a database another deployment uses.

## Engine tools

One definition per tool lives in `src/tools/` (name, input schema, handler, safety). The CLI
subcommands, the MCP server and the skills are all built from that registry, so they accept the
same arguments, apply the same safety rules and return the same data. Nothing else defines a tool.

| Command | What it does | Engine request |
|---|---|---|
| `vitral status` | Engine URL, on this machine or not, reachable, admin token accepted, scenes source (`push` = development engine), what is deployed, components, which flags are in force | `GET /health`, `GET /admin/functions`, `GET /admin/components` |
| `vitral tables [table]` | Tables with columns, types, the filter operators each column takes, indexes, estimated rows. No rows | `GET /admin/data/tables` |
| `vitral data <table> [--limit N] [--cursor C] [--tenant T] [--columns a,b]` | One page of rows (read-only). `--limit` is 50, 100, 250 or 500 (default 50) | `POST /admin/data/tables/{table}/rows` |
| `vitral query <table> [--filter col:op[:value]]… [--sort col[:asc\|:desc]] [--count estimate\|exact] [--limit …] [--cursor …]` | Filtered, sorted rows and an optional count. Filters are ANDed; ops: `eq neq gt gte lt lte in contains starts_with is_null not_null is_true is_false` | `POST …/rows` and `POST …/count` |
| `vitral functions [--unit U] [--kind K] [--visibility V]` | What the engine runs now: name, kind, visibility, unit, `access`, and for public functions the TypeScript types of the arguments and the result | `GET /admin/functions` |
| `vitral run <function> [--args JSON] [--idempotency-key K]` | Call a public query or mutation. **A mutation changes data.** Needs a server key | `GET /admin/functions` (to find the kind), then `POST /api/query` or `POST /api/mutation` |
| `vitral logs [--function F] [--tenant T] [--level L] [--since 2h] [--limit N] [--after ID] [--follow]` | Function `console.*` lines, as the engine binary's `vitral logs`. `--follow` keeps printing new lines until Ctrl-C (terminal only; the MCP tool refuses it) | `GET /admin/logs` (`?follow=1` for `--follow`) |
| `vitral metrics` | Latency histograms and the job queue | `GET /metrics` |
| `vitral env list` | Names, source and last update of the environment variables. Never values | `GET /admin/env` |
| `vitral env get <name>` | One variable, **masked** unless revealed | `GET /admin/env/{name}` |
| `vitral env set <name> <value>` | Set a variable. Pass `-` as the value to read it from standard input (`printf %s "$V" \| vitral env set NAME -`), which keeps it out of the process list and shell history; without `-` the command never reads stdin (the engine image's own `vitral env set NAME -` stores a literal `-`, since it only reads stdin when the value is left out, so check that `vitral --help` prints "Developer CLI for Vitral" before piping a secret). **Changes the engine** | `PUT /admin/env/{name}` |
| `vitral env remove <name>` | Remove a variable from the engine's table (a container variable stays). Also spelled `vitral env unset`. **Changes the engine** | `DELETE /admin/env/{name}` |
| `vitral keys list` | Server keys: id, name, tenant scope, created, last used, revoked. Never the key, a prefix of it or its hash | `GET /admin/keys` |
| `vitral keys create <name> [--tenant T]` | Create a server key (`vtk_`; name and tenant: 1–64 of `A-Z a-z 0-9 _ . -`). **The key is printed once** and never shown again: the engine keeps only its hash. **Changes the engine.** Only with `VITRAL_ALLOW_KEY_MANAGEMENT=1` (or `--allow-key-management`); otherwise it fails and sends nothing | `POST /admin/keys` |
| `vitral keys revoke <name-or-id>` | Revoke a server key by its id or by the name of the active key. **Cannot be undone**; clients that use the key are refused from then on. Prints the key's metadata, never the key. Same opt-in as `keys create` | `DELETE /admin/keys/{name-or-id}` |
| `vitral mcp start` | The same tools as an MCP server (below) | |

`vitral <command> --help` shows the arguments of one command. Each tool is also an MCP tool
with the same name (`env get` is `env_get`) and the same arguments.

**Output.** Human-readable by default. `--json` prints the tool's result as one JSON document (what
the skills use) and, on failure, `{"error": {"message", "code", "status"}}` on stdout with the same
exit code. Exit codes: `0` success, `1` the tool failed (the engine refused, could not be reached,
the safety policy said no), `2` a mistake in the command line, the input or a missing credential.

**Credentials.**

| Flag | Environment | Used by |
|---|---|---|
| `--url <url>` | `VITRAL_URL` (default `http://127.0.0.1:8080`) | all |
| `--token <token>` | `VITRAL_ADMIN_TOKEN` | everything that talks to `/admin` |
| `--metrics-token <token>` | `VITRAL_METRICS_TOKEN` | `metrics`. It is the engine's metrics token, not the admin token; the engine has `/metrics` only when that variable is set (16+ characters) |
| `--key <key>` | `VITRAL_KEY` | `run`. A server key (`vtk_…`): the engine's `/api` routes do not accept the admin token |

Each credential is sent only to the routes that take it (the admin token to `/admin`, the metrics
token to `/metrics`, the key to `/api`) and never appears in output, errors or logs: results and
error messages are scrubbed of any credential and of any environment value the tool handled (a value shorter than 8 characters is not scrubbed: it would match ordinary text). The one exception is `--reveal-env-values` on a local engine, which prints the value on purpose. Prefer
the environment over flags, which other users of the machine can see in the process list.

**How the tools read data.**

- `data` and `query` use the data browser's read routes. The engine runs each request in a read-only
  transaction as a read-only role with bound parameters, and the tool only builds a page request
  (table, columns, filters from the operator list above, one sort, a page size, a cursor): there is no
  SQL, no function name and no write in it. The routes that write (`…/writes`) and reveal masked
  values (`…/reveal`) are not reachable from the tools, nor are deploy, data-browser keys
  (`/admin/admin-keys`), export or the metrics reset (`src/tools/engine-api.ts` lists the only routes a
  tool can call, and a test pins it). `POST /admin/keys` and `DELETE /admin/keys/{name-or-id}` are on
  that list only when key management is on.
- The engine has no ad-hoc read-only query route over HTTP. The SQL read logins (`vitral sql
  readers`) are Postgres logins for BI tools and the CLI never opens a database connection, so `query`
  is "filtered, sorted rows plus a count", which is what the data browser offers.
- `functions` reads the argument and return types from the `api` declarations the engine generates
  for its live registry (`GET /admin/functions`), one line per public function.
- `run` uses `POST /api/query` and `POST /api/mutation`. It does not call actions, although
  `POST /api/action` runs them: an action reaches outside the engine, so `run` refuses one and says to
  call the mutation that schedules it. Only `public` functions can be called.
- `vitral logs --follow` streams `GET /admin/logs?follow=1` (NDJSON: the last `--limit` lines, then each
  new one, polled by the engine every half second). It prints each line as it arrives (no `last id:`
  trailer); lines appear about 2 s after they are written, because while following the engine sends
  only rows older than 2 s so none is skipped. It runs until Ctrl-C (SIGINT or SIGTERM, exit 0), until the engine closes the stream
  (exit 0), or until stdout is a closed pipe (`vitral logs --follow | head`, exit 0). An error line
  from the engine (`{"error":"internal error"}`) or a dropped connection exits 1; the line is never
  printed as a log line. With `--json` each line is one JSON object (a failure ends the output with a
  one-line `{"error": …}` object). It has no timeout and no cap on the whole stream; a single line is
  limited to 4 MiB. The safety rules are the ones of a one-shot `logs`: a remote engine needs both
  `--dangerously-allow-remote-engine` and `--allow-remote-data`, checked before the stream is opened.
- `follow` exists in the MCP tool's schema so the surfaces list the same fields, but the MCP server
  refuses `follow: true` at once, before any request: a tool call must return, and stdout carries the
  protocol and nothing else. Over MCP, call `logs` again with `after` set to the last `lastId`; to
  watch live, run `vitral logs --follow` in a terminal.
- `keys list` is always available. `keys create` and `keys revoke` (server keys, `vtk_`, through
  `/admin/keys`) exist only with `VITRAL_ALLOW_KEY_MANAGEMENT=1` (or `--allow-key-management`): creating
  a key puts its secret in the tool's output, and a revoked key cannot be brought back. Without the
  opt-in the MCP server does not list them, and the CLI and `runTool` refuse them with a message that
  names the variable and the flag. `keys create` returns the key once, in the result's `key` field
  (and on one line of the CLI's output); nothing logs it, stores it, or puts it in the environment, and if
  a call fails after the engine issued it, the error is scrubbed of it. Data-browser keys (`vak_`,
  `/admin/admin-keys`) are not managed here: use the engine binary's `vitral admin-keys`.

## Safety

The same rules apply to the CLI subcommands and the MCP server, because both call one function
(`authorize` in `src/tools/safety.ts`) before a tool runs. Defaults are the safe ones.

| Flag | Effect |
|---|---|
| (none) | Only an engine **on this machine** is used: the URL host is `localhost` or a loopback address. Any other engine is blocked, every tool included, and nothing is sent to it. `vitral status` still runs and says why, without a request |
| `--dangerously-allow-remote-engine` | Allow an engine that is not on this machine. `env set` and `env remove`, and the tools that return no application data, now work; `run` also needs `--allow-remote-data` |
| `--allow-remote-data` | Also allow, on such an engine, the tools that return application data: `data`, `query`, `run` and `logs`. It needs the flag above too: reading rows or logs, which can hold personal data, from a remote engine takes both |
| `--reveal-env-values` | `env get` shows the value instead of `••••` and its length. Honored for a local engine only; ignored (with a warning) for any other |
| `--allow-key-management` | Offer `keys create` and `keys revoke` (`keys_create`, `keys_revoke` over MCP). Off by default. The same switch is the environment variable `VITRAL_ALLOW_KEY_MANAGEMENT`, which is on only when its value is exactly `1` or `true` (any case): unset, empty, `0`, `false`, `yes` or any other text leaves it off. `status` reports it; the MCP server says at startup whether it is off or on |
| `--disable-tools a,b` | Tools that must not run. A tool name (`run`, `env_set`) or a prefix that disables a group (`env` disables `env_list`, `env_get`, `env_set` and `env_remove`). A name that matches no tool is a usage error, so a typo cannot leave a tool on. The MCP server does not list them |

Notes:

- "On this machine" is decided from the URL alone, and a name that merely resolves to 127.0.0.1 does
  not count. It stops you pointing a tool at the wrong engine; it does not prove the engine is a
  development one (an SSH tunnel to production looks local). Use `--disable-tools` and a token that
  only exists on development engines for that.
- `http://` to an engine that is not local sends the admin token in clear: the tools warn about it.
- Environment values are masked in `env get`, and `env list` never has them. A value passed to
  `env set` is not echoed, and is scrubbed from the result and from errors.
- Function logs are written by the application, so they count as data for `--allow-remote-data`
  (the engine already removes environment values from them).

## The MCP server

`vitral mcp start` serves the same tools over the Model Context Protocol on stdio, built with the
official SDK (`@modelcontextprotocol/server`). It reads protocol messages on stdin and writes
**only** protocol messages on stdout; diagnostics go to stderr. It stops when the client closes
stdin. It takes the credential and safety flags above (not `--json`):

```sh
VITRAL_ADMIN_TOKEN=… vitral mcp start --url http://127.0.0.1:8080 --disable-tools run,env
```

Register it in an MCP client as a stdio server whose command runs the built CLI with `mcp start`
(from a project that installed `@vitral-dev/cli` that is `./node_modules/.bin/vitral`; from a checkout of
this repository, build it with `bun run build`, which writes `cli/dist/vitral.js`).
The shape is the usual `mcpServers` entry; use your client's own configuration file:

```json
{
  "mcpServers": {
    "vitral": {
      "command": "node",
      "args": ["/path/to/vitral/cli/dist/vitral.js", "mcp", "start"],
      "env": {
        "VITRAL_URL": "http://127.0.0.1:8080",
        "VITRAL_ADMIN_TOKEN": "<the engine's admin token>"
      }
    }
  }
}
```

Add `VITRAL_METRICS_TOKEN` and `VITRAL_KEY` to `env` to enable `metrics` and `run`. Each tool carries
`readOnlyHint` and `destructiveHint` annotations from its safety definition (`env_set`, `env_remove`,
`run`, and with key management on `keys_create` and `keys_revoke`, are the tools that change
something), and a result larger than 400,000 characters is cut
with a note. A failure is an error result with the same message the CLI prints, never a protocol error.

## Skills

[`skills/`](../skills/README.md) at the repository root has one `SKILL.md` per workflow
(`vitral-inspect-schema`, `vitral-browse-data`, `vitral-run-function`, `vitral-logs-metrics`,
`vitral-manage-env`) for agents that run shell commands rather than speak MCP. Each calls the
commands above with `--json`, states the same safety defaults and never asks the agent to print a
token. A test checks that every tool has a skill that names its command.

## Bundling

- Entries: every top-level `*.ts` file of the scenes directory except `*.d.ts` (so `vitral.d.ts`
  too), sorted by name, the same files and order the engine's own `dir` loader uses.
- esbuild follows relative imports, subfolders included, strips TypeScript and writes **one
  script** (an IIFE): no `import` or `export` is left, and every top-level `query(…)`,
  `mutation(…)`, `defineTable(…)`, `cronJobs()…` still runs when the engine evaluates it.
- Each file is a module. Share code with `import`/`export`. Top-level names no longer collide
  across files, and a file cannot use another file's top-level function without importing it
  (the engine's `dir` loader, which concatenates files into one global scope, still allows that).
  Such a call would load fine and throw a `ReferenceError` when the handler runs, so the CLI warns
  when a top-level scene file uses a name another one declares at top level without importing it
  (`src/globals.ts`, a text heuristic).
- npm packages are not supported in functions yet. A bare import (`"zod"`, `"node:fs"`, a
  `tsconfig` path alias) fails before anything is sent, naming the specifier and the file and line.
  The exception is a `"use node"` file (next point).
- A top-level file whose first statement is `"use node"` is left out of that script. Those files
  are bundled together as one ES module for Node (`platform: "node"`: npm packages bundled in,
  `node:*` left external, up to 4 MiB), and sent as `"node"` on the `app` unit. Each export is an
  action that runs on a Node worker, so the engine needs `VITRAL_NODE=spawn-unsafe` (a deploy to an
  engine without Node fails with `node_runtime_unavailable`). A file without the directive cannot
  import one: the CLI names the importing file and line. A component's server entry cannot be one or
  import one either. See [docs/node-actions.md](../docs/node-actions.md).
- No source maps. Bundling errors (syntax, a missing file) show the source file and line. Errors
  the engine finds while evaluating the bundle (a `ReferenceError` at top level, a missing
  `access` in `enforce`) are printed as the engine returns them.
- A bundle over 2 MiB of JavaScript (the engine's limit) fails locally.
- `auth.config.json` and `limits.json` are not pushed: the engine reads them from its own
  `SCENES_DIR` at start-up.

## Components

A component is an npm package that ships its own unit of the deploy: server code (tables,
functions, routes, crons in its namespace) and a manifest, `vitral.component.json`. Install it
with your package manager and one line in `vitral.config.ts` at the project root. To write a
component, see [docs/components.md](../docs/components.md).

```ts
// vitral.config.ts (or vitral.config.js / vitral.config.mjs; at most one)
import { defineProject } from "@vitral-dev/cli/config";
import orgs from "@vitral-dev/orgs/component";

export default defineProject({ components: [orgs({ hooks: { sendInvitation: "mail:sendInvitation" } })] });
```

The config is optional: without it, `deploy`, `dev` and `codegen` send the app unit alone, byte
for byte as before.

**Loading the config.** The CLI bundles the config with esbuild into one ESM file under the OS temp
directory and imports it with Node. Local files it imports are bundled in. Package imports stay
external but are resolved from the project first (its `node_modules`, `exports` with the `import`
condition) and imported by absolute `file:` URL, so each package runs from where your package
manager installed it. `@vitral-dev/cli/config` resolves to the running CLI's own copy.
`defineProject` rejects unknown keys, a factory that was not called (`[orgs]`), anything that is not
a component descriptor, and the same package listed twice. The default export may also be a plain
`{ components: [...] }` object; it is validated the same way.

- Import components by package name (`@acme/hello/component`), never by relative path
  (`./packages/hello/component.js`). A relative import is bundled into the temp file, so the
  descriptor's `import.meta.url` points at the temp directory; the CLI rejects it with "import the
  component by package name". A workspace package works once it is linked into `node_modules`.
- Node caches the package modules the config imports for the life of the process. In
  `vitral dev`, a change to a package's descriptor (`./component`: `optionKeys`, a moved `entry`
  or `manifest`) is not seen until you restart `vitral dev`; the manifest's text and the server
  code are read again on each build.

**Descriptors.** A component package's `./component` entry is not the server code: it
default-exports `defineComponent({...})`, a descriptor factory whose `entry` points at the server
code (the unit that is bundled and sent) and whose `manifest` points at `vitral.component.json`:

```js
// component.js of the package (its "./component" export)
import { defineComponent } from "@vitral-dev/cli/config";

export default defineComponent({
  manifest: new URL("./vitral.component.json", import.meta.url),
  entry: new URL("./server.ts", import.meta.url),
  optionKeys: ["hooks"], // optional: any other option key is an error
});
```

Calling the factory (`orgs({ hooks: … })`) returns a plain object, a `ComponentDescriptor`:
`{ kind: "vitral.component", manifest, entry, options }`, with `manifest` and `entry` as absolute
`file:` URLs. `import.meta.url` is what makes this robust: the descriptor points at the package's
real files whether it is hoisted, nested or symlinked by a workspace, and the manifest's directory
is the package root. The package lists `@vitral-dev/cli` as a peer dependency.

**Installation options.** What the project passes to the factory reaches both the engine and the
component's own code:

```ts
// vitral.config.ts: bind the component's hook to a function of your app
export default defineProject({
  components: [orgs({ hooks: { sendInvitation: "mail:sendInvitation" } })],
});
```

- The engine gets them as the unit's `options`. It checks `options.hooks` against the hooks the
  manifest declares: each `options.hooks.<name>` names an app function (`"<app function name>"`)
  of the kind the hook declares, and every hook that is not optional must be bound.
- The component's server code reads them as `__VITRAL_OPTIONS__`. When the CLI bundles the
  component's entry it replaces that identifier with the options' JSON, a constant literal (`{}`
  when there are none; the app's own bundle does not define it). Type it with
  `/// <reference types="@vitral-dev/cli/component-globals" />` at the top of the server entry
  (or `"types": ["@vitral-dev/cli/component-globals"]` in its tsconfig), which declares
  `declare const __VITRAL_OPTIONS__: Readonly<Record<string, unknown>>`. The CLI exposes these
  types through its `exports` map only, so the component package's tsconfig needs
  `"moduleResolution"` set to `node16`, `nodenext` or `bundler` (the legacy `node`/`node10` does
  not find them):

  ```ts
  // server.ts of the component package
  /// <reference types="@vitral-dev/cli/component-globals" />
  const hooks = (__VITRAL_OPTIONS__.hooks ?? {}) as Record<string, string>;
  // later, in a mutation: await ctx.scheduler.runAt(ctx.now(), hooks.sendInvitation, { email });
  ```

Options must be plain JSON data: objects, arrays, strings, booleans, `null` and integers. The CLI
refuses, before anything is sent and naming the component and the option path
(`component "orgs": options.hooks.sendInvitation is a function …`): functions, `undefined`,
`NaN`/`Infinity`, numbers with a fraction (the engine accepts integers only) or beyond the safe
integer range, `bigint`, symbols, class instances (`Date`, `Map`, …), getters, sparse arrays,
cycles, strings or keys with a NUL character or a lone surrogate, the key `__proto__` at any depth
(`key options.hooks.__proto__ is not allowed …`), objects and arrays nested deeper than 64 levels
(the options object is level 1: `options.a.b… nests deeper than 64 levels`), and more than 64 KiB
of compact JSON. `defineComponent({ optionKeys })` also rejects unknown top-level keys.

**Options are not secrets.** They are stored with the deployment in clear, listed by the engine's
admin routes, and inlined in the component's bundle. Pass an API key or a password through an
environment variable the component reads at run time, never as an option.

**What is sent.** For each component, in config order, the CLI:

1. reads `vitral.component.json` and checks `name` (a lowercase letter, then lowercase letters or
   digits, up to 32, not `app`), `package`, `version` (non-empty, no spaces) and `mode` (`library`
   or `isolated`); the engine validates the rest and answers `invalid_manifest` with the reason.
   Two components with the same `name` are an error before anything is sent;
2. checks its installation options (see above);
3. bundles its server entry into its own script with the same rules as the app (see
   [Bundling](#bundling): relative imports only, an IIFE, no source maps), with
   `__VITRAL_OPTIONS__` replaced by its options, errors prefixed with `component "<name>":`;
4. sends it as `{"name": "<name>", "js": "<bundle>", "manifest": {…the manifest as read…}}`, plus
   `"options": {…}` when the project passed any (a component installed as `members()` has no
   `options` key, so its unit is exactly as before).

The app unit is last and never has a manifest or options:

```json
{ "units": [
  { "name": "orgs", "js": "<bundle>", "manifest": { "name": "orgs", "package": "@vitral-dev/orgs", "version": "1.0.0", "mode": "library" },
    "options": { "hooks": { "sendInvitation": "mail:sendInvitation" } } },
  { "name": "app", "js": "<bundle>" }
] }
```

In `vitral dev`, a component's bundle is reused across app saves while its package, manifest,
options and source files are unchanged; a change of options (a `vitral.config.ts` save) rebundles it.

The 2 MiB limit applies to the JS of all units together and is checked before sending. The access
lint covers the project's own scenes, not component packages. When the engine refuses the
components (`component_load_error`: a declaration outside a namespace, a name two units declare, a
missing required variable, …; `invalid_manifest`), the error is printed like any other engine
error, with each finding naming the unit. See
[admin.md](../docs/operations/admin.md#components) for the engine's rules.

## Access lint

In push mode the engine never sees your source files, so the CLI runs the access lint on them
before every `dev` deploy, `deploy` and `codegen`. `src/lint.ts` is a port of the engine's
`src/access_lint.rs` (`check_source`), a text heuristic. It flags, at file level:

- a public `query`, `mutation` or `httpAction` without an `access` key (what
  `VITRAL_ACCESS=enforce` rejects);
- a public `action` (use `internalAction`);
- a `query` or `mutation` with `access: { custom: … }`, `tenantId` in its inline `args`, and no
  `requireMember` or access helper from the same file, unless it carries
  `// vitral:public — reason`;
- a `vitral:public` or `vitral:access-helper` marker without a reason (8+ letters or digits).

Findings are printed as `warning: file:line: kind "name": message` and never block a deploy, like
the engine's start-up lint. There is no `--strict` flag. The engine still enforces `access` when it
loads the bundle (in `enforce` a missing `access` is a 400).

Gaps compared with the engine binary's `vitral access check [dir] [--strict]`, which still covers
raw sources:

- no `access` suggestions and no `--strict` exit code;
- no check for file-level names repeated across files (bundling scopes each file, so that is no
  longer a load error here);
- the same blind spots as the Rust heuristic: definitions that are not at file level, definition
  objects that are not literals or carry a `...spread`, `args` from a variable, helpers in another
  file, methods or `const f = () => …` helpers, and a marker above `export default query(…)`.

## Development

```sh
cd cli
bun install --frozen-lockfile
bun test                          # no engine or Postgres needed
./node_modules/.bin/tsc -p tsconfig.json
bun run build                     # dist/vitral.js (Node 22+), dist/config.js + config.d.ts
```

`bun test` runs the engine tools, the MCP server (in process and as a spawned `bun src/main.ts mcp
start`) and the parity checks against a fake engine (`test/fake-engine.ts`). One file,
`test/tools.integration.test.ts`, runs them against the real engine: it needs
`target/debug/vitral` (`cargo build`) and Postgres (`VITRAL_TEST_PG=postgres://user:pass@host:port`,
as the client's tests), and skips itself without either. The `rust` CI job runs it.

`scripts/sdk/pack.sh` packs the tarball and runs it from a fresh project (see
[scripts/sdk/README.md](../scripts/sdk/README.md)). Nothing is published.
