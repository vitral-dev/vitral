# Admin API: keys, data-browser keys, export, external writes, and development deploy

`/admin/keys`, `/admin/admin-keys` and `/admin/export` do over HTTP what `vitral keys`, `vitral admin-keys` and `vitral export` do today, against the engine that is already running. They are generic: they work the same for anyone who self-hosts. `/admin/external-write` is the [beta](external-writes.md) way to announce writes made directly in Postgres. `/admin/deploy`, `/admin/codegen`, `/admin/functions` and `/admin/components` are the development hot reload (see [Development deploy](#development-deploy) and [Components](#components)).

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

A `vak_` key is not a server key. It lives in `admin_keys`, not `api_keys`, so it never passes `POST /api/query` or `POST /api/mutation`, and a `vtk_` never passes `/admin/data/*`. The text is `vak_` plus 32 bytes from the system RNG, in hex. The table stores the SHA-256 and a short prefix (the `vak_` mark plus the first 8 hex characters). Scopes are exactly one of `data:read`, `data:write`, or `auth:admin` (one per key; a console that needs both holds two keys). `data:read` and `data:write` may call the document read routes; only `data:write` writes, and only with `VITRAL_DATA_BROWSER_WRITES` on. `auth:admin` may call `/admin/auth/*` and the redacted Data Browser view (`_auth.users`, `_auth.sessions`), and never writes documents. None of them may call `/admin/env`, `/admin/logs`, `/admin/keys`, `/admin/admin-keys`, `/admin/sql-readers`, `/admin/export`, `/admin/external-write`, `/admin/deploy`, `/admin/codegen`, `/admin/functions` or `/admin/components`. A database created before the `auth:admin` scope has a check that admits only the two data scopes; the engine widens `admin_keys_scopes_ok` at startup (it drops and re-adds that named check only when its definition does not mention `auth:admin`). The routes call `adminkeys::list`, `adminkeys::create` and `adminkeys::revoke`, the same functions the CLI uses. Only the admin token can call them.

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

## External writes (beta)

`POST /admin/external-write` tells the engine that rows of a document table changed in a way it did
not see (a write made with the triggers disabled, a restore, a migration), so live queries re-run
and the index, search and vector entries are rebuilt. Same auth as the rest of this page (admin token
only, 401 otherwise; a `vak_` is not accepted). It needs `VITRAL_EXTERNAL_WRITES` on: with it off the
route answers **409**.

| route | what it does |
|---|---|
| `POST /admin/external-write` | Body `{"table": "...", "tenantId"?: "...", "ids"?: ["..."], "rebuild"?: true}` (up to 1 MiB). 200 `{"commit": <id>, "scope": "rows" \| "tenant" \| "table"}`. 400 for an invalid body (a reserved `table`, more than 1000 `ids`, `ids` with `tenantId: "*"`), 409 with the feature off, 413, 503 if the commit lost a deadlock three times |

`tenantId` is a tenant or `*` (the default: every tenant of the table); `ids` needs a tenant;
`rebuild` is on unless `false`. The request, the scopes and when to use it are in
[external-writes.md](external-writes.md#telling-the-engine-about-a-change-it-did-not-see). A writer
that is in a transaction on the database can make the same announcement with the SQL function
`vitral_ext_hint`, without the admin token; the operator grants it
([external-writes.md](external-writes.md#in-the-writers-own-transaction)).

```bash
curl -sS -H "Authorization: Bearer $VITRAL_ADMIN_TOKEN" \
  -d '{"table":"orders","tenantId":"acme"}' https://<deployment>/admin/external-write
```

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
  as the `app` unit alone with its `js`. A stored list with components loads them like a deploy
  does (see [Components](#components)). A stored list this engine cannot load (a manifest a
  newer engine accepted, a component rule that no longer holds, such as a required variable that
  was unset) boots with no functions and a `lastError`, like a bundle that no longer evaluates.

### `POST /admin/deploy`

Body: a list of **units**, each a name and a script (up to 8 MiB of JSON):

```json
{ "units": [{ "name": "app", "js": "<bundle>" }] }
```

With components, each component is one more unit with its manifest and, optionally, its install
`options` (see [Components](#components)):

```json
{ "units": [
  { "name": "orgs", "js": "<bundle>",
    "manifest": { "name": "orgs", "package": "@vitral-dev/orgs", "version": "1.0.0", "mode": "library" },
    "options": { "hooks": { "sendInvitation": "mail:sendInvitation" } } },
  { "name": "app", "js": "<bundle>" }
] }
```

The rules:

- `units` is required and must be an array. An empty array is **400** `bad_request`.
- Each unit is an object with a string `name` and a string `js`; anything else is **400**
  `bad_request`. Other properties of a unit (besides `manifest` and `options`) are ignored and not
  stored.
- Exactly one unit is named `app` (the project's own scenes) and it has no `manifest` and no
  `options`, not even `null`. A missing `app` unit, a second one, a manifest or options on it, or
  the same unit name twice is **400** `bad_request`.
- Every other unit is a component: its name is a valid component name (otherwise **400**
  `bad_request`) and it carries a `manifest` object that passes the manifest rules (otherwise
  **400** `invalid_manifest`). Its `options`, if present, must be a JSON object of at most 64 KiB
  of compact JSON, with the same NUL and integer rules as a manifest (otherwise **400**
  `bad_request`; see [Options and hooks](#options-and-hooks)). Nothing is evaluated or stored in
  any of these cases, and they do not count as a failed deploy.
- The `app` unit may also carry `"node": { "js": "<ES module>" }`: the files that start with
  `"use node"`, bundled for Node (see [Node actions](../node-actions.md)). The module is up to 4 MiB
  and has no NUL character (otherwise **400** `bad_request`); no other unit may carry one. The engine
  loads it in a Node worker and registers what it exports as public actions that run on Node;
  what the request says about the exports is not read. A module that does not load, whose export
  has the name of another function, or whose action declares an invalid `access` is **400**
  `invalid_bundle`. On an engine without Node (`VITRAL_NODE` unset) the deploy, and the
  `POST /admin/codegen` dry run, is refused with **409** `node_runtime_unavailable` and nothing
  changes. The module is stored once, by its SHA-256 (`node_artifacts`), and the bundle refers to it.
- A body with top-level `js` (`{"js": "<bundle>"}`) is refused with **400** `bad_request` and a
  message that names the new shape. There is no fallback for it.

The `js` of all units together is up to 2 MiB (otherwise **413** `bundle_too_large`). Each is
plain JavaScript in the shape the engine evaluates: the same calls as a scene file (`query(…)`,
`mutation(…)`, `defineTable(…)`, `index(…)`, `cronJobs()…`). The app unit alone runs as one
script with one global scope; with components each unit runs in its own block (see below).
TypeScript syntax and `import` are not accepted; the CLI bundles and strips types before it
pushes.

The bundle hash (`sha256` in the answers and in `scene_bundles`) is the SHA-256, lowercase hex, of
a canonical encoding of the units list: compact JSON (no whitespace) of the array in order, each
unit an object with its keys in lexicographic order (`js` and `name` for the app; `js`,
`manifest`, `name` and, only when the unit has them, `options` for a component), strings escaped
as `JSON.stringify` writes them. The manifest and the options are encoded with their object keys
sorted at every level; integers are written as `JSON.stringify` writes them. For the app unit
alone that is `[{"js":"<bundle>","name":"app"}]`. It covers every unit, every manifest and every
unit's options, so adding a component, a new manifest version, or binding a hook to another
function changes it even when the app JS does not. The row also keeps the app unit's script in `js`.

What the engine does, in order:

1. Evaluates the bundle into a fresh registry, with the same checks as start-up: the component
   rules (see [Components](#components)), registration, `access` (a warning in `warn`, an error
   in `enforce`), and cron declarations. If anything fails the answer is **400**
   (`component_load_error` for a component rule, `invalid_bundle` for anything else) with the
   error, and nothing changed: the old code, registry, indexes, subscriptions, stored bundles and
   the `components` table stay as they were. Both count as a failed deploy (`lastError`).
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
built from the registry that was just applied (no second engine is started); they cover every
unit, components included. Errors have the shape `{"error": "…", "code": "…"}`; a failure to
store the bundle is **500** `store_failed` and leaves the old code running.

| code | status | when |
|---|---|---|
| `bad_request` | 400 | the body or the units list is malformed, including a unit's `options` (see the rules above) |
| `invalid_manifest` | 400 | a component's manifest does not pass the manifest rules |
| `bundle_too_large` | 413 | the body or the JS of all units is over its limit |
| `push_mode_required` | 409 | the engine runs in `dir` mode |
| `deploy_in_progress` | 409 | another deploy is running |
| `node_runtime_unavailable` | 409 | the app unit carries a `"use node"` module and the engine runs without Node (`VITRAL_NODE`) |
| `node_runtime_busy` | 503 | no Node worker was free in time to read the `"use node"` module; nothing changed, retry |
| `component_load_error` | 400 | a component load-time rule failed; the message names the unit, the declaration and the rule |
| `invalid_bundle` | 400 | evaluation, registration, `access` or cron validation failed |
| `reconcile_failed` | 400 | search or index reconciliation failed |
| `store_failed` | 500 | the bundle could not be stored |

```bash
jq -Rs '{units: [{name: "app", js: .}]}' bundle.js | curl -sS -X POST -H "Authorization: Bearer $VITRAL_ADMIN_TOKEN" \
  -H "Content-Type: application/json" --data-binary @- http://127.0.0.1:8787/admin/deploy
```

### `POST /admin/codegen`

A dry run of `POST /admin/deploy` for the types: the npm CLI's `vitral codegen` calls it to type
the **local** sources without deploying them. Same auth, same browser rule (**403**), same push-mode
rule (**409** `push_mode_required` in `dir` mode), same body (`{"units": [{"name": "app", "js":
"<bundle>"}, …components]}`, with the same unit and manifest rules, and a body with top-level
`js` refused) and limits (**413** `bundle_too_large`), and the same error shape.

It runs only step 1 of a deploy: the bundle is evaluated into a registry of its own with the
start-up checks (the component rules, registration, `access`, crons). A failure is **400**
`component_load_error` or `invalid_bundle`. It does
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

`unit` is the unit that registered the function: `app`, or the name of the component whose unit
declared it (an `httpAction` route and the function of a `migration(…)` belong to the unit that
declared them). In `dir` mode the scenes of `SCENES_DIR` are the `app` unit, and `sha256` is the
hash of that one-unit list.
`visibility` is `public`, `internal` or `http` (an `httpAction` route, named `http:<METHOD> <path>`).
Each function also has `runtime`: `strict` (the isolates inside the engine), or `node` for an action
exported by a `"use node"` module.
`access` is the declared mode (`member`, `role`, `public`, …) or `null`. `lastError` is the most
recent failed deploy since the last successful one (or a stored bundle that did not load at
start-up); a refused request (wrong mode, a deploy already running) does not count.

## Components

A component is a package that ships its own unit next to the app: its scenes, a manifest
(`vitral.component.json`) and the install `options` the project chose. Components are packaging
and **load-time** checks only. Nothing is enforced at run time: once loaded, a function of any
unit can read and write any table, every unit sees the same `process.env`, the access gate is
unchanged, hook bindings are checked at load but the component still calls the bound name
itself (nothing stops it from calling another one), and `exports` and `load` are stored but not
acted on. To write one, see [components.md](../components.md). Components arrive only through a
push-mode deploy; `SCENES_DIR` is always the `app` unit alone. The npm CLI (`@vitral-dev/cli`)
builds this body from the project's `vitral.config.ts`: one unit per listed component, in config
order, with its `vitral.component.json` as `manifest` and its server entry bundled on its own,
then the `app` unit (see [cli/README.md](../../cli/README.md#components)).

### The manifest

```json
{
  "name": "cf",
  "package": "@example/cf",
  "version": "0.2.0",
  "schemaVersion": 3,
  "mode": "isolated",
  "engine": { "requires": ["components-v1"] },
  "env": [
    { "name": "CF_ENCRYPTION_KEY", "required": true, "secret": true },
    { "name": "CF_PUBLIC_URL" },
    { "pattern": "CF_*_CLIENT_SECRET", "secret": true }
  ],
  "exports": ["cf:trigger", { "name": "cf:fetch", "tenant": "caller" }],
  "load": ["defineAutomation"],
  "hooks": [
    { "name": "onRunFailed", "kind": "internalMutation", "optional": true,
      "args": { "tenantId": "string", "runId": "string", "error": "string?" } }
  ],
  "conflicts": [],
  "tables": { "cf_connections": "hidden" },
  "legacyNames": []
}
```

| key | rule |
|---|---|
| `name` | required; equal to the unit's name. A lowercase letter, then lowercase letters or digits, up to 32 (no `_` or `-`). Not `app`, `auth`, `vitral`, `http`, `migration`, `admin` or `system`. It is the component's **namespace** |
| `package`, `version` | required non-empty strings without spaces |
| `schemaVersion` | optional non-negative integer (stored; migrations between versions are a later change) |
| `mode` | required: `library` or `isolated`. The engine applies the same load-time checks to both |
| `engine.requires` | optional list of capabilities the engine must announce (`GET /admin/components` lists them; today only `components-v1`) |
| `env` | optional list of `{ "name" \| "pattern", "required"?, "secret"? }`. A pattern has exactly one `*`, after its first character. `required` applies only to an exact name |
| `exports` | optional list of function names (a string, or an object with `name`) in the namespace or in `legacyNames` |
| `load` | optional list of names; stored only |
| `hooks` | optional list of hook declarations `{ "name", "kind", "optional"?, "args"? }` (see [Options and hooks](#options-and-hooks)). A list of bare names is `invalid_manifest` |
| `conflicts` | optional list of component names that cannot be installed next to this one |
| `tables` | optional map of table name to `"shared"` (a table outside the prefix that the component declares, such as `members`) or `"hidden"` (one of its own tables; stored only for now) |
| `legacyNames` | optional list of exact function names the component may declare outside `<ns>:` (for example `memberAdd`) |

Other top-level keys are kept in the stored manifest and otherwise ignored; a manifest that needs
the engine to understand something new says so in `engine.requires`. Anywhere in the manifest
(keys and values, known keys or not), a string with the NUL character (`\u0000`) or a number that
is not an integer (`1.5`, `1e2`) is `invalid_manifest`: Postgres cannot store the first, and it
rewrites the second, which would change the bundle hash after a restart. A unit's `js` with NUL
is `bad_request`.

### Options and hooks

A component unit may carry `options`: a JSON object with the project's install choices for that
component (what `orgs({ hooks: { sendInvitation: "mail:sendInvitation" } })` will produce in
`vitral.config.ts`). It is stored with the unit in `scene_bundles.units`, is part of the bundle
hash, and `GET /admin/components` returns it as sent. **Options are not for secrets**: they are
stored in clear and listed to anyone with the admin token. Put a secret in an `env` variable the
manifest declares (`vitral env set`). The engine reads one key of `options`, `hooks`; other keys
are stored and returned only.

A **hook** is a function of the app that the component calls (by scheduling it, or with
`ctx.runMutation`). The manifest declares each one:

| key | rule |
|---|---|
| `name` | required; a letter, then letters, digits or `_`, up to 64; unique in the manifest |
| `kind` | required: `internalAction` or `internalMutation`, the class of the app function. `internalQuery` is `invalid_manifest`: nothing can call an internal query yet, so such a hook could never run |
| `optional` | optional boolean (default `false`): an optional hook may stay unbound |
| `args` | optional map of field name to the type the component sends: `string`, `number`, `boolean` or `any`, with a `?` suffix when the field may be absent or `null`. `any` is any value except `null` |

The install binds each hook in `options.hooks`, a map of hook name to the name of an app function
(`{ "sendInvitation": "mail:sendInvitation" }`). The binding replaces the old pattern of the app
registering a function inside the component's namespace (`orgs:sendInvitation`), which the
namespace rules now reject. `options.hooks` absent or `null` binds nothing (every hook is
unbound). The engine checks bindings at load only: it does not yet hand `options` to the
component's code at run time, nor route a call through the binding. At load (**400**
`component_load_error`, nothing changed):

- every key of `options.hooks` must be a hook the manifest declares (a typo is an error);
- every hook that is not `optional` must be bound (an optional one may be absent or `null`);
- a binding must be a non-empty string naming a function the **app** unit declares: not an
  `httpAction` route, not a migration function, and nothing in a component's namespace, the
  component's own included (its `<ns>:` functions and its `legacyNames`);
- the function must be of the hook's `kind` (an `internalAction` hook cannot be bound to a public
  `action`, an `internalMutation` or an `httpAction`);
- its `args` must accept every call the hook makes, as the engine validates arguments when the
  call is scheduled or run: each field the hook sends must be declared by the function, and its
  validator must accept every value of that type (`v.any()` accepts all; `v.optional(x)` what `x`
  does; a union what one of its members accepts whole; `v.id(…)` refuses `""` and `v.int64()`
  refuses fractions, so neither accepts every `string` / `number`); a field the hook marks with
  `?` must be `v.optional(…)` in the function; and every other argument of the function must be
  `v.optional(…)`, because the hook does not send it.

### Load-time rules

Each unit is evaluated in its own block: components first, in list order, then the app. A
`const`, `let` or `class` stays inside its unit's block (two units may both declare `const LABEL`);
a top-level function declaration is still visible to later blocks, as in one script. The engine
records which unit declared every function, table, index, search and vector index, route, cron
and migration, and rejects the deploy (**400** `component_load_error`, nothing changed) when:

- a component declares something outside its namespace. Functions are `<ns>:<name>` or one of
  its `legacyNames`; tables are `<ns>` or `<ns>_<name>`, or listed as `"shared"`; indexes,
  search and vector indexes and migrations are on those tables; `httpAction` routes are under
  `/http/<ns>/`; crons and migrations are named `<ns>.<name>`;
- two units declare the same function, table, index, route (method and path), cron or migration
  (within one unit the usual rules apply: the same declaration again is fine);
- a unit (the app or another component) declares anything inside a component's namespace,
  including its `"shared"` tables and its `legacyNames`;
- two installed components share a `"shared"` table or a legacy name, or one's is inside the
  other's namespace;
- a component lists another installed component in `conflicts`;
- a `required` variable is not set in the deployment's environment (`VITRAL_ENV_<NAME>` or
  `vitral env set <NAME>`, the same source as `process.env`). The check runs at load; unsetting
  the variable later does not stop a running engine, but the next start or deploy fails. In push
  mode, if the stored bundle stops passing these rules (for example a required variable was
  unset), the next start boots with no functions, the app's included, until it is fixed and
  redeployed;
- `engine.requires` names a capability this engine does not announce;
- a hook is unbound, bound to something that is not an app function of its kind, or bound to a
  function whose `args` do not accept what the hook sends; or `options.hooks` binds a hook the
  manifest does not declare (see [Options and hooks](#options-and-hooks)). These run after the
  namespace rules, so a deploy reports them once the namespaces are clean.

The message lists each finding with the unit, the declaration and the rule, for example
`unit "cf": function "listRuns" is outside its namespace (component functions are named
"cf:<name>" or listed in legacyNames)` or `unit "orgs": hook "sendInvitation" is bound to
"mail:send", whose args do not accept what the hook sends: it requires "orgName", which the hook
does not send`.

### `GET /admin/components`

Same auth as `GET /admin/functions`; works in both modes (in `dir` mode the list is empty).
**200**, `Cache-Control: no-store`:

```json
{
  "components": [{
    "name": "cf", "package": "@example/cf", "version": "0.2.0",
    "schemaVersion": 3, "mode": "isolated", "engineRequires": ["components-v1"],
    "env": [
      { "name": "CF_ENCRYPTION_KEY", "required": true, "secret": true, "set": true },
      { "pattern": "CF_*_CLIENT_SECRET", "required": false, "secret": true, "set": false }
    ],
    "exports": ["cf:trigger"], "load": [], "conflicts": [],
    "hooks": [
      { "name": "onRunFailed", "kind": "internalMutation", "optional": true,
        "args": { "tenantId": "string", "runId": "string", "error": "string?" },
        "target": "alerts:runFailed" }
    ],
    "tables": { "cf_connections": "hidden" }, "legacyNames": [],
    "options": { "hooks": { "onRunFailed": "alerts:runFailed" } },
    "installedAt": "2026-12-01T18:04:05.123+00:00", "updatedAt": "2026-12-01T18:04:05.123+00:00"
  }],
  "capabilities": ["components-v1"]
}
```

The list is the components of the live bundle, in deploy order. Each hook carries the app
function its unit's `options.hooks` binds it to (`target`, `null` for an optional hook left
unbound, including when `options.hooks` is absent or `null`). `options` is the unit's options as
sent, or `null` when the unit had none. `set` says whether the variable exists (for a pattern,
whether any variable matches); values are never returned. `installedAt` and `updatedAt` come from
the `components` table, which a successful deploy rewrites in the same transaction as the stored
bundle: a component keeps its install time across deploys, its update time moves when its
manifest changes (not when only its options change), and a component that leaves the bundle
loses its row. If
that table cannot be read the answer is **500** `{"error": "internal error", "code": "internal"}`.
