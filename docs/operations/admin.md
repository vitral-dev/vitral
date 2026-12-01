# Admin API: keys, data-browser keys, export, and development deploy

`/admin/keys`, `/admin/admin-keys` and `/admin/export` do over HTTP what `vitral keys`, `vitral admin-keys` and `vitral export` do today, against the engine that is already running. They are generic: they work the same for anyone who self-hosts. `/admin/deploy`, `/admin/codegen` and `/admin/functions` are the development hot reload (see [Development deploy](#development-deploy)).

## Auth

The same as `/admin/env` and `/admin/logs` (see [env.md](env.md#admin-api)):

- Without `VITRAL_ADMIN_TOKEN` (or with fewer than 16 characters), the routes do not exist: **404**.
- The public development token `vitral-dev-admin-token-do-not-use` may be used on loopback (`127.0.0.1`, `::1`, `localhost`). If `VITRAL_BIND` is any other address, the engine refuses to start.
- `Authorization: Bearer <VITRAL_ADMIN_TOKEN>`. A token that is missing or does not match is **401** with no body and with `WWW-Authenticate: Bearer`. The SHA-256 hashes are compared in constant time.
- Neither a `vtk_` key, nor a `vak_` data-browser key, nor a JWT is accepted on these routes. A `vak_` is 401 here, including on `/admin/admin-keys`: only `VITRAL_ADMIN_TOKEN` mints, lists, or revokes keys. There is no CORS. `/admin/data/*` is the exception and also accepts a non-revoked `vak_` (see [data-browser.md](data-browser.md)). `/admin/auth/*` accepts the admin token or a `vak_` with `auth:admin` (see [auth-admin.md](auth-admin.md)).
- All other errors have the shape `{"error": "…"}`. A 500 says `internal error`; the cause stays in the engine's stderr.

## Keys

The keys are the usual ones (see [HTTP API](../architecture.md#http-api)): `vtk_` plus 32 bytes from the system RNG in hex. `api_keys` stores the SHA-256 and a short prefix. The routes call `apikeys::list`, `apikeys::create_scoped` and `apikeys::revoke`, the same functions the CLI uses.

| route | what it does |
|---|---|
| `GET /admin/keys` | 200 `{"keys":[{"id","project","name","prefix","tenant","createdAt","revokedAt","lastUsedAt"}]}`, active and revoked, in creation order. `tenant`, `revokedAt` and `lastUsedAt` can be `null`. Never the hash or the key text. `Cache-Control: no-store` |
| `POST /admin/keys` | Body `{"name": "...", "tenant"?: "..."}` (up to 1 MiB). 201 `{"id","name","prefix","key"}` with `Cache-Control: no-store`. `key` is the key text and **is returned this one time only**. With `tenant`, the key only passes `ctx.auth.requireMember` in that tenant (like `vitral keys create NOMBRE --tenant T`) |
| `DELETE /admin/keys/{nameOrId}` | Revokes by id or by the name of the active key and sends `NOTIFY keys_revoked`. 200 with the key as in the list (`revokedAt` set). Revoking again by id does not change the date |

`POST` errors: 400 if the JSON is not valid, if `name` is missing or is not a string, if `tenant` is neither a string nor `null`, or if either one does not match 1–64 of `[A-Za-z0-9_.-]` (`invalid name` (invalid name), `invalid tenant` (invalid tenant)); 409 `an active key with that name already exists` (an active key with that name already exists); 413 if the body exceeds 1 MiB.

`DELETE` errors: 404 `does not exist` (does not exist; also when the name only has keys that are already revoked); 409 `matches one key's id and another key's name` if the text is the id of one key and the active name of another.

Revocation takes effect from the next HTTP request: `POST /api/query` and `POST /api/mutation` check the key every time. A WebSocket opened with that key checks it again on its next `subscribe` or `mutation` (see [Authentication](../architecture.md#authentication)). Once revoked, the name can be used for another key.

```bash
curl -sS -H "Authorization: Bearer $VITRAL_ADMIN_TOKEN" \
  -d '{"name":"first-key"}' https://<deployment>/admin/keys
curl -sS -X DELETE -H "Authorization: Bearer $VITRAL_ADMIN_TOKEN" \
  https://<deployment>/admin/keys/first-key
```

## Data-browser keys

A `vak_` key is not a server key. It lives in `admin_keys`, not `api_keys`, so it never passes `POST /api/query` or `POST /api/mutation`, and a `vtk_` never passes `/admin/data/*`. The text is `vak_` plus 32 bytes from the system RNG, in hex. The table stores the SHA-256 and a short prefix (the `vak_` mark plus the first 8 hex characters). Scopes are exactly one of `data:read`, `data:write`, or `auth:admin` (one per key; a console that needs both holds two keys). `data:read` and `data:write` may call the document read routes; only `data:write` writes, and only with `VITRAL_DATA_BROWSER_WRITES` on. `auth:admin` may call `/admin/auth/*` and the redacted Data Browser view (`_auth.users`, `_auth.sessions`), and never writes documents. None of them may call `/admin/env`, `/admin/logs`, `/admin/keys`, `/admin/admin-keys`, `/admin/sql-readers`, `/admin/export`, `/admin/deploy`, `/admin/codegen` or `/admin/functions`. A database created before the `auth:admin` scope has a check that admits only the two data scopes; the engine widens `admin_keys_scopes_ok` at startup (it drops and re-adds that named check only when its definition does not mention `auth:admin`). The routes call `adminkeys::list`, `adminkeys::create` and `adminkeys::revoke`, the same functions the CLI uses. Only the admin token can call them.

| route | what it does |
|---|---|
| `GET /admin/admin-keys` | 200 `{"adminKeys":[{"id","name","prefix","scopes","createdAt","revokedAt"}]}`, active and revoked, in creation order. `revokedAt` can be `null`. `scopes` is `["data:read"]`, `["data:write"]`, or `["auth:admin"]`. Never the hash or the key text. `Cache-Control: no-store` |
| `POST /admin/admin-keys` | Body `{"name": "...", "scope": "data:read" \| "data:write" \| "auth:admin"}` (up to 1 MiB). 201 `{"id","name","prefix","scopes","key"}` with `Cache-Control: no-store`. `key` is the key text and **is returned this one time only** |
| `DELETE /admin/admin-keys/{nameOrId}` | Revokes by id or by the name of the active key. 200 with the key as in the list (`revokedAt` set), `Cache-Control: no-store`. Revoking again by id does not change the date |

`POST` errors: 400 if the JSON is not valid, if `name` or `scope` is missing or is not a string, if the name is not 1–64 of `[A-Za-z0-9_.-]` (`invalid name` (invalid name)), or if `scope` is not exactly `data:read`, `data:write`, or `auth:admin` (`invalid scope` (invalid scope)); 409 `an active key with that name already exists` (an active key with that name already exists); 413 if the body exceeds 1 MiB.

`DELETE` errors: 404 `does not exist` (does not exist; also when the name only has keys that are already revoked); 409 `matches one key's id and another key's name` if the text is the id of one key and the active name of another.

There is no cache and no `NOTIFY`. Revocation is visible on the next `/admin/data/*` request, without a restart. Once revoked, the name can be used for another key. A missing key, a wrong secret and a revoked key are the same **401** on the data routes: the lookup is by SHA-256 and the digest is compared in constant time.

```bash
curl -sS -H "Authorization: Bearer $VITRAL_ADMIN_TOKEN" \
  -d '{"name":"browser-read","scope":"data:read"}' \
  https://<deployment>/admin/admin-keys
curl -sS -X DELETE -H "Authorization: Bearer $VITRAL_ADMIN_TOKEN" \
  https://<deployment>/admin/admin-keys/browser-read
```

## Export

`GET /admin/export[?tenant=t]` returns the same ZIP as `vitral export <file.zip> [--tenant t]`: `tables/<tabla>.jsonl`, `files.jsonl` (manifest, no blobs or tokens) and `meta.json`, read in a single snapshot. It runs `transfer::export` with the engine that is already running: it does not start another engine with scenes that might not be the deployment's (that would delete indexes those scenes do not declare). An empty `?tenant=` is the same as no `tenant`.

- 200 with `Content-Type: application/zip`, `Cache-Control: no-store`, `Content-Disposition: attachment; filename="vitral-export.zip"` and `Content-Length`.
- One at a time per engine: while one is being built or downloaded, another gets **409** `an export is already in progress` (an export is already in progress).
- The ZIP is built in a temporary file `VITRAL_BACKUP_DIR/.export-<ulid>.zip` (in the image, `/data/backups`; while it is being written, `.export-<ulid>.zip.part`). It is deleted as soon as the download starts: the engine keeps reading it through the open file descriptor. If the build fails or the client disconnects before that, the engine finishes, deletes it and releases the slot. An interrupted download leaves no `.export-*` behind.
- 400 with the same text as `vitral export` if `documents` in that scope has rows whose table name is reserved for the auth area. The zip is not written. See [auth-area.md](auth-area.md), section "Upgrading".
- 500 `internal error` if the database or the disk fails. If the process dies midway, a `.export-*` may be left in `VITRAL_BACKUP_DIR`; it can be deleted by hand with the engine stopped.
- The download size is the size of the ZIP; the engine's memory does not grow with it (it is sent in 64 KiB chunks).

```bash
curl -sS -o export.zip -H "Authorization: Bearer $VITRAL_ADMIN_TOKEN" \
  "https://<deployment>/admin/export?tenant=acme"
```

There is no route for jobs: jobs that are overdue when a deployment is reactivated run as usual.

## Development deploy

`POST /admin/deploy` replaces the scene code of a running engine without a restart. It is the
engine side of the development loop: the npm developer CLI (`@vitral-dev/cli`, `vitral dev`;
see [cli/README.md](../../cli/README.md)) bundles the scene files and pushes the result here on
every save. It is **for development only**: index reconciliation
drops the indexes the new code no longer declares and rebuilds the ones that changed, with no plan
and no confirmation. A production deployment keeps `SCENES_DIR` and a restart.

Auth is the same as every route on this page (admin token only, 401 otherwise). A request that
looks like it comes from a browser (`Origin`, `Sec-Fetch-Mode: cors` or `navigate`, or a
`Sec-Fetch-Site` other than `none`) is **403**.

### Push mode

Deploys need an engine started with `VITRAL_SCENES_SOURCE=push`. The default, `dir`, loads the
`.ts` files of `SCENES_DIR` at start-up as always, and answers `POST /admin/deploy` with **409**
`{"error": "deploy requires push mode: …", "code": "push_mode_required"}`.

In push mode the scene code comes from the `scene_bundles` table:

- At start-up the engine loads the latest applied bundle. With none it starts with no functions.
  If the stored bundle no longer loads (for example `VITRAL_ACCESS` became `enforce`), it starts
  with no functions too, prints the error, and reports it in `GET /admin/functions` as `lastError`,
  so a fixed bundle can still be pushed.
- `auth.config.json` and `limits.json` still come from `SCENES_DIR`, read at start-up. A deploy
  does not reload them.
- Only bundles that passed validation and reconciliation are stored. The last 50 are kept.
  There is no rollback route yet.
- The stored artifact is the **list of units** the deploy sent (`scene_bundles.units`, see
  below), not only the script. A row written before that column existed has no units and loads
  as the `app` unit alone with its `js`. A stored list this engine cannot load (for example one
  with a component, written by a newer engine) boots with no functions and a `lastError`, like a
  bundle that no longer evaluates.

### `POST /admin/deploy`

Body: a list of **units**, each a name and a script (up to 8 MiB of JSON):

```json
{ "units": [{ "name": "app", "js": "<bundle>" }] }
```

Exactly one unit is accepted today, the project's own scenes, named `app`. Components (other
units) are not supported yet; the list shape exists so that adding them later does not change
the route, the stored bundles, or the CLI. The rules:

- `units` is required and must be an array. An empty array is **400** `bad_request`.
- Each unit is an object with a string `name` and a string `js`; anything else is **400**
  `bad_request`. Other properties of a unit are ignored and not stored.
- A unit not named `app`, or more than one unit, is **400** `components_unsupported`
  (`… components are not supported yet …`). Nothing is evaluated or stored.
- A body with top-level `js` (`{"js": "<bundle>"}`) is refused with **400** `bad_request` and a
  message that names the new shape. There is no fallback for it.

The `app` unit's `js` is up to 2 MiB (otherwise **413** `bundle_too_large`). It is plain
JavaScript in the shape the engine evaluates: the same calls as a scene file (`query(…)`,
`mutation(…)`, `defineTable(…)`, `index(…)`, `cronJobs()…`), in one script with one global scope.
TypeScript syntax and `import` are not accepted; the CLI bundles and strips types before it
pushes.

The bundle hash (`sha256` in the answers and in `scene_bundles`) is the SHA-256, lowercase hex, of
a canonical encoding of the units list: compact JSON (no whitespace) of the array in order, each
unit an object with exactly the keys `js` and `name` in that order, strings escaped as
`JSON.stringify` writes them. For the app unit alone that is `[{"js":"<bundle>","name":"app"}]`.
It covers every unit, so a second unit will change it even when the app JS does not. The row also
keeps the app unit's script in `js`, which is what the engine runs.

What the engine does, in order:

1. Evaluates the bundle into a fresh registry, with the same checks as start-up: registration,
   `access` (a warning in `warn`, an error in `enforce`), and cron declarations. If anything fails
   the answer is **400** `invalid_bundle` with the error, and nothing changed: the old code,
   registry, indexes and subscriptions stay as they were.
2. Pauses new mutations (from clients, jobs, actions and auth hooks). Mutations already running
   finish first. Queries keep running. Data-browser writes and `vitral import` do not run scene
   code and are not paused.
3. Reconciles search and indexes for the new code (existing documents are indexed now), stores
   the units, and swaps the scene code and the registry together. Then mutations resume, and a
   mutation that waited is checked against the new registry. A reconcile failure is **400**
   `reconcile_failed`: the old code keeps running, but search rows or index entries may already
   be partly reconciled for the new code until the next deploy.
4. Re-runs every open subscription with the new code (scheduled right after the swap):
   subscribers get the new result on the same socket, without reconnecting. A subscription to a
   function that the deploy made internal or removed receives the same
   `function not registered: <name>` error a new call would, not a further result.
5. Updates the read-only SQL views (if they fail, the deploy still counts; see `warnings`) and,
   on an engine that runs jobs, the `crons` table.

The deploy runs in a task of its own: if the client disconnects or times out, the deploy still
finishes (or fails and records `lastError`); check `GET /admin/functions` for the outcome.

One deploy at a time per engine: another one meanwhile is **409** `deploy_in_progress`. Jobs that
name a function the new code no longer has fail with
`function not registered (removed by a deploy or a restart with other scenes): <name>` and are
retried a bounded number of times (the next deploy may bring the function back).

**200**, `Cache-Control: no-store`:

```json
{
  "sha256": "<hex of the canonical units list>",
  "appliedAt": "2026-12-01T18:04:05.123+00:00",
  "dataModel": "// Generated by `vitral codegen`. Do not edit.\n…",
  "api": "// Generated by `vitral codegen`. Do not edit.\n…",
  "warnings": [],
  "functions": [{ "name": "listNotes", "unit": "app", "kind": "query", "visibility": "public", "access": "public" }],
  "tables": ["notes"]
}
```

`dataModel` and `api` are the texts `vitral codegen` writes to `dataModel.d.ts` and `api.d.ts`,
built from the registry that was just applied (no second engine is started). Errors have the shape
`{"error": "…", "code": "…"}`; a failure to store the bundle is **500** `store_failed` and leaves
the old code running.

```bash
jq -Rs '{units: [{name: "app", js: .}]}' bundle.js | curl -sS -X POST -H "Authorization: Bearer $VITRAL_ADMIN_TOKEN" \
  -H "Content-Type: application/json" --data-binary @- http://127.0.0.1:8787/admin/deploy
```

### `POST /admin/codegen`

A dry run of `POST /admin/deploy` for the types: the npm CLI's `vitral codegen` calls it to type
the **local** sources without deploying them. Same auth, same browser rule (**403**), same push-mode
rule (**409** `push_mode_required` in `dir` mode), same body (`{"units": [{"name": "app", "js":
"<bundle>"}]}`, with the same unit rules: `components_unsupported` for anything but the one `app`
unit, and a body with top-level `js` refused) and limits (**413** `bundle_too_large`), and the same
error shape.

It runs only step 1 of a deploy: the bundle is evaluated into a registry of its own with the
start-up checks (registration, `access`, crons). A failure is **400** `invalid_bundle`. It does
**not** store the bundle, swap the code, pause writes, reconcile search or indexes, re-run
subscriptions, or touch `GET /admin/functions` (a failed dry run is not a `lastError`), and it
does not wait for or block a deploy. **200**, `Cache-Control: no-store`, with what a deploy would
answer except `appliedAt`:

```json
{
  "sha256": "<hex of the canonical units list>",
  "dataModel": "// Generated by `vitral codegen`. Do not edit.\n…",
  "api": "// Generated by `vitral codegen`. Do not edit.\n…",
  "warnings": [],
  "functions": [{ "name": "listNotes", "unit": "app", "kind": "query", "visibility": "public", "access": "public" }],
  "tables": ["notes"]
}
```

Two different commands are called `vitral codegen`. The **npm** one (`@vitral-dev/cli`) is the
safe one for developers: it bundles the local files and calls this route on an engine that is
already running; it never reads `DATABASE_URL` or starts anything. The engine binary's
`vitral codegen <dir>` (with `DATABASE_URL` and `SCENES_DIR`) boots a full engine against that
database to read the registry, and a boot reconciles indexes and search for the scenes it loads:
do not point it at a database whose deployment runs other scenes.

### `GET /admin/functions`

The live registry and the deploy status. It works in both modes (in `dir` mode `appliedAt` and
`lastError` stay `null`). `dataModel` and `api` are generated from the live registry (handy to
inspect what runs; `vitral codegen` types the local sources through `POST /admin/codegen`
instead). **200**, `Cache-Control: no-store`:

```json
{
  "source": "push",
  "sha256": "<hex of the live units list>",
  "appliedAt": "2026-12-01T18:04:05.123+00:00",
  "deployInProgress": false,
  "lastError": { "message": "…", "sha256": "<hex of the rejected units list>", "at": "…" },
  "dataModel": "// Generated by `vitral codegen`. Do not edit.\n…",
  "api": "// Generated by `vitral codegen`. Do not edit.\n…",
  "functions": [{ "name": "addNote", "unit": "app", "kind": "mutation", "visibility": "public", "access": "public" }],
  "tables": ["notes"]
}
```

`unit` is the unit that registered the function (always `app` today; in `dir` mode the scenes
of `SCENES_DIR` are the `app` unit too, and `sha256` is the hash of that one-unit list).
`visibility` is `public`, `internal` or `http` (an `httpAction` route, named `http:<METHOD> <path>`).
`access` is the declared mode (`member`, `role`, `public`, …) or `null`. `lastError` is the most
recent failed deploy since the last successful one (or a stored bundle that did not load at
start-up); a refused request (wrong mode, a deploy already running) does not count.
