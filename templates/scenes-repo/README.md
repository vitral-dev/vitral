# Vitral scenes repo (template)

The starting point for the backend of an application on [Vitral](https://github.com/vitral-dev/vitral).
Copy this folder to a new repository. Your application logic is the TypeScript files in `scenes/`;
a Vitral engine runs them against Postgres and pushes live query results to your clients.

## Start

1. Start a development engine (push mode, local, Postgres 17 with pgvector). The commands are in
   [the skill](.agents/skills/vitral-db/SKILL.md#the-local-loop). Keep its admin token in your shell:
   `export VITRAL_ADMIN_TOKEN=...` and `export VITRAL_URL=http://127.0.0.1:8787`. If 8787 is taken, publish
   another port and set `VITRAL_URL` to it. Without Docker, the skill shows how to run an engine binary
   built from the Vitral repository (`VITRAL_BIND` is a host; the port is `PORT`).
2. Push the scenes, and again on every save:

   ```sh
   npx -y @vitral-dev/cli@0.1.0 dev
   ```

   (`@vitral-dev/cli` is the developer CLI; the unscoped `vitral` on npm is a different package.)
3. Replace `scenes/hello.ts` with your own scenes. Keep `scenes/members.ts`: it creates the `members`
   table that `access: "member"` reads. It is a copy of the engine's members scene; if you
   adopt the engine's `scenes/orgs/orgs.ts` (invitations) or install the members component, delete it.
4. For real users to sign in, configure the engine's auth (`auth.config.json` for an external
   provider, or native auth). See the [auth doc](https://github.com/vitral-dev/vitral/blob/main/docs/operations/auth-area.md).
   With native auth, a front end that has a server should use the
   [HttpOnly cookie proxy](https://github.com/vitral-dev/vitral/blob/main/client/auth/README.md#apps-with-a-server-httponly-cookie-proxy);
   `web/` is a static SPA (`web/README.md`, "Sign real users in").

## Front end

`web/` is a small Vite, React and TypeScript app for the same engine: one screen that lists and adds notes
with the functions of `scenes/hello.ts`, as a live query. `web/README.md` has the steps (a development
identity for the local engine, then `bun run dev` or `npm run dev`) and the rule that no server key or admin
token ever goes into browser code. Its client library is a copy in `web/vendor/vitral-client/` until
`@vitral-dev/client` is published to npm.

## For coding agents

Open the repository in Claude Code or Cursor and describe the app ("a booking app with reminders").

| File | For |
|---|---|
| `AGENTS.md` | The rules in short; read by most coding agents |
| `CLAUDE.md` | Imports `AGENTS.md` for Claude Code |
| `.agents/skills/vitral-db/SKILL.md` | The full guide: scene rules, tenants, the local loop, the front end, a checklist |
| `.agents/skills/vitral-tenant-review/SKILL.md` | What an agent runs before it finishes: a review of `scenes/` for tenant leaks, plus the checks below |
| `.cursor/rules/vitral.mdc` | The same core rules for Cursor, on `scenes/**/*.ts` |
| `.mcp.json`, `.cursor/mcp.json` | Register the engine tools as an MCP server (`vitral mcp start`) |

The MCP files point at a local engine and read the admin token from your environment
(`VITRAL_ADMIN_TOKEN`); no token is stored in them. Export it before you open the editor. `.mcp.json`
(Claude Code) uses your `VITRAL_URL` and falls back to `http://127.0.0.1:8787`. `.cursor/mcp.json` keeps the
literal `http://127.0.0.1:8787`: edit it if your engine is on another port. Either way, run `status` and
check that its engine line is your URL, the admin token is accepted and the deployed line is your last deploy before you trust the MCP. To also offer `run` and `metrics`, add
`VITRAL_KEY` (a server key) and `VITRAL_METRICS_TOKEN` to `env` the same way, as a reference to your
environment, never the value. To leave tools out, add `--disable-tools run,env` to `args`. The CLI
only talks to an engine on this machine unless you opt in with flags; the agent files tell agents not
to add them. The [CLI README](https://github.com/vitral-dev/vitral/blob/main/cli/README.md) lists every tool and the safety rules.

`generated/` (types the CLI writes) and `.env` files are in `.gitignore`.

## Checks

The workflow `.github/workflows/check.yml` runs on every push and pull request. It has `contents: read`
and uses no secrets. Make the three jobs required checks in your repository's branch protection. Each
one also runs locally.

| Job | Fails when | Run it locally |
|---|---|---|
| `keys` | a file holds something shaped like a Vitral credential: a server key (`vtk_...`), a data-browser key (`vak_...`), a JWT, a private JWK, or `VITRAL_ADMIN_TOKEN`, `VITRAL_KEY` or another engine credential variable set to a literal value | `node scripts/check-secrets.mjs` |
| `access` | a public `query`, `mutation` or `action` has no `access` | the `docker run` below |
| `neighbor` | tenant `a` can call a function with `tenantId: "b"` and succeed | `node scripts/neighbor-test.mjs` |

**`keys`.** Plain Node, no dependencies. It scans the files git tracks or would add, so `.env` files that
`.gitignore` covers are left alone. A reference such as `${VITRAL_ADMIN_TOKEN}` and the engine's public
development token pass; a line that carries `vitral-secrets:allow` and a reason is skipped. It prints
`file:line` and the kind of finding, never the value. The CLI writes no credentials file: it reads
`VITRAL_URL`, `VITRAL_ADMIN_TOKEN` and `VITRAL_KEY` from the environment.

**`access`.** The engine's `access check /scenes --strict`, run from the public engine image
(`ghcr.io/vitral-dev/vitral:0.1.0`) against a throwaway Postgres service. The developer CLI's lint (it runs in
`deploy`, `dev` and `codegen`) only warns, so it cannot block a pull request; the engine's check can. It
applies the engine's schema to the database it is given, so point it at a development database. With the
containers of the skill's local loop running:

```sh
docker run --rm --network vitral-dev -e DATABASE_URL=postgres://vitral:vitral@vitral-pg:5432/vitral \
  -v "$PWD/scenes:/scenes:ro" ghcr.io/vitral-dev/vitral:0.1.0 access check /scenes --strict
```

Without Docker, run the engine binary built from the Vitral repository against that database, from this
repository so that `"$PWD/scenes"` is your scenes (the developer CLI has no `access check`):

```sh
DATABASE_URL=postgres://… <path-to-vitral-checkout>/target/release/vitral access check "$PWD/scenes" --strict
```

**`neighbor`.** `scripts/neighbor-test.mjs` (Node 22, no dependencies) lists the engine's public functions
(`GET /admin/functions`, what `functions` shows), mints a server key scoped to tenant `a` with the admin
token (`POST /admin/keys`, like `vitral keys create NAME --tenant a`), calls every query and mutation
that has a `tenantId` argument with `tenantId: "b"`, and revokes the key. A call that succeeds is a leak
and fails the run. Against an engine on this machine, with `VITRAL_URL` and `VITRAL_ADMIN_TOKEN` set:

```sh
node scripts/neighbor-test.mjs [--tenant-a a] [--tenant-b b] [--allow publicPage,otherName]
```

A key scoped to `a` passes `access: "member"` and `"server"` for `a` only, so for those the engine's own
check must refuse `b`; it passes `{ public }` and `{ custom }` for any tenant, so for those the handler
must refuse (this is where a forgotten tenant check shows). The script reports as **not covered**, and
does not call: the modes `"admin"`, `{ role }`, `"self"`, `"user"` and `"project"` (a tenant key never
passes them, so a call would prove nothing; testing them needs a user identity), actions (they can reach
outside the engine), functions with no `tenantId` argument, and functions whose arguments it cannot build
from their types. `access: { member: { role } }` is listed with the label `"member"`, but a key scoped to `a` is refused by it for every tenant, so it shows as refused although the call proves nothing; the listing does not tell the two apart. If every call it makes is inconclusive it fails rather than passes. A refused
mutation rolls back and writes nothing for `b`; the arguments are dummies, so a handler that fails on
them before it checks the tenant looks refused. A function that is public on purpose goes in `--allow`.
`neighbor` in CI starts the engine image with the repo's `scenes/` and a token made for the job.
