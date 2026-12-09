# @vitral-dev/data-browser

Read-only data browser for Vitral. The package is the screen and the contract. It does not import a host app, a framework, or a design system. Each app binds its own components through slots.

## Entries

- `./core` is the TypeScript contract: request and response types, filter checks, URL state, display helpers, masks, capabilities, and CSV. It has no dependencies. Import it without React.
- `./react` is `DataBrowser`, the read layout, plus `Grid`, `JsonViewer`, `FilterBar`, `TableRail`, and `Inspector`. The grid is wrapped so a later swap does not rewrite the screen.
- `./styles.css` maps `react-data-grid` onto shadcn semantic variables (`--background`, `--foreground`, `--muted`, `--border`, `--ring`, `--card`, `--accent`, `--destructive`, `--input`, `--font-mono`). No raw colors. An app imports this next to its own theme.
- `./messages/*` is English and Spanish. Spanish uses tú. Pass `messages` and `locale` into `DataBrowser`.

`react-data-grid` is the only runtime dependency, pinned at `7.0.0-beta.63`. It needs React 19.2. `react` and `react-dom` are optional peers at `^19.2` (`peerDependenciesMeta`), so a core-only import does not install them. An app that renders `DataBrowser` needs both. Dev dependencies install React 19.2.4 for tests.

Core details:

- **Capabilities.** `deriveCapabilities` turns the catalog plus app context (who can write, the deployment editing switch, protected names such as `members`, undeclared tables) into per-table `canRead`, `canEdit`, `canInsert`, and `canDelete`. `capabilities.writes` is true only when the engine reports the write switch on. Older engines omit `capabilities` and `access`, and the result stays view-only. `WRITES_BACKED_BY_ENGINE` is true because `POST …/writes` is mounted. Writes are on only when the catalog and the app context both allow them. Mode is not URL state. The React screen renders write controls only when the app passes `writeAdapter` and `modeAvailable` is true.
- **Mask.** Field names that match the v1 regex (password, secret, token, api_key, private_key, otp, totp, ssn, cvv), including lowercase compounds such as `passwordhash`, become `••••`. Metric suffixes (`tokenCount`, `tokensUsed`) and the words `compass`, `passport`, and `tokenizer` stay visible. Emails, by name (`email`, `correo`) or by value shape, become `j•••@d•••.com`. System columns `id`, `tenantId`, and `table` are not masked by value. `maskJson` walks nested objects and arrays, including `_doc` and jsonb fields. `maskPage` and `maskRowResponse` are what the console server will apply before it responds. The engine emits `{t:"masked",kind:"email"}` cells itself only for the `redacted` tables `_auth.users` and `_auth.sessions` (`auth:admin` keys); `adapter.reveal` maps to `POST /admin/data/tables/_auth.users/reveal`, which the engine audits before it returns the address. `partialEmail` and the engine's `mask_email` share `contract/fixtures/mask-email.json`. Copy and CSV keep the mask. Phone, CURP, RFC, and card patterns stay behind `OPT_IN_NAME_PATTERNS`, off unless a caller passes them.
- **URL.** `table`, `sort`, `f`, `tenant`, `row`, `size`, `tab` (`data`, `schema`, `activity`), and `pane` (`fields`, `json`). `size` is the page size. Garbage is dropped. Mode and pending changes are never written.

