# @vitral-dev/cli

The Vitral **developer** CLI: it watches your scene files, bundles them, pushes them to a
development engine, and writes the generated types. MIT licensed. Not published to npm yet
(`private`, `0.0.0`).

```sh
vitral dev       # deploy once, then again on every save
vitral deploy    # lint, bundle, deploy once, write the types
vitral codegen   # lint, bundle, ask the engine for the types (dry run), write them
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
npx vitral dev            # npm
bunx vitral dev           # bun
./node_modules/.bin/vitral dev
```

## Requirements

- Node 22 or newer (or Bun). `esbuild` is the only dependency.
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

`scripts/sdk/pack.sh` packs the tarball and runs it from a fresh project (see
[scripts/sdk/README.md](../scripts/sdk/README.md)). Nothing is published.
