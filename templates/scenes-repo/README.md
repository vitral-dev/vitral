# Vitral scenes repo (template)

The starting point for the backend of an application on [Vitral](https://github.com/vitral-dev/vitral).
Copy this folder to a new repository. Your application logic is the TypeScript files in `scenes/`;
a Vitral engine runs them against Postgres and pushes live query results to your clients.

## Start

1. Start a development engine (push mode, local, Postgres 17 with pgvector). The commands are in
   [the skill](.agents/skills/vitral-db/SKILL.md#the-local-loop). Keep its admin token in your shell:
   `export VITRAL_ADMIN_TOKEN=...` and `export VITRAL_URL=http://127.0.0.1:8787`.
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

## For coding agents

Open the repository in Claude Code or Cursor and describe the app ("a booking app with reminders").

| File | For |
|---|---|
| `AGENTS.md` | The rules in short; read by most coding agents |
| `CLAUDE.md` | Imports `AGENTS.md` for Claude Code |
| `.agents/skills/vitral-db/SKILL.md` | The full guide: scene rules, tenants, the local loop, a checklist |
| `.cursor/rules/vitral.mdc` | The same core rules for Cursor, on `scenes/**/*.ts` |
| `.mcp.json`, `.cursor/mcp.json` | Register the engine tools as an MCP server (`vitral mcp start`) |

The MCP files point at a local engine (`http://127.0.0.1:8787`) and read the admin token from your
environment (`VITRAL_ADMIN_TOKEN`); no token is stored in them. Export it before you open the editor.
Edit `VITRAL_URL` in them if your engine is elsewhere. To also offer `run` and `metrics`, add
`VITRAL_KEY` (a server key) and `VITRAL_METRICS_TOKEN` to `env` the same way, as a reference to your
environment, never the value. To leave tools out, add `--disable-tools run,env` to `args`. The CLI
only talks to an engine on this machine unless you opt in with flags; the agent files tell agents not
to add them. The [CLI README](https://github.com/vitral-dev/vitral/blob/main/cli/README.md) lists every tool and the safety rules.

`generated/` (types the CLI writes) and `.env` files are in `.gitignore`.