The React screen stays view-only until the app passes `writeAdapter`. Mode and pending edits are never written to the URL. See [Write UI](#write-ui).

## Write core

`./core` is the write tray. It does not call `fetch` and it does not render controls. W5 consumes it.

- **Pending.** `reducePending` is a pure reducer: set field, unset field, replace document (Edit as JSON), insert, duplicate, delete, local undo, redo, and discard. One entry per table and id. An edit of an existing row waits until `hydrate` stored a `GET …/rows/{id}` document with `version` ≥ 1. Hydration sits outside the ⌘Z stack. `id` and `tenantId` are immutable. Vector fields are not editable. Undeclared tables are delete-only. Protected, hidden, read-only, and redacted tables accept nothing. A no-op edit collapses. A selection over 500 deletes is refused whole.
- **Numbers.** The tray keeps decimal strings. The body sends JSON numbers (`wireNumber`). `int64` is a JSON integer in ±(2^53−1), the engine's `V::Int64` cap (`expected int64` for a string or anything larger). `number` is a JSON number (`expected number` for a string) and is sent only when the decimal round-trips through IEEE-754, so `1.50` becomes `1.5` and `9007199254740993` is refused. A value is numeric only when hydration recorded it in `decimals`. A stored string and a stored number are different edits, even when their text matches, and undo does not turn a stored string into a number because the catalog kind says so.
- **Masks.** A secret or email field, and any top-level field whose value contains a `•` or a secret or email key at any depth, can be replaced without revealing the previous value. Hydration drops that value unless the caller lists the field in `revealed`. Edit as JSON, duplicate, and undo then follow those masked-field rules, so the mask text is not written back. The review diff is `•••• → ••••` on both sides (`formatFieldDiff`). The new value is still what the write sends.
- **Batch.** `toWriteBatch` splits the tray per table. `patch` sends `expectedVersion`, `set`, and `unset`. `insert` has no `id`; `tenantId` is required and comes from the active scope. `delete` sends `expectedVersion` when the row was hydrated. `replace` is only Edit as JSON and is refused on a vector table. More than 500 ops, or a body over 1 MiB, fails the whole Apply.
- **Confirm.** `confirmChanges` is the production / OSS matrix. Production deletes ask the user to type each table name. OSS deletes confirm with the count. Any delete includes `write.deleteUndoOff`. More than 25 deletes also warn that session undo cannot cover them.
- **Conflicts.** `DataBrowserWriteAdapter.writes(table, batch, { undoOf })` is the app's call. `undoOf` is not a field of the JSON body. `interpretWrite` maps `version_conflict` to one document (your diff versus a refetch), `schema_violation` to a field, `conflict_retry` to a safe retry, and `writes_disabled` / `read_only_key` / `protected_table` to `downgradeCapabilities`. `commit_pending` means the change may already be visible. `internal` is an unknown outcome. Neither is a blind retry. `reapplyOnTop` bumps `expectedVersion` to the conflict's current version only after a refetch has stored that same version. Until then it refuses with `needs_hydration`.
- **Undo.** After Apply, `planUndo` builds a compensating batch whose `expectedVersion` is the version the write returned. The hydrated before stays in memory and is never written to `localStorage`. Reloading drops it. A patch or replace is restored only when `before.version` equals the `expectedVersion` that write sent. Otherwise those fields are unrestored (`*`) and the stale before is not written. Undo of an insert is a delete of the id the engine assigned. Undo of a delete does not re-insert that id: `validate_insert` rejects a document that contains `id`, and a new id would break references. That undo stays off (`ENGINE_ACCEPTS_INSERT_ID`). The engine still stores `undo_of` as null until it reads the side-channel value.

## Adapter

The app implements `DataBrowserAdapter`: `tables`, `rows`, `row`, `count`, and optional `reveal`. Throw `DataBrowserRequestError` with an engine `code`. The Spanish engine message is not shown. The UI translates the code.

```tsx
import { DataBrowser, htmlDataBrowserUI } from "@vitral-dev/data-browser/react";
import "@vitral-dev/data-browser/styles.css";
import en from "@vitral-dev/data-browser/messages/en.json";

<DataBrowser
  adapter={adapter}
  ui={htmlDataBrowserUI}
  messages={en}
  locale="en"
  url={search}
  onUrlChange={(params, history) => {
    const next = `?${params.toString()}`;
    if (history === "push") historyPush(next);
    else historyReplace(next);
  }}
/>
```

`htmlDataBrowserUI` is a reference made of plain elements. A console passes its own slots (`Button`, `Input`, `Select`, `Popover`, `Sheet`, `Panel`, `Badge`, `Tooltip`, `Skeleton`, `DropdownMenu`, `Kbd`, `Tray`, `ModeSwitch`, `Dialog`, `Textarea`, `Checkbox`). `Badge` variants include `environment` and `mode`. The write slots use the same semantic CSS variables as the rest of the screen.

## Write UI

Pass `writeAdapter` (`DataBrowserWriteAdapter`) to let the screen edit. Without it, the header stays on the read-only badge even when the catalog says `capabilities.writes`. With it, the view/edit switch appears only when `deriveCapabilities` reports `modeAvailable`. View is the default. The switch is not stored in the URL. After 15 minutes without a pointer or key event (`editIdleMs`), edit mode returns to view and keeps the pending tray.

```tsx
<DataBrowser
  adapter={adapter}
  writeAdapter={{
    writes: (table, batch, options) => postWrites(table, batch, options?.undoOf),
    audit: (query) => getAudit(query),
  }}
  writeEnvironment="production"
  ui={htmlDataBrowserUI}
  messages={en}
  locale="en"
  url={search}
  capabilitiesContext={{ userCanWrite: true, editingEnabled: true }}
  onUrlChange={(params, history) => {
    const next = `?${params.toString()}`;
    if (history === "push") historyPush(next);
    else historyReplace(next);
  }}
/>
```

`writeEnvironment` defaults to `"production"`. Production deletes ask the user to type the table name. `"oss"` confirms deletes with the count. Nothing is sent until Apply. One document with no deletes applies from the tray. Several documents, or any delete, open the review dialog. The dialog says a browser write does not run app functions, and a delete does not remove files. Any delete also says the document cannot be put back with the same id.

Inline editors cover top-level scalars in the grid (one-line string, decimal `number` / `int64`, boolean, literal select, id text). The inspector Fields form edits the same row. Editors and Edit as JSON read a number only from `decimals`; a string `"5"` stays a string. "Edit as JSON" is a plain textarea: invalid JSON stays in the dialog, and a vector table (or `vectorTables`) disables it. A secret or email field, and any top-level field whose value contains a `•` or a secret or email key at any depth, is masked. Hydration drops that value unless it was revealed. Edit as JSON stays closed until those fields are revealed. Duplicate and undo do not write the mask text back. A masked field can still be replaced from the form without revealing the previous value.

A 409 `version_conflict` (`DataBrowserWriteError` with the response body) shows your change against the refetched row. Apply on top calls `row()` again, hydrates at `currentVersion`, then resends with `expectedVersion` set to that version. The session undo's before is that hydration. Until the refetch is stored, reapply refuses. Discard yours drops that document. Esc closes the dialog and leaves the tray. After a successful Apply, "Undo last apply" sends the compensating batch from the write core, with `undoOf` beside the body. That stack is memory only. Delete undo stays disabled because the engine rejects an insert that contains `id`.

`audit` is optional. The Activity tab lists field names, ids, versions, the commit, and the actor. It does not render values. Omit `audit` and the tab keeps its empty placeholder.

`literals` (`${table}.${column}`) supplies select options the catalog does not send yet. `vectorTables` marks tables that cannot be replaced as JSON.

The URL codec is `encodeUrlState` / `decodeUrlState` from `./core`. Filter edits replace history. Changing the table pushes. The cursor is not stored.

## Tests

From this directory, install the pinned lockfile and then run the suite:

```sh
bun install --frozen-lockfile
bun test
```

The core tests do not need a browser. The React tests use happy-dom through the Bun preload in `bunfig.toml`.

## License

AGPL-3.0-only
