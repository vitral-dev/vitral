# CLI reference

## CLI

The same binary is the CLI: with no arguments it serves; with arguments it runs a command. Every
command except `env keygen` needs `DATABASE_URL`.

| command | what it does |
|---|---|
| `vitral` | Start the server (HTTP + WebSocket on `PORT`). |
| `vitral keys create <name> [--tenant T]` | Create a server key (name: 1–64 of `A-Z a-z 0-9 - _ .`). Prints the key once. Only its SHA-256 is stored, in the internal `api_keys` table (scenes cannot read it). |
| `vitral keys list` | `id`, `name`, `prefix`, `tenant` (`*` = whole project), `created`, `revoked`. Never the hash. |
| `vitral keys revoke <name-or-id>` | Revoke a key; open sockets are told through `NOTIFY keys_revoked`. |
| `vitral admin-keys create <name> --scope data:read\|data:write` | Create a data-browser key (`vak_` plus 32 bytes from the system RNG, in hex). Name: 1–64 of `A-Z a-z 0-9 - _ .`. Scope is exactly `data:read` or `data:write`. Prints the secret once. Only its SHA-256 is stored, in the internal `admin_keys` table (not `api_keys`; scenes cannot read it). |
| `vitral admin-keys list` | `id`, `name`, `prefix`, `scopes`, `created`, `revoked`. Never the hash or the secret. |
| `vitral admin-keys revoke <name-or-id>` | Revoke a data-browser key. The next `/admin/data/*` request with that key is rejected, without a restart. |
| `vitral env list \| get NAME \| set NAME [VALUE] \| unset NAME \| keygen` | Scene environment variables ([env.md](operations/env.md)). |
| `vitral auth rotate-key` | Retire the current native ES256 signing key and print the new `kid`. Needs `DATABASE_URL` and `VITRAL_MASTER_KEY`. The previous public key stays in the JWKS for the overlap. Does not revoke sessions ([auth-area.md](operations/auth-area.md)). |
| `vitral auth rotate-key --emergency` | For a compromised signing key: delete every signing key with no overlap, create a new one, and revoke **every session of every user**, in one transaction. Running engines need no restart. Prints the new `kid` ([auth-area.md](operations/auth-area.md#a-compromised-signing-key)). |
| `vitral logs [--function NAME] [--tenant ID] [--level L] [--since 2h] [--limit N] [--follow] [--json]` | Function logs ([logs.md](operations/logs.md)). |
| `vitral backup run \| list \| verify <name\|path\|latest> [--restore-into URL] \| restore <name\|path\|latest> [--from-s3] --yes` | Backups ([backups.md](operations/backups.md)); also `--dir PATH` and `--no-s3`. |
| `vitral migrate run <name> [--dry-run]` | Run a scene `migration(name, { table, batch, handler })` in batches (default 100, max 1000), one mutation per batch, with the cursor in `migrations`; resumes where it stopped. `--dry-run` writes nothing. |
| `vitral migrate status` | `name`, `table`, processed, changed, `done`/`pending`. |
| `vitral export <file.zip> [--tenant t]` | `tables/<table>.jsonl`, `files.jsonl` (manifest, no bytes or tokens) and `meta.json`, read from a single snapshot. Fails, and names the tables, if document rows use a reserved auth name ([auth-area.md](operations/auth-area.md)). |
| `vitral import <file.zip> [--table t] [--replace\|--append] [--tenant t]` | Validates the whole zip, then writes through the mutation path (schema, indexes, search) in batches of 500 documents, each in its own transaction. Not atomic: rerunning the same command with the same zip resumes from `import_progress`. `--append` is the default; with both flags, the last one wins. The tenant scope is `--tenant`, or else the `tenant` in the zip's `meta.json` (written by `export --tenant`); a `--tenant` that differs from it is rejected. `--replace` first deletes, in each imported table, the existing documents (only the scoped tenant's when there is a scope, even without `--tenant`). With a scope, the zip is rejected if any document's `tenantId` is not exactly that tenant, including a document with no `tenantId`. A reserved auth table name rejects the whole zip, even with `--table` of another table. |
| `vitral codegen <dir>` | Load the scenes (`SCENES_DIR`) and write `dataModel.d.ts` and `api.d.ts` into `<dir>`. |
| `vitral sql readers create <name> [--tenant T]... [--ip CIDR]... [--connections N]` | Create a read-only Postgres login for BI tools (Metabase, Looker Studio, Power BI). It sees one view per `defineTable` table, plus `_documents`, in schema `vitral_read`, only for its tenants, and nothing else. Prints the password once ([sql-read.md](operations/sql-read.md)). |
| `vitral sql readers list \| revoke <name>` | List readers (`*` = all tenants) or revoke one (it stops seeing rows at once and its role is dropped). |
| `vitral sql readers allow <name> [--ip CIDR]...` | Networks the SQL door lets this reader in from (none: closed). |

## Developer CLI and MCP server

The table above is the engine's **operations** CLI: the binary that serves, and it talks to the
database. `cli/` (`@vitral-dev/cli`, see [cli/README.md](../cli/README.md)) is a different program
that is also called `vitral`. It talks to a running engine over HTTP with the admin token, never
reads `DATABASE_URL`, and is published to npm as `@vitral-dev/cli` (`npm i -D @vitral-dev/cli`, then
`./node_modules/.bin/vitral`; or `npx -y @vitral-dev/cli`). Use the scoped name: the unscoped `vitral`
on npm is a different, third-party package. Besides
`vitral dev`, `vitral deploy` and `vitral codegen` (which push and type your scenes; the
`vitral codegen <dir>` above boots a whole engine instead) it has one set of tools to inspect an
engine, offered three ways: as subcommands, as an MCP server (`vitral mcp start`, stdio), and as
agent skills ([skills/](../skills/README.md)).

| Developer CLI command | Engine request | Credential |
|---|---|---|
| `vitral status` | `GET /health`, `GET /admin/functions`, `GET /admin/components` | admin token |
| `vitral tables [table]` | `GET /admin/data/tables` | admin token |
| `vitral data <table> [--limit N] [--cursor C]` | `POST /admin/data/tables/{table}/rows` | admin token |
| `vitral query <table> [--filter col:op[:value]] [--sort col[:dir]] [--count mode]` | `POST …/rows`, `POST …/count` | admin token |
| `vitral functions` | `GET /admin/functions` | admin token |
| `vitral run <function> [--args JSON]` | `POST /api/query`, `POST /api/mutation` | server key (`VITRAL_KEY`) and admin token |
| `vitral logs [--function] [--tenant] [--level] [--since] [--limit] [--after] [--follow]` | `GET /admin/logs` (`?follow=1` for `--follow`) | admin token |
| `vitral metrics` | `GET /metrics` | metrics token (`VITRAL_METRICS_TOKEN`) |
| `vitral env list`, `vitral env get <name>`, `vitral env set <name> <value\|->`, `vitral env remove <name>` | `GET /admin/env`, `GET\|PUT\|DELETE /admin/env/{name}` | admin token |
| `vitral keys list` | `GET /admin/keys` | admin token |
| `vitral keys create <name> [--tenant T]` (opt-in) | `POST /admin/keys` | admin token |
| `vitral keys revoke <name-or-id>` (opt-in) | `DELETE /admin/keys/{name-or-id}` | admin token |
| `vitral mcp start` | all of the above, as MCP tools | the same |

The vocabulary matches the operations CLI where the admin routes allow it: `vitral logs` takes
`--function`, `--tenant`, `--level`, `--since`, `--limit` and `--follow` (which has no short flag:
`-f` is `--function`), and `vitral env unset` is an alias of `vitral env remove`. Differences: the
developer CLI masks environment values, lists keys without their prefix, and offers `keys create`
and `keys revoke` (server keys, `vtk_`) only when `VITRAL_ALLOW_KEY_MANAGEMENT=1` (or `true`) is set,
or `--allow-key-management` is passed. Without it they are not listed by the MCP server and the CLI
refuses them. `keys create` returns the key once and never shows it again; `keys revoke` cannot be
undone. Data-browser keys (`vitral admin-keys`) stay with the operations CLI.

`vitral logs --follow` prints the last `--limit` lines (or, with `--after`, the first `--limit` lines
after that id), then each new one as it arrives. Lines appear about 2 s after they are written: while
following, the engine sends only rows older than 2 s so none is skipped. It runs until Ctrl-C,
until the engine closes the stream, or until stdout is a closed pipe (all exit 0). With `--json` it
prints one JSON object per line. An error from the engine mid-stream or a dropped connection exits 1.
It is for a terminal: the MCP server's `logs` tool refuses `follow: true` (a tool call must return);
over MCP, call `logs` again with `after` set to the last `lastId`.

Safety defaults, the same on every entry point: an engine that is not on this machine (URL host not
`localhost` or a loopback address) is blocked unless `--dangerously-allow-remote-engine`; on such an
engine the tools that return application data (`data`, `query`, `run`, `logs`) also need
`--allow-remote-data`; environment values are masked unless `--reveal-env-values` on a local engine;
`--disable-tools a,b` turns tools off; key creation and revocation are off unless
`VITRAL_ALLOW_KEY_MANAGEMENT` is exactly `1` or `true` (any case) or `--allow-key-management` is passed. Tokens, keys and environment values never appear in output (except with `--reveal-env-values` on a local engine; a value shorter than 8 characters is not scrubbed from results and errors).
See [cli/README.md](../cli/README.md#safety).
