# Data browser contract fixtures

Shared JSON for the `/admin/data/*` contract in `docs/operations/data-browser.md`.

Rust loads these files from `src/databrowse.rs`: every `*-request` fixture deserializes into the engine types (`deny_unknown_fields`), and every response fixture round-trips through those types. `writes-*.json` is the write contract. The engine mounts the route. The write core builds this body. The React screen does not call the route (W5).

`@vitral-dev/data-browser` (the parent of this directory) reads the same files. `bun test` in `ui/data-browser` checks the guards. There is no `package.json` in this fixtures directory.

These files are the contract. The routes that serve them are `/admin/data/*`.

`tables-response-redacted.json` and `rows-response-redacted.json` are the redacted view (`_auth.users`, `_auth.sessions`) as an `auth:admin` key sees it: the engine emits `{t:"masked",kind:"email",preview}` cells there. `mask-email.json` pins that `partialEmail` (TypeScript) and `mask_email` (`src/auth_admin.rs`) give the same preview.
