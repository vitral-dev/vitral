# Writes made directly in Postgres (experimental, off by default)

> **Experimental.** This is a spike: it is off unless you opt in, it has known gaps (see "What it
> does not do"), and its behavior may change. With `VITRAL_EXTERNAL_WRITES` unset the engine behaves
> exactly as before: nothing is installed and nothing changes for writers or readers.

A live query normally re-runs when a Vitral mutation commits. A row of `documents` written some
other way (psql, a worker, an import script) writes no change record, so a running subscription
keeps showing the old result. With this feature on, such writes to the tables you name are recorded
too, and the subscriptions that read them re-run.

The capture uses triggers on `documents` in the same Postgres. It is not logical replication and does
not read the WAL.

It covers **rows of `documents`**, which is where every scene table lives. It does not cover
physical tables you created yourself next to Vitral (a scene cannot read those).

## Turn it on

```sh
VITRAL_EXTERNAL_WRITES=orders,imports_*   # these tables
VITRAL_EXTERNAL_WRITES='*'                # every table that is not reserved
```

Names are document table names (`table_name`); `*` is a wildcard. The `_auth` tables and the other
reserved names are never captured. The other variables are in
[docs/configuration.md](../configuration.md#writes-made-directly-in-postgres-experimental).

At start-up, when the feature is on, the engine installs (or upgrades) a few objects in its own
schema, under an advisory lock so that two engines starting together do not collide:

- two staging tables (`ext_pending`, `ext_mark`), unlogged and empty outside a transaction, and a
  one-row table (`ext_reconcile_state`) that remembers how far the rebuild of derived data got
  (see [Indexes, search and vectors](#indexes-search-and-vectors));
- SQL functions, and four statement-level triggers on `documents` (insert, update, delete,
  truncate; all `ENABLE ALWAYS`) plus one deferred constraint trigger on `ext_mark`;
- two columns on `commits` (`origin`, `wide`), added with constant defaults when the schema is
  applied, whether or not the feature is on.

The engine's database role must own `documents`. The DDL runs under a short `lock_timeout` and
retries, so it does not stall engine writes behind a long transaction. The installed version is
fingerprinted (allowlist, caps, function bodies and privileges), so a boot with the same settings
runs no DDL, and an upgrade of the capture code is applied at the next start.

Before any trigger exists, the install checks that the SQL key used for locking equals the
engine's (`tenant_key`). On a mismatch it refuses to start and rolls the install back: on a first
install nothing is left installed, and on an upgrade (the fingerprint changed) the previous install
stays in place and keeps running as it was. The check also runs at every start when nothing needs installing: if it fails
because the keys differ, the capture objects are removed and the engine refuses to start. If the
check cannot run (a connection error, a missing function), the engine refuses to start too but
leaves the objects installed.

**Privileges.** The capture functions run as the owner (`SECURITY DEFINER`), so they are
hardened: each one pins `search_path = pg_catalog, <schema>, pg_temp` (the session's temporary
schema is searched last) and names its tables with the schema, so a writer that creates `TEMP`
tables or functions called `ext_pending`, `ext_mark`, `commits` and so on cannot make the owner
write into them or run their triggers. `EXECUTE` is revoked from `PUBLIC` on every `vitral_*`
function the install creates, so a role that can reach the schema cannot call the staging function
(it would write `commits` and take the engine's advisory locks as the owner). The trigger functions
cannot be called as functions at all (`trigger functions can only be called as triggers`); the
revoke on them is belt and braces. A writer needs only DML on `documents`: no grant on the staging
tables or the functions.

No role other than the engine's (and the schema's owner) may hold `CREATE` on the engine's schema:
the functions have that schema on their `search_path`, so a role that can create objects there
could add an overload that runs as the engine role. At start-up, with the feature on, the engine
checks the schema's privileges and **refuses to start** if `PUBLIC` or another role has `CREATE`,
naming the holders; an existing install is left in place. Run `REVOKE CREATE ON SCHEMA <schema>
FROM PUBLIC` (and from those roles). A new PostgreSQL 15+ cluster does not grant `PUBLIC` `CREATE`
on `public`, but a cluster upgraded from PostgreSQL 14 or older keeps it: revoke it before enabling.
Two limits of that check: it runs **at start-up only**, so a `GRANT CREATE` made while the engine is
running is not seen until the next start (and while a refused start waits for the revoke, the kept
install's functions are still exposed); and the schema's owner is trusted **together with the
members of the owner role** (on PostgreSQL 15+ the owner of `public` is `pg_database_owner`, whose
member is the database owner), because they can create objects there anyway.

Turn it off by unsetting the variable (or `off`): the next start drops the triggers and functions.
The staging tables, the two `commits` columns and the `ext_reconcile_state` table stay. Turning it
back on after more than 20 hours off therefore rebuilds the derived entries of every table (see
*Restarts* below), because the table remembers when the last pass ended. If the objects are owned by a role other
than the engine's (for example after `pg_restore --no-owner` run by another role) and the engine
may not drop them, the engine logs a warning and **starts anyway**: the leftover triggers keep
capturing until someone drops the `vitral_*` triggers and functions as their owner (or restores
the ownership), and the engine retries at every start. With the feature on, the same situation
means the install cannot replace the functions and the engine refuses to start.

**Order of rollout.** Upgrade every engine first, then enable. Disable first, then downgrade. An
older engine does not know the new kinds of change record and would re-run too little.

## What is captured

| Write | Recorded as |
|---|---|
| `INSERT`, `UPDATE`, `DELETE`, `COPY ... FROM`, `MERGE`, `INSERT ... ON CONFLICT` on a listed table | One change per row (with the row before and after, long values trimmed as for engine commits) if the statement touches at most `VITRAL_EXT_STMT_ROW_CAP` rows, otherwise one coarse change per (table, tenant). |
| `UPDATE` that changes `tenant_id` | Both tenants. |
| A row whose `tenant_id` column is empty, or differs from `data->>'tenantId'` (old or new row) | A table-wide change for that table. |
| `TRUNCATE documents` | A global change: every subscription of every table re-runs, whatever the allowlist. |
| A transaction over `VITRAL_EXT_TXN_ROW_CAP` rows | Collapsed to coarse changes at COMMIT. |
| A transaction over `VITRAL_EXT_TENANT_CAP` tenants | Table-wide. |

Everything a transaction does is written at COMMIT as **one** row of `commits` (`origin = 'ext'`),
inside the writer's transaction. A rolled-back transaction records nothing. The engine numbers
that row like any other commit and re-runs the subscriptions that read the affected rows.

A coarse change re-runs every subscription that read that table for that tenant, and also every
read that did not record a tenant (a `get` without a tenant that found nothing, for example): it
over-invalidates, it never misses. A table-wide change re-runs every subscription that read the
table, for every tenant (and may arrive late: see [Table-wide changes arrive
late](#table-wide-changes-arrive-late)). Re-runs always execute under the subscriber's own identity and `access`
rules; the change itself is never sent to a client.

The engine's own writes are not captured again: its sessions carry `application_name`
`vitral-engine` (set when the feature is on) and the trigger returns at once for any name that
starts with `vitral-engine`, and as a second layer the COMMIT-time step discards what it staged if
the same transaction already wrote an engine commit. (A session that merely uses that application
name hides its writes; it is a convention, not a security boundary.)

## Indexes, search and vectors

The engine's own writes maintain `index_entries` (for `withIndex`), `search_index` and `vectors`.
A raw write does not, so with the feature on a background task of the engine rebuilds them for the
rows external commits changed. It always reads the row **as it is now** (never the change record,
which has long values trimmed), under the same row lock an engine write takes, so it cannot
overwrite a newer engine write with an older state and always ends at the latest row.

- **What is rebuilt.** For every document an `origin = 'ext'` commit (or an `ext-hint` one, from
  [the admin route](#telling-the-engine-about-a-change-it-did-not-see)) lists: its index keys, its
  search text and its vectors, for the tables that declare an index, a `searchIndex` or a
  `vectorIndex`. A row that no longer exists loses its entries. Tables that declare none are not
  touched. Work is done in short transactions of at most 100 documents, sorted by table and id.
- **Coarse changes.** A statement over `VITRAL_EXT_STMT_ROW_CAP`, a transaction over the row cap, a
  tenant mismatch and `TRUNCATE` list no rows. The task then walks that table's documents (or only
  that tenant's) by id in batches of 100 and deletes the entries whose document is gone, in
  bounded statements. `TRUNCATE` and a commit the engine cannot decode rebuild every table that
  declares something. The cost is proportional to the table, not to the statement: a writer that
  keeps committing coarse changes to a big table keeps this task busy.
- **When readers see it.** The external commit re-runs subscribers as soon as it is numbered, but
  the entries may not be there yet. Each batch therefore also writes one commit of its own
  (`origin = 'ext-reconcile'`), in the same transaction as the entries, with one coarse change per
  table and tenant it touched; subscribers of that table and tenant re-run again, against the new
  entries. So an index, search or vector subscriber can see **one result from stale entries**
  between the two commits and then converges. Reads by id, `where` lists and tenant lists are right
  from the first re-run. The extra commit takes the same advisory locks an engine commit takes, so a
  mutation that read an index before a per-document batch and commits after it conflicts and runs
  again. A table rebuild writes its commit only at its last step, so it conflicts only there. While a
  coarse rebuild of a big table is in progress, an index read can see a table that is only partly
  rebuilt; its last step re-runs the subscribers.
- **Tenants.** Every tenant a change names is announced, so a row moved from one tenant to another
  re-runs the subscribers of both.
- **Expected delay.** The sequencer's tick (up to about a second) to number the external commit,
  then the task is woken by that numbering (it also polls every second), then one batch. Typically
  a second or two end to end; a large transaction takes as long as its batches. `/metrics` has
  `ext_reconcile_lag` (a histogram: from the external commit being written to its documents being
  up to date).
- **Rows the engine would refuse.** A raw write can store what an engine write would reject. An
  invalid vector (wrong dimension, not numbers, missing, or out of range for `halfvec`) gets **no
  `vectors` row** (the old one is removed, so a search never finds a stale vector); the rest of that
  document (index keys, search text, other vectors) is still synced, the batch goes on, and the
  document is counted in `ext_reconcile_invalid_docs` and logged. If the database refuses a
  document's entries for another reason (text too long for a `tsvector`, for example) the batch is
  tried again with each document alone, and that document's entries are all removed and counted the
  same way. The row itself stays in `documents`. Only an error about the document (a data exception
  or a size limit) is handled like this; a timeout, a lost connection or any other error stops the
  pass without moving the cursor, and it is tried again later. If another error that the database
  attributes to the statement (a trigger that fails, for example) hits the same document, each
  failed pass is counted in a row of `ext_reconcile_skipped` (table, id, attempts, last error),
  which exists from the first failure, and logged. Environmental errors are never counted: no
  SQLSTATE (a lost connection), or class 08 (connection), 53 (resources), 55 (for example `55P03`
  lock not available), 57 (for example `57014` statement timeout, a shutdown) or 40 (rollback).
  They stop the pass and it is retried, as before. A document is quarantined when `attempts` reaches
  5 (`VITRAL_EXT_QUARANTINE_AFTER`; filter the table by `attempts >= 5`). Then the cursor moves on,
  so one bad row cannot hold back the others, and its derived entries are left as they were
  (nothing is cleared). A quarantined document is still tried by a later commit that names it and
  by every table rebuild (the one after a gap included), and it cannot fail them; a sync that
  succeeds removes its row from `ext_reconcile_skipped`. If the document then fails with an error
  about its content, its entries are cleared and it is counted as invalid, like any other. To make
  the reconciler forget a document (or all of them) by hand, run
  `DELETE FROM ext_reconcile_skipped [WHERE table_name = '…' AND id = '…']` and write the row again.
  The count starts from 0: until the document is quarantined again, each failure on it stops the
  pass and holds the cursor, and the document is not tried again until a commit names it or a
  table rebuild reaches it.
  `ext_reconcile_quarantined` is a counter of this process only: after a restart it starts at 0 and
  the table is the source of truth.
- **Restarts.** The task stores the number of the last external commit it handled
  (`ext_reconcile_state`) and resumes from it; at start-up it catches up. The work is idempotent, so
  a crash only repeats some of it. If it has not completed a pass for 20 hours (the engine keeps
  commit records for 24 hours, so older ones may be gone), it does not trust the cursor: it rebuilds
  every table that declares an index, a search or a vector (`ext_reconcile_gaps` counts it). With the
  feature off nothing of this runs and nothing is written. An upgrade from a release that had the
  capture but no reconciler starts with the cursor at 0 and only walks the last 24 hours of
  external commits, so rows written raw before that keep stale derived entries: write to the row
  again, or make a coarse change to the table (for example `UPDATE documents SET data = data WHERE
  table_name = '…'` over the statement row cap) to rebuild it (a rebuild also tries quarantined
  documents). The failure counts in `ext_reconcile_skipped` are kept across restarts.
- **One worker.** The task holds a session-level advisory lock (one connection) so that two engines
  on the same database do not both work; the other waits and takes over if the first stops. The
  documented deployment is one engine replica.

Counters in `/metrics`: `ext_reconciled_docs`, `ext_reconcile_invalid_docs`, `ext_reconcile_batches`,
`ext_reconcile_resyncs`, `ext_reconcile_errors` (a failed pass, retried after two seconds),
`ext_reconcile_gaps` and `ext_reconcile_quarantined` (documents set aside after repeated failures).

## Guarantees

- **Tenants.** A row-level or coarse change of tenant A re-runs no tenant B subscription that
  recorded its tenant. Table-wide and global changes are the deliberate exception.
- **Optimistic concurrency.** At COMMIT the writer takes the same advisory locks an engine commit
  takes, in the same order. A mutation that read data an external transaction changed before the
  mutation committed conflicts and runs again, exactly as against another mutation. An external
  COMMIT of a tenant waits for an engine commit of the same tenant that is between its validation
  and its COMMIT (and the other way round); a table-wide external COMMIT takes the exclusive scope
  lock and waits for any engine commit.
- **Latency.** The change is numbered by the sequencer's one-second tick, then the subscriptions
  re-run: typically under about a second plus the re-run. There is no `NOTIFY` in the trigger.
  Table-wide changes can wait up to `VITRAL_EXT_GLOBAL_MIN_SECS` more (see below).
  Subscribers that read through an index, a search or a vector re-run once more after the entries
  are rebuilt (see above).

## Table-wide changes arrive late

A table-wide change re-runs every subscriber of its table, for every tenant, so a writer that keeps
committing them would keep all of them busy. The engine therefore spaces their **delivery**, per
table, by `VITRAL_EXT_GLOBAL_MIN_SECS` (default 10; `0` turns it off):

- The first table-wide change after a quiet period re-runs the subscribers at once.
- Another one for the same table within the next N seconds is held. Everything that arrives
  meanwhile is merged into **one** re-run, N seconds after the last delivery. Nothing is dropped; it
  is delivered up to N seconds late. A global change (`TRUNCATE`) is spaced the same way, as its
  own scope: it does not delay the table-wide changes of a table, and the other way round.
- Only table-wide and global changes from raw writes (`origin = 'ext'`) and table-wide hints from
  the [admin route](#telling-the-engine-about-a-change-it-did-not-see) wait. Row-level changes,
  coarse changes for one (table, tenant), engine commits and the reconciler's own commits are
  delivered at once.
- **Tables with an index, a `searchIndex` or a `vectorIndex` get no relief from this.** The
  reconciler announces its rebuild with its own change (a coarse change for the whole table, never
  delayed), and that re-runs every subscriber of the table once the rebuild finishes. So there the
  spacing does not reduce the number of re-runs.
- The re-run reads the data as it is when it runs. A subscriber that re-ran for any other reason in
  the meantime already has the newer data and is not re-run again for the held change.
- A subscription created while a change is held reads the current data when it subscribes, and is
  not re-run by the wake.

Only the delivery waits. The change is written and numbered as always, so a mutation that read the
table before it conflicts and runs again at once, exactly as without the delay. The state is in
memory: after a restart every subscription starts over anyway.

A writer that does batch work should group its table-wide writes into as few transactions as it can:
one wide commit costs the same as many, and a writer that commits one every few seconds is
re-running every subscriber of the table each time the delay allows.

`/metrics` has two counters. `ext_wide_commits` counts the table-wide and global changes of raw
writes the engine has seen: one per table of a commit (each table of a transaction that went
table-wide counts), and one for a global change. `ext_wide_delayed` counts, of those, the ones that
arrived within the delay of their scope's last delivery and so were held for a later wake, whether
they started the hold or joined one already waiting. A held change that a newer one supersedes still
counts, and the one delivered when the wake fires is not counted again. With the delay off it stays
at 0. The `ext_wide_flood` [alert](alerts.md) warns when more than 30 arrive per minute for two
minutes.

## Telling the engine about a change it did not see

Some writes never reach the triggers: a bulk load run after `ALTER TABLE documents DISABLE
TRIGGER`, a restore, a migration, a table that is not in `VITRAL_EXTERNAL_WRITES`. Subscribers keep
their old result and the index, search and vector entries stay as they were. Once the write is
done, say so with one request:

```sh
curl -sS -H "Authorization: Bearer $VITRAL_ADMIN_TOKEN" \
  -d '{"table":"orders","tenantId":"acme","ids":["o1","o2"]}' \
  https://<deployment>/admin/external-write
# {"commit": 4821, "scope": "rows"}
```

`POST /admin/external-write`, with the same admin token as the other [`/admin/*`
routes](admin.md#auth) (`Authorization: Bearer <VITRAL_ADMIN_TOKEN>`; without a token configured
the route does not exist). Body, up to 1 MiB:

| field | what it is |
|---|---|
| `table` | Required. A document table name (`table_name`), at most 128 characters. It does **not** have to be in `VITRAL_EXTERNAL_WRITES`: the point is writes the triggers did not see. A reserved name (`_auth…`, `auth_sessions`) and `*` are refused. |
| `tenantId` | Optional, default `*`. A tenant, or `*` for every tenant of the table. At most 256 characters. |
| `ids` | Optional. Document ids of that table and tenant, at most 1000 per request, each at most 256 characters. Needs a `tenantId` other than `*`. |
| `rebuild` | Optional, default `true`. Rebuild the derived entries for what the request names (see below). |

The scope is what the request names:

| request | `scope` | what re-runs | lock |
|---|---|---|---|
| `ids` and a tenant | `rows` | The same as for a tenant: every subscription that read the table for that tenant. The ids only limit the rebuild. | The tenant's, as for a raw write. |
| a tenant, no `ids` | `tenant` | Every subscription that read the table for that tenant (and every read that did not record a tenant). | The tenant's. |
| `*` or no tenant | `table` | Every subscription that read the table, for every tenant. | The exclusive scope lock, like a table-wide raw write. |

The request writes **one** row of `commits`, as the COMMIT-time step of a raw write does, with
`origin = 'ext-hint'` (`'ext-notify'` with `rebuild: false`). The engine numbers it like any other
commit and re-runs subscribers as for an external change: under their own identity and `access`
rules, and the hint itself is never sent to a client. The response is `{"commit": <commits.id>,
"scope": "rows" | "tenant" | "table"}`; the commit has its number within about a second. The log
gets one line with the table and the scope (never ids or contents).

A hint cannot know what a row looked like before the write (a value changed, a field removed, the
row moved or deleted), so it cannot tell which subscribers are affected. A `rows` hint therefore
re-runs the tenant's subscribers of the table, exactly like a `tenant` hint, and only limits the
rebuild to the ids you list. Subscribers of other tenants are not re-run. Use a `rows` hint to save
the rebuild, not to save re-runs.

Hints are per tenant. If the write moved a row from one tenant to another (it changed `tenant_id`),
send a hint for **both** tenants: the old tenant's subscribers have to hear that the row left, and
a hint only reaches the tenant it names. The rebuild finds each id whichever tenant the row is in
now, so the same list can go in both requests. `*` covers both at once.

A row whose `tenantId` is the empty string cannot be named by a tenant (an empty `tenantId` is
refused). Use `*` for it, as the triggers do for such rows.

With `rebuild` on, a table that declares an `index`, a `searchIndex` or a `vectorIndex` has its
derived entries rebuilt from the current rows for exactly that scope: those ids (an id with no row
loses its entries, and nothing else is rebuilt), that tenant or the whole table. It is the same
work, under the same rules, as for an `ext` commit (see [Indexes,
search and vectors](#indexes-search-and-vectors)): a row that no longer exists loses its entries,
quarantined documents are tried again, and the subscribers re-run once more when it is done. A
table that declares none has nothing to rebuild. With `rebuild: false` only the re-run happens;
use it when you know the derived data is already right.

A `table` hint counts as a table-wide change: its delivery is spaced by
`VITRAL_EXT_GLOBAL_MIN_SECS` like the ones from raw writes (see [Table-wide changes arrive
late](#table-wide-changes-arrive-late)), and it counts in `ext_wide_commits`. Prefer `ids` or a
tenant when you know them.

Errors, as `{"error": "…"}`: 400 for a body that is not valid (not JSON, an unknown field, a wrong
type, a reserved or empty `table`, more than 1000 ids, `ids` with `tenantId: "*"`); 401 for a
missing or wrong token; 409 when `VITRAL_EXTERNAL_WRITES` is off (the route needs the feature on,
because the rebuild runs in its task); 413 for a body over the limit; 503 if the commit lost a
deadlock three times in a row (send it again).

When to use it:

- **After a write made with the triggers disabled**: announce the tables (or tenants, or ids) you
  touched, once the transaction has committed. A hint sent before the data is visible re-runs
  subscribers against the old rows.
- **After a restore or a migration** that wrote `documents` directly: one `table` hint per table
  that live queries read.
- **To repair derived data**: a table whose index, search or vector entries are wrong for any
  reason (an interrupted run, a restore that skipped them) can be rebuilt with a `table` or
  `tenant` hint without writing any row.

## What the writer must know

- Supply `version` on insert (`1`): the column has no default.
- Put `tenantId` in `data`, equal to the `tenant_id` column. A mismatch, or a missing
  `data.tenantId`, makes the change table-wide.
- The writer's COMMIT can now fail or wait where it did not before: `lock_timeout`, `deadlock
  detected` and `statement_timeout` during the COMMIT-time step abort the transaction and roll the
  data back with it (retry as for any serialization failure); under `SERIALIZABLE`, `40001` is
  possible.
- Deferred checks queued after the first captured statement (deferred foreign keys, constraint
  triggers of your own) run after the COMMIT-time step, **while the tenant locks are held**: the
  tenant's engine commits wait for them. Write the captured tables last in a transaction that has
  deferred constraints.
- Do not use `SET CONSTRAINTS ALL IMMEDIATE` or two-phase commit (`PREPARE TRANSACTION`) on
  captured tables. The first makes the step run after every statement (every statement is still
  recorded, but the locks are then held until COMMIT); a prepared transaction keeps its locks until
  `COMMIT PREPARED`.
- Writers are trusted: a raw write skips the engine's schema checks, quotas and access rules. They
  are not trusted with the engine role: a writer with DML on `documents` only cannot reach the
  capture helpers (above).
- A document table literally named `*` is an ordinary table. Only the capture's own marker (the
  coarse change the triggers write for `TRUNCATE` and for unattributable writes) counts as a change
  to every table.

## Writer checklist

For anyone who writes to `documents` directly. Each line links to the text above.

- Insert with `version` `1`, and `tenantId` in `data` equal to the `tenant_id` column. A mismatch
  makes the change table-wide ([What the writer must know](#what-the-writer-must-know)).
- Ask for DML on `documents` and nothing else. The staging tables and the `vitral_*` functions are
  not for writers ([Privileges](#turn-it-on)).
- Expect COMMIT to wait or fail on `lock_timeout`, `deadlock detected`, `statement_timeout` or
  `40001`, and retry the whole transaction ([What the writer must know](#what-the-writer-must-know)).
- Write the captured tables last in a transaction that has deferred constraints. Do not use `SET
  CONSTRAINTS ALL IMMEDIATE` or `PREPARE TRANSACTION` on them ([What the writer must
  know](#what-the-writer-must-know)).
- Keep statements and transactions small. Over the row caps a change turns coarse, and the rebuild
  of derived data then costs as much as the table ([What is captured](#what-is-captured),
  [Indexes, search and vectors](#indexes-search-and-vectors)).
- Group batch work into few transactions, and avoid table-wide writes (empty or mismatched tenant,
  `TRUNCATE`): they arrive up to `VITRAL_EXT_GLOBAL_MIN_SECS` late ([Table-wide changes arrive
  late](#table-wide-changes-arrive-late)).
- A write the triggers do not see (a table outside the allowlist, `DISABLE TRIGGER`, a restore, a
  migration) is announced after it commits ([Telling the engine about a change it did not
  see](#telling-the-engine-about-a-change-it-did-not-see)).
- An index, search or vector read can show one result from stale entries just after your commit.
  A vector the engine would refuse gets no `vectors` row ([Indexes, search and
  vectors](#indexes-search-and-vectors)).
- Do not use an `application_name` that starts with `vitral-engine`: the capture skips those
  sessions ([What is captured](#what-is-captured)).

## Runbook

Steps for the person who runs the engine.

### Check health

`GET /metrics` needs `VITRAL_METRICS_TOKEN` (see [alerts.md](alerts.md#status)):

```sh
curl -sS -H "Authorization: Bearer $VITRAL_METRICS_TOKEN" https://<deployment>/metrics \
  | jq '{lag: .ext_reconcile_lag, counters: (.counters | with_entries(select(.key | startswith("ext_"))))}'
```

The `ext_*` counters are in `counters`; `ext_reconcile_lag` is a histogram at the top level. They
are counted from process start, and `POST /metrics` resets them. There are no `ext_*` gauges: the
state that outlives a restart is in the tables below.

| metric | what it counts | what is normal |
|---|---|---|
| `ext_reconcile_lag` | per external commit, the time from being written to its documents being up to date | A second or two (see *Expected delay* above). A `p99_ms` that keeps growing means the reconciler is behind. |
| `ext_reconciled_docs` | documents the reconciler brought up to date | Grows with raw writes to tables that declare an index, a search or a vector. |
| `ext_reconcile_batches` | batches committed (up to 100 documents each) | Grows with the line above. |
| `ext_reconcile_resyncs` | table-level rebuilds (a coarse or global change, a hint over a table or tenant, or a gap) | Grows with coarse changes. Each one costs as much as the table. |
| `ext_reconcile_errors` | passes that failed and were retried after two seconds | Flat. If it grows, read the log (lines start with `vitral: external writes reconcile:`). |
| `ext_reconcile_invalid_docs` | documents the engine would refuse (an invalid vector, text too long): the vector or the entries had to be removed | Flat. Each one is logged with its table and id. |
| `ext_reconcile_quarantined` | documents set aside after repeated failures, since this process started | `0`. See [Find quarantined documents](#find-quarantined-documents). |
| `ext_reconcile_gaps` | times the reconciler rebuilt everything because it had been away over 20 hours | `0`, except after a long stop. |
| `ext_wide_commits` | table-wide and global changes (raw writes and `table` hints) | Low. See the alert below. |
| `ext_wide_delayed` | of those, the ones held for a later delivery | Stays at `0` with `VITRAL_EXT_GLOBAL_MIN_SECS=0`. |

Two checks in Postgres, in the engine's schema:

```sql
-- the capture is armed: five rows, all with tgenabled = 'A'
SELECT t.tgname, t.tgenabled
FROM pg_trigger t
JOIN pg_class c ON c.oid = t.tgrelid
JOIN pg_namespace n ON n.oid = c.relnamespace
WHERE n.nspname = current_schema() AND t.tgname LIKE 'vitral\_ext\_%' AND NOT t.tgisinternal;
-- how far the reconciler got, and when it last finished a pass
SELECT cursor, scanned_at FROM ext_reconcile_state;
```

`scanned_at` is refreshed once a minute while the reconciler is idle, and otherwise at the end of a
pass. A pass that rebuilds a big table (a gap rebuild included) can take many minutes without
touching it, so an old `scanned_at` alone is not proof that the reconciler is stuck. If it is more
than a few minutes old while the engine is running with the feature on, check that
`ext_reconcile_batches` and `ext_reconciled_docs` are still growing; if they are not either, look
for `vitral: external writes reconcile:` lines in the log.

### Alerts

One [alert](alerts.md) belongs to this feature.

**`ext_wide_flood`** (warning): more than 30 table-wide changes per minute for two minutes. Every
one takes the exclusive scope lock, which stops all engine commits while it is held, and conflicts
with every mutation that read the table. Nothing is lost, but the engine is busy. First action:
find the writer.

```sql
SELECT id, at, origin, left(changed::text, 200) AS changed
FROM commits
WHERE wide AND origin IN ('ext', 'ext-hint', 'ext-notify')
ORDER BY id DESC LIMIT 20;
```

`origin = 'ext'` is a raw write. See [What is captured](#what-is-captured) for what makes one
table-wide: a row with an empty or mismatched tenant, more tenants than `VITRAL_EXT_TENANT_CAP`, or
`TRUNCATE`. Fix the writer's `tenantId`, or group its writes. `ext-hint` and `ext-notify` are calls
to `POST /admin/external-write` with `*` or no tenant: send a tenant or ids, or fewer calls.

### Find quarantined documents

A document is quarantined after `VITRAL_EXT_QUARANTINE_AFTER` (default 5) failed passes in a row.
The failures are counted in `ext_reconcile_skipped`, in the engine's schema:

```sql
SELECT table_name, id, attempts, last_error, last_at
FROM ext_reconcile_skipped
WHERE attempts >= 5
ORDER BY last_at DESC;
```

Use the configured number in place of `5`. A failure of a row below it stops the pass and holds
the cursor, so the others wait; from the limit on, the cursor moves past it. The log has a line for
each (`<table>.<id>: quarantined after …`). Read `last_error`, fix its cause (a trigger of your
own that fails, for example), then write the row again or
[announce it](#telling-the-engine-about-a-change-it-did-not-see): a sync that works removes the row
from the table. To make the reconciler forget a document, `DELETE` its row and write the row again.
The count starts from 0, so until it is quarantined again each failure on it holds the cursor. Its
derived entries are left as they were while it is quarantined.

A document with an invalid vector, a data exception or a size limit (SQLSTATE class 22 or 54) is
not quarantined. It is counted in `ext_reconcile_invalid_docs` and logged, and gets no row in
`ext_reconcile_skipped`. A constraint violation raised by a trigger of your own (class 23, for
example) counts towards quarantine.

### Turn it off and on

- **Off:** unset `VITRAL_EXTERNAL_WRITES` (or set it to `off`) and restart. The next start drops
  the triggers and functions. Nothing is captured or rebuilt while it is off.
- **Without a restart**, for a bulk load or an emergency: as the owner of `documents`, run `ALTER
  TABLE documents DISABLE TRIGGER vitral_ext_ins` (and `vitral_ext_upd`, `vitral_ext_del`,
  `vitral_ext_trunc`). The next start with the feature on installs again and re-arms them.
  Announce what was written meanwhile.
- **On again:** set the variable and restart. The install runs: turning the feature off removed the
  fingerprint and the triggers. (On later restarts it runs only if something changed.) The
  reconciler resumes from `ext_reconcile_state`. After more than 20 hours off it rebuilds the
  derived entries of every table that declares an index, a search or a vector by itself. After a
  shorter stop, rows written raw while it was off keep stale derived entries: once the engine is
  up (the route needs the feature on), send one `table` hint with `tenantId: "*"` for each table
  that was written meanwhile.
- **Refused starts:** a start that says a role can `CREATE` in the schema needs the `REVOKE`
  described in [Turn it on](#turn-it-on). One that says `vitral_tenant_key(...)` differs from the
  engine's means the capture cannot take the engine's locks: do not enable it. `could not get the
  lock on documents` means a transaction held a lock on `documents` through every retry: start again
  once it has ended.

### Rollout order

1. Upgrade every engine with the feature still off.
2. Revoke `CREATE` on the engine's schema from `PUBLIC` and from other roles, and check that the
   engine's role owns `documents`.
3. Enable one table (`VITRAL_EXTERNAL_WRITES=orders`) and restart. Check the five triggers.
4. Write one row to that table from `psql`. A subscriber to it re-runs, and `ext_reconcile_lag.count`
   goes up.
5. Add the rest of the tables (a changed list is installed again at the next start), then point
   the real writers at it. Watch `ext_reconcile_errors` and the `ext_wide_flood` alert for a day.

To go back: disable first, then downgrade. An older engine does not know the new kinds of change
record.

Backups and restores of a deployment with the feature on are in
[backups.md](backups.md#direct-postgres-writes-experimental).

## What it does not do

- **Derived data lags a little and is rebuilt after the fact** (above): between the external commit
  and the rebuild, an index, search or vector read returns the old entries. A write that is not
  captured (a table outside the allowlist, or one made after `ALTER TABLE ... DISABLE TRIGGER`) is
  not rebuilt until you [announce it](#telling-the-engine-about-a-change-it-did-not-see). The
  rebuild does not re-check the engine's other rules (schema validation, quotas, `access`): the
  row stays as written.
- Not captured: `ALTER TABLE ... DISABLE TRIGGER`, a superuser dropping the triggers, a migration
  that recreates `documents` (the next start reinstalls), rows applied by logical replication
  (it fires row triggers only), `files`, `auth_sessions` and the other engine tables. For the
  ones that write `documents`, `POST /admin/external-write` makes subscribers and derived data
  catch up once you say what changed.
- Not measured: a transaction that starts row-level and then widens (the shared scope lock becomes
  exclusive inside one transaction) can deadlock with another such writer and holds up new engine
  commits while it waits; deferred checks queued after the COMMIT-time step run under the tenant
  locks; `SET CONSTRAINTS ALL IMMEDIATE` holds the locks until COMMIT. None loses data silently
  (the writer's transaction aborts and rolls back), but they are failure modes a writer can see.
- No limit on how often a writer can commit table-wide changes. Their delivery is spaced (see
  [Table-wide changes arrive late](#table-wide-changes-arrive-late)), but each one still takes the
  exclusive scope lock, which stops all engine commits while it is held, and each one still
  conflicts with the mutations that read the table.
- One engine replica, as everywhere else in Vitral.
