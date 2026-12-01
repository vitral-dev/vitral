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
