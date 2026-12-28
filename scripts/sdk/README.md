# SDK build and tarball check

Builds the four MIT client packages, the MIT developer CLI and the MIT members component (plus
the orgs component inside `@vitral-dev/orgs`), and checks their tarballs.
**These scripts publish nothing.** The one package meant for npm is the developer CLI,
`@vitral-dev/cli` (`0.1.0`, `publishConfig.access: public`), and a person publishes it by hand: there
is no publish job and no npm token in this repository. Every other package here (the four client
packages and the members component) stays `private: true` and `version: 0.0.0` (npm refuses to
publish a private package).

| Package | Folder | Entries |
|---|---|---|
| `@vitral-dev/client` | `client/` | `.`, `./react`, `./http` |
| `@vitral-dev/orgs` | `client/orgs/` | `.`, `./component` (the orgs component, installed through `vitral.config.ts`) |
| `@vitral-dev/auth` | `client/auth/` | `.`, `./react`, `./server` |
| `@vitral-dev/auth-ui` | `ui/auth-ui/` | `./core`, `./react`, `./vitral`, `./better-auth`, `./orgs`, `./messages/*`, `./styles/*` |
| `@vitral-dev/cli` | `cli/` | the `vitral` bin (`dev`, `deploy`, `codegen`; see [cli/README.md](../../cli/README.md)) |
| `@vitral-dev/members` | `components/members/` | `./component` (installed through `vitral.config.ts`) |

`ui/data-browser` is not part of this: it stays under AGPL-3.0-only and is not packed with the MIT SDK.

```sh
scripts/sdk/pack.sh                       # build, pack, install the tarballs in a temp project, check
OUT=/tmp/sdk-tarballs scripts/sdk/pack.sh # keep the tarballs there
cd scripts/sdk && bun install --frozen-lockfile && bun build.ts   # only build each package's dist/
```

- `build.ts`: per package, `Bun.build` (ESM, one file per entry plus shared chunks in
  `dist/chunks/`) and `tsc --emitDeclarationOnly` (`.d.ts`). `react`, `react-dom` and the sibling
  `@vitral-dev/*` packages stay bare imports: they are peers. Entries whose source starts with
  `"use client"` keep it. It fails if an `exports` target was not built.
- `pack.sh`: checks every manifest (the client packages and the members component: private, `0.0.0`,
  MIT, no `publishConfig`, no publish scripts, a `LICENSE`; the CLI: name `@vitral-dev/cli`,
  `0.1.0`, not private, `publishConfig.access` `public`, MIT, no publish scripts, `bin`, `files` and
  `repository` as expected, a `LICENSE`), runs the build, `npm pack`s each package, fails if a tarball ships sources or tests,
  then installs the four tarballs with React into a fresh project under `$TMPDIR`, runs `tsc --noEmit`
  over `consumer/check.ts` (every entry, `skipLibCheck` off) and imports every entry with plain
  Node ESM (`consumer/smoke.mjs`). CI runs it in the `client` job.
- The CLI is an executable, not a library, so it does not go through `build.ts`: `pack.sh` runs
  `cli/build.ts` (`bun install --frozen-lockfile && bun run build`, one `dist/vitral.js` for Node 22+),
  packs it, checks the tarball holds `dist/vitral.js`, `LICENSE` and no sources or tests, and
  installs it alone (with its pinned `esbuild`, MCP SDK and `zod` dependencies) into a second fresh
  project. There it runs `vitral --help`, `vitral --version` (`0.1.0`) and `vitral codegen` over a
  two-file scene against a port where nothing listens: the bundle must build and the run must stop
  at "cannot reach the engine". It also runs `vitral status --json` against that port (it reports
  the engine as unreachable) and `vitral mcp start`, which must answer the MCP handshake on stdio
  and list its tools. No engine and no Postgres are started.
- The members component is not built by `build.ts` either: `pack.sh` runs
  `components/members/build.ts`, which generates `server.ts` as a byte-for-byte copy of
  `scenes/members.ts`. It packs the component, checks the tarball holds exactly `component.js`,
  `component.d.ts`, `vitral.component.json`, `server.ts`, `LICENSE`, `README.md` and
  `package.json`, and that its `server.ts` is identical to `scenes/members.ts`. It installs the
  tarball next to the CLI in the second project, runs `tsc` over a `vitral.config.ts` that lists
  `members()`, and runs `vitral codegen` with that config: the factory must load under Node, the
  server entry must bundle, and the run must stop at "cannot reach the engine".
- The orgs component lives in `@vitral-dev/orgs` (its `./component` entry). `pack.sh` runs
  `client/orgs/build-component.ts`, which generates `client/orgs/server.ts` as a byte-for-byte
  copy of `scenes/orgs/orgs.ts`, before packing; `server.ts` is the one `.ts` source that tarball
  may ship, and it must be identical to `scenes/orgs/orgs.ts`. The tarball must also hold
  `component.js`, `component.d.ts` and `vitral.component.json`. The second project installs it
  (with `@vitral-dev/client`, its peer), runs `tsc` over a `vitral.config.ts` that lists
  `orgs({ hooks: { sendInvitation: "mail:sendInvitation" } })`, and runs `vitral codegen` with it,
  up to "cannot reach the engine". `@vitral-dev/cli` is an optional peer of `@vitral-dev/orgs`.

Inside the repo nothing changes for the sources: tests still import them directly. `ui/auth-ui` and `client/` resolve the sibling package names to their sources through
`paths` in their `tsconfig.json`.

Limits of this first cut:

- The `.d.ts` keep extensionless relative imports: they resolve with `moduleResolution: "Bundler"`
  (Vite, Next, Bun), not yet with `node16`/`nodenext`.
- The error protocol (codes instead of message text) is not changed here.
- Not yet checked: a new Vite app outside the repo running `useQuery` against a local engine.

The client packages and the members component stay at version `0.0.0` and depend on each other at
exactly that version. They are licensed under MIT and live under the `@vitral-dev/` scope. This
repository does not publish them to npm (there is no release job; each of them is `private: true`).
The CLI is versioned on its own (`0.1.0`, in `cli/package.json` and `cli/src/version.ts`, which a
test keeps equal). It is the only package here that `npm publish` accepts. Check the tarball with
`pack.sh` first, then publish from `cli/` by hand with `npm publish`. Do not use the unscoped names
`vitral` or `create-vitral` on npm: they belong to someone else.
