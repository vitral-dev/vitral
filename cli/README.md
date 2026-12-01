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
3. `POST /admin/deploy` with the bundle as the `app` unit:
   `{"units": [{"name": "app", "js": "<bundle>"}]}`. A deploy is a list of units and the engine
   stores that list; the engine also accepts component units with their manifests (see
   [admin.md](../docs/operations/admin.md#components)), but the CLI does not install
   components yet and only ever sends the project's scenes as the `app` unit. A body with top-level `js`
   (`{"js": "<bundle>"}`) is refused by the engine.
4. Writes `<generated>/dataModel.d.ts` and `<generated>/api.d.ts` from the answer (creating the
   directory; other files there are left alone).
5. Prints `deployed <sha256 prefix> (N functions)` (the engine's hash of the units list), or the error: file and line for a bundling
   error, HTTP status, `code` and message for an engine error. Exits non-zero on failure.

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
bun run build                     # dist/vitral.js (Node 22+)
```

`scripts/sdk/pack.sh` packs the tarball and runs it from a fresh project (see
[scripts/sdk/README.md](../scripts/sdk/README.md)). Nothing is published.
