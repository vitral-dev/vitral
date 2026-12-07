# External writes spike: live queries over rows written straight to Postgres

**Question.** Can a live query also update when rows of `documents` are written outside the
engine (psql, a worker, an import), without logical replication, a replication role or a direct
connection, and without weakening optimistic concurrency?

**Short answer.** Yes for the invalidation itself, with triggers. Statement-level triggers stage
what a statement changed; a deferred constraint trigger writes one `commits` row per transaction at
COMMIT, under the engine's own advisory locks. The engine's numbering, fan-out and validation then
work unchanged. A background task of the engine then rebuilds the derived tables (`index_entries`,
`search_index`, `vectors`) of the changed documents from their current rows and writes one more
commit, so `withIndex`, search and vector subscribers re-run a second time against fresh entries.

The feature is **off by default** and opt-in per table (`VITRAL_EXTERNAL_WRITES`). With it off the
engine installs nothing, and a previous install is removed at start-up. User documentation is in
[`docs/operations/external-writes.md`](../../docs/operations/external-writes.md). This directory
holds only these notes: the code is in the engine.

## What was built

| Piece | Where |
|---|---|
| Config (`VITRAL_EXTERNAL_WRITES`, three caps), generated SQL objects, idempotent install under an advisory lock with `lock_timeout` retries, removal when off (a permission error on removal is logged and start-up continues), tenant-key parity check that runs inside the install before any trigger exists (and again at every start: a key mismatch removes the objects, any other error fails the start and leaves them), and a refusal to enable while `PUBLIC` or another non-engine role holds `CREATE` on the engine schema (`SECURITY DEFINER` overload risk; reachable on clusters upgraded from PostgreSQL 14 or older). `SECURITY DEFINER` functions pin `search_path = pg_catalog, <schema>, pg_temp` and qualify their relations; `EXECUTE` is revoked from `PUBLIC` on every function | `src/extwrites.rs` |
| `commits.origin` and `commits.wide` (constant defaults); the three tenant-scoped predicates over `commits` now read `wide OR tenants && ...` (query tag, "no lower in-scope commit" guard, mutation validation) | `schema.sql`, `src/query.rs` (2), `src/mutate.rs` (1) |
| Coarse changes: `{"$unknown": true}` before/after means "rows not listed"; `id: "*"`; `tenantId: "*"` means every tenant; `table: "*"` means every table, but only together with the coarse marker (a table literally named `*` is an ordinary table) | `src/anno.rs` (`hit`, `ChangeIndex`, `is_global`) |
| Optional `tenant` on `Read::Point` and `Read::Index`, filled by `Session::read` from the hint it already receives; a coarse change of tenant A matches those reads only when their tenant is A or unknown | `src/anno.rs`, `src/db.rs` and the four call sites that build the reads (no behavior change for them) |
| Engine pools carry `application_name = vitral-engine` when the feature is on (the triggers skip those sessions); the option builder (`pool_options`) is unit-tested | `src/db.rs` |
| `Engine::boot_with_ext` and `TestServer::start_ext`: explicit configuration, since tests share a process | `src/subscribe.rs`, `src/harness.rs` |
| Reconciler: walks `origin = 'ext'` commits after a persisted cursor (`ext_reconcile_state`), re-reads each listed row `FOR UPDATE` and runs a full `search::sync_document_lenient` (index, search, vector) per document under a savepoint, 100 documents per transaction; coarse and global changes rebuild per table (documents by id in batches, then orphaned entries deleted in bounded statements); one `ext-reconcile` commit per batch of documents (a table rebuild announces once, at its end), in the same transaction and under the engine's tenant locks, re-runs the subscribers; a document that fails with an unclassified error in 5 passes in a row is quarantined (`ext_reconcile_skipped`, skipped by table walks and gap rebuilds, removed again by a later successful sync); advisory lock for one worker; a 20 h gap check; counters and a lag histogram in `/metrics` | `src/extreconcile.rs`, `src/search.rs` (`sync_document_lenient`), `src/sequence.rs` (wake-up), `src/metrics.rs`, `src/extwrites.rs` (state table) |
| Tests | `tests/it/external_writes.rs` (31, one ignored probe), `tests/it/external_writes_reconcile.rs` (12; the two vector tests need pgvector), `tests/external_writes_locks.rs` and `tests/external_writes_tag.rs` (own binaries: they hold the engine's scope lock / the sequencer's database-wide lock by hand), unit tests in `src/anno.rs`, `src/db.rs`, `src/extwrites.rs` |

### How a write travels

1. A statement trigger (`AFTER INSERT|UPDATE|DELETE ... REFERENCING` transition tables;
   `AFTER TRUNCATE` without) returns at once for engine sessions and for tables outside the
   allowlist. Otherwise it builds the changes: per row when the statement touched at most `K` rows
   (default 200), one coarse change per (table, tenant) above that, table-wide when a tenant is empty
   or the `tenant_id` column and `data->>'tenantId'` disagree on the old or the new row.
2. It **stages** them in `ext_pending`, **then arms** a transaction-local setting, **then** inserts
   one row in `ext_mark`. The order matters under `SET CONSTRAINTS ALL IMMEDIATE`: the constraint
   trigger fires inside the `ext_mark` insert and resets the setting, so setting it afterwards would
   leave it stuck and silently lose every later statement. The staging insert and the arming are
   outside any `EXCEPTION` block; only pure computation is inside one, with a handler that degrades
   to a global change.
3. The deferred constraint trigger on `ext_mark` runs at COMMIT. It disarms, discards the staging if
   the same `xid` already has a `commits` row with `origin = 'engine'` (only that origin: its own
   earlier `ext` row has the same `xid`), merges the staged changes, applies the transaction caps,
   takes the engine's locks (shared scope lock, then each tenant's lock sorted as a **signed**
   integer, or the exclusive scope lock when wide) and inserts one `commits` row with
   `at = clock_timestamp()`.

## What works (all tested against PostgreSQL 17)

- INSERT, UPDATE, DELETE, `COPY`, `MERGE` and `TRUNCATE` from a plain connection wake a live
  subscriber; a rolled-back transaction wakes nobody and leaves no staged row; a table outside the
  allowlist wakes nobody and stages nothing; the pattern form (`imports_*`) and the exact form both
  capture.
- Tenant A row-level and coarse writes do not re-run tenant B subscribers (`list`, `withIndex`,
  `get`). A read that never recorded a tenant is re-run by a coarse change of any tenant, as
  documented, and still only receives its own fresh result.
- A mismatched tenant goes table-wide on the new side and, separately, on the old side only. A
  tenant-changing `UPDATE` hits both tenants and is not table-wide.
- Engine writes produce no `ext` commit, with the `application_name` marker, and without it when
  the transaction also wrote an engine commit row. A session that only borrows the marker name hides
  its writes.
- `SET CONSTRAINTS ALL IMMEDIATE` followed by three statements on different tenants yields three
  `ext` commits, and `ext_pending` / `ext_mark` are empty after every statement and after COMMIT. A
  user's own deferred trigger that writes `documents` after the first flush gets its own flush and
  keeps its changes. 150 single-row statements in one deferred transaction give one `commits` row,
  one `ext_mark` row and no subtransaction id.
- Row cap and tenant cap collapse as described.
- Optimistic concurrency: a mutation that read a row, then waited on a row lock while an external
  transaction changed and committed that row, runs again and returns the new value; the same
  scenario on a table outside the allowlist commits on the stale value (the control). A table-wide
  external commit, which carries no tenant, makes a tenant-scoped mutation conflict only because of
  the `wide` predicate. A tenant-scoped query's tag covers a visible, still unnumbered wide commit, and the "no lower in-scope commit" guard refuses a tag when a wide commit the snapshot did not see was numbered below a visible in-scope commit (both with the sequencer held by hand, so they do not depend on its tick).
- An external COMMIT waits for an engine-style holder of the same tenant lock and not for another
  tenant; a table-wide external COMMIT waits for any holder; 30 rounds of a two-tenant external
  transaction (keys on both sides of 2^31, statements in the opposite order) against an engine-style
  locker never deadlock.
- A session that holds only DML on `documents` (and `TEMPORARY`) plants temporary tables named
  `ext_pending`, `ext_mark`, `commits`, `new_rows` and `old_rows`, each with a trigger that would
  run a function of its own: captures still land in the real tables (autocommit and a multi-
  statement transaction), none of the look-alikes is touched and no trigger of the session runs.
- No function the install creates is executable by `PUBLIC` (checked in the catalog). A role with
  `USAGE` on the schema and nothing else gets `permission denied for function` on
  `vitral_ext_stage` and the helpers, including inside `SET CONSTRAINTS ALL IMMEDIATE` (so it can
  neither write `commits` nor take the scope lock); a role with no grants gets `permission denied
  for schema`. The trigger functions are not callable as functions even by the owner.
- A tenant-key mismatch (the Rust side is skewed in the test) installs nothing: no trigger, no
  function, no staging table, no `schema_state` row. On an unchanged install the later check
  removes the objects.
- Disabling with a login role that does not own `documents`: the drop fails with `42501`, the engine
  logs and continues, the objects remain; the owner can still remove them.
- Ownership check: a healthy install passes (every test that starts the capture runs it); a
  function, staging table or `documents` owned by another role refuses the start with the object,
  its owner and the `ALTER ... OWNER TO`, also with a matching fingerprint; an extra `EXECUTE`
  (PUBLIC or a role) or write privilege is named with its `REVOKE`; the grant of `vitral_ext_hint`
  to a role passes and survives a reinstall; a `SECURITY INVOKER` function or another
  `search_path` is named; the schema's owner, its members, a role the engine belongs to and a
  schema owned by `pg_database_owner` pass; a stranger's owner is named before the install runs
  (a refused first start installs nothing), and an owner the check accepts but the engine cannot act
  as says who owns what when Postgres denies the install (`must be owner of function ...`,
  SQLSTATE `42501`); default privileges on a fresh install are removed and a grant made on purpose
  survives an upgrade; a trigger of a stranger's function on `documents` or a table that inherits
  from it is named; a member of `pg_write_all_data` only warns, and counts only when it can
  connect; the watchdog counts the problems in `ext_owner_problems` and neither reinstalls nor
  stops, and counts such members in `ext_owner_warnings`, which no alert reads. `schema_state`
  (the install fingerprint) is closed and owned like `commits`; a role the engine belongs to owns
  an object only if it cannot log in, and on PostgreSQL 16+ a membership counts only with `INHERIT`
  or `SET`; `USAGE` on the two sequences of the limit on table-wide commits is named. A restore
  without privileges (`PUBLIC` may execute the functions, with the fingerprint matching) is put
  right by the start itself, which runs the install in full, when the engine's role owns the
  functions and nothing else is wrong.
- `vitral_tenant_key` equals `mutate::tenant_key` on 800+ strings (multi-byte, 64+ bytes, keys of
  both signs). SQL-built `changed` decodes with `db::changes_from` and equals `anno::slim` on the
  test document.
- Install is idempotent; two concurrent installs both succeed; an allowlist change alone replaces
  the functions; turning it off removes the triggers and functions.
- Negative controls (each makes the matching test fail, then reverted): unsigned lock order
  (deadlock), arming after the mark insert, no `wide` predicate in validation, no `wide` predicate
  in the query tag (the query answers at once instead of waiting for the number), no `wide`
  predicate in the "no lower in-scope commit" guard (no re-read), dedupe on any row of the `xid`,
  staging insert inside an `EXCEPTION` block, no tenant on the reads, unqualified relations with
  `pg_temp` first on the search path (the captures are lost to the planted tables).

### Derived tables (reconciler)

- A raw `INSERT`, `UPDATE` or `DELETE` of a table that declares an index, a search index or a
  vector index updates `index_entries`, `search_index` and `vectors`; a `withIndex` query and a
  search query converge to the right rows (the old key or text is gone), tenant B subscribers are
  not re-run by tenant A's work.
- A statement over the row cap and `TRUNCATE` converge through a per-table rebuild (documents by
  id, then entries whose document is gone).
- An invalid vector (wrong dimension) gets no `vectors` row (also when the row had a valid one
  before), is counted (`ext_reconcile_invalid_docs`), and the other documents of the batch and the
  rest of that document (index keys, search text) are still written.
- A row moved to another tenant re-runs the old tenant's subscribers too: the test checks the end
  state and that an `ext-reconcile` commit after the update's `ext` commit names the old tenant.
- A document whose sync fails every time with an error that is not about its content (a trigger on
  `index_entries` raising `XX000` for one id) is quarantined after the configured number of passes
  (`attempts >= N` in `ext_reconcile_skipped`, `ext_reconcile_quarantined`): the documents around
  it are indexed, the cursor reaches the newest commit, its entries (indexed beforehand) are
  untouched, a later commit that still fails does not fail the pass, and a later successful sync
  removes the row. Environmental errors (no SQLSTATE, classes 08, 53, 55, 57, 40) never count.
- The cursor persists; a second engine started after the first stopped catches up on the writes
  made in between; replaying everything from cursor 0 leaves the entries identical.
- Engine writes are not walked, tables without derived structures write no extra commit, only one
  engine per schema holds the advisory lock (the other takes over when the first stops), and with
  the feature off nothing runs and no state table exists.

## Measured costs

Method: the ignored test `cost_probe` (`cargo test --test it cost_probe -- --ignored --nocapture`),
one connection to a local PostgreSQL 17 with default settings, debug build of the client, 2000
statements per figure, run three times. Treat the numbers as orders of magnitude: the spread
between runs was 10-50 %.

| Measure | Result |
|---|---|
| Single-row `INSERT`, autocommit, capture removed | about 80-100 us |
| Same, table **not** in the allowlist (trigger fires, returns) | about 105-220 us |
| Same, table in the allowlist (stage, COMMIT-time step, one `commits` row per statement) | about 530-630 us |
| Same, 2000 statements in one transaction | about 215-230 us per statement, then one COMMIT of about 11 ms with one `commits` row |
| Same, from an engine-marked session | about 80-130 us, within noise of the baseline |
| One statement inserting 50 000 rows (coarse change) | about 390-520 ms against about 340-370 ms without the capture |
| External COMMIT until the subscriber's re-run result is on its socket (12 writes at different points of the sequencer's tick) | min 87 ms, median 579 ms, max 992 ms |

Reading: staging costs roughly 0.1 ms per captured statement; the per-transaction step costs a few
milliseconds however many statements it merges; the end-to-end latency is the sequencer's one-second
tick plus the re-run.

## Gaps

1. ~~Derived tables are not maintained.~~ **Done** (reconciler, above). What remains of it:
   - A subscriber of an index, search or vector read can see one result from stale entries between
     the external commit and the reconcile commit, then converges. Reconciling before the external
     commit is announced would remove that window, at the price of coupling fan-out to the task.
   - Every batch's commit is coarse per (table, tenant): it also re-runs point and list readers of
     that table and tenant, which did not need it.
   - A coarse change costs a pass over the table's documents and over its orphaned entries; no
     throttle, so a writer that keeps committing coarse changes to a big table keeps the task busy.
     While a big rebuild runs, an index read can see a table that is partly rebuilt.
   - A document the database cannot index for a reason about the document itself (text over the
     `tsvector` limit, an index key over the btree limit) loses all of its entries; it is logged and
     counted as invalid. The next external write of the row repairs it. Any other error in the
     isolated retry (a timeout, a lost connection) stops the pass and it is retried, cursor
     unmoved, until the same document has failed 5 passes in a row and is quarantined. A transient
     error in the middle of a gap rebuild still restarts that rebuild from the beginning (it is not
     resumable), and a failing document that is not yet quarantined aborts the walk once per
     counted pass, so a rebuild with several of them restarts several times.
   - Each document of a batch runs in its own savepoint, so a batch of 100 that writes can overflow
     the backend's subtransaction cache (64) while it is open. Only the isolated retry needs them.
   - The gap rule looks at when the last pass ended, not at how old the oldest unhandled commit is: a
     task that is alive but more than 24 hours behind does not trip it.
   - Upgrading from a release that had the capture but no reconciler: the first start creates the
     cursor at 0 and only the last 24 hours of external commits are walked. Rows written raw before
     that keep stale entries until they are written again (or the table is touched by a coarse
     change).
   - An engine that is not the reconciler tries the lock on every wake of its sequencer, which
     opens a connection each time under write load.
   - The counters are process-wide, so the tests that read them can only assert lower bounds.
   - The takeover test checks that one engine holds the lock at a time, not that the second one
     holds it after the first stops.
   - Reconcile always does a full rewrite (vectors included, which churns the HNSW index): it
     cannot tell what changed.
   - Not measured under load; the 20-hour gap rule and the 100-document batch size are untuned.
   - Needs an engine process: a write made while no engine runs is picked up at the next start (up
     to 24 hours of commit history; older triggers a full rebuild), not before.
2. ~~No debounce, no engine-side delay for table-wide or global changes, no flood alert.~~
   **Done**: table-wide changes are spaced on the delivery side, with the `ext_wide_flood` alert.
   **Also done**: how often a table-wide raw COMMIT can take the exclusive scope lock is limited
   (`VITRAL_EXT_WIDE_LOCK_MIN_MS`, default 1000). The flush takes a gate of its own first, sleeps
   out the rest of the interval without any scope lock, then takes the scope lock; engine commits
   never take the gate. The state is two sequences; the watchdog reports the count of waits and a
   writer that holds the lock for long (the exclusive one, or the shared one while a request for
   the exclusive one waits behind it).
   **Still open**: how *long* the lock is held is not limited (a writer that stays in its
   transaction after the flush, with `SET CONSTRAINTS ALL IMMEDIATE` or `PREPARE TRANSACTION`,
   keeps it; the watchdog only logs it, and the writer role's timeouts are the fix). A
   transaction that already holds the scope lock from an earlier flush skips the wait, and so does
   one that holds a lock on `documents` that blocks the engine's writes (`TRUNCATE`, `ALTER TABLE
   documents DISABLE TRIGGER` before a table-wide `vitral_ext_hint`, `LOCK TABLE documents IN SHARE
   MODE`): sleeping with that lock held would stop every engine read and write of `documents`, so
   such a COMMIT is not limited at all. Neither the
   admin route nor an engine mutation over a whole table goes through the gate. Tables with an
   index, a search index or a vector index get no relief from the delivery spacing, because the
   reconciler's own coarse change re-runs their subscribers. Not measured under concurrent load.
3. ~~No admin endpoint~~ (**done**: `POST /admin/external-write`) ~~and no SQL function to announce
   "this table changed" (useful after `DISABLE TRIGGER` imports)~~ (**done**: `vitral_ext_hint`, called
   in the writer's own transaction; it goes through the capture's staging and COMMIT-time flush, so it
   rolls back with the writer and is delivered like the route; not executable by `PUBLIC`).
4. ~~No watchdog: a dropped or disabled trigger is only repaired by the next start, and boot checks
   trigger presence and the fingerprint.~~ **Done**: the watchdog re-checks the triggers and the
   fingerprint while the engine runs and reinstalls the capture when they are broken, with the
   `ext_capture_broken` alert. Ownership is checked as well (**done**): start-up, with the feature
   on, and the watchdog, at every round, read the catalogs and check that the capture functions,
   the staging tables, `documents` and `commits` belong to a trusted role (the engine's role, a
   role it belongs to whose members are all trusted, the schema's owner or its members; any
   superuser, for an engine that is one), that nobody else may call the functions (but
   `vitral_ext_hint` for the roles it was granted to) or write the staging tables, that no other
   trigger on those tables runs a function of an untrusted owner, and that the functions that run
   as their owner are still `SECURITY DEFINER` with the pinned `search_path`. A member of
   `pg_write_all_data` or `pg_maintain` that can connect is warned about at start-up and counted by
   the watchdog in a gauge of its own (`ext_owner_warnings`), never refused and never in
   `ext_owner_problems`. Start-up refuses, naming the object, its owner and the statement
   to run, before the install for what the install cannot change and after it for the rest, also
   when the fingerprint matches and no DDL runs; the watchdog logs it, counts it in the
   `ext_owner_problems` gauge (the `ext_owner_problems` alert) and does not reinstall. The install
   removes the privileges that default privileges give the staging tables, sequences and functions
   it creates. The install cannot replace
   objects owned by another role: a repair or install that needs DDL fails with SQLSTATE `42501`
   (`must be owner of function ...`), and the error now says who owns what. With the feature off,
   the engine logs a warning and starts, and the leftover triggers keep capturing until dropped.
5. Configuration is the environment variable only: no per-table option next to the schema, no
   exclude list, no config file.
6. Undecodable `commits.changed` rows are skipped silently by the fan-out drain (existing
   behavior). The SQL-built rows are decode-tested, but a future shape bug would be silent.
7. Trimming in SQL measures arrays and objects by their `jsonb` text (a little longer than serde's
   compact form), so slightly more values become `{"$omitted": true}`. This over-invalidates, never
   under-invalidates.
8. A document without `data.tenantId` is treated as a mismatch (table-wide). That is safe and may be
   too coarse for writers that never set it.
9. Rows applied by logical replication fire no statement trigger and are not seen.
10. Not exercised: `SERIALIZABLE` writers, `PREPARE TRANSACTION`, deferred foreign keys queued after
    the flush point, a multi-flush transaction that widens (shared to exclusive scope lock), a
    `lock_timeout` hit during the COMMIT-time step, and the DDL retry behind a long external
    transaction. The docs describe the expected behavior; none is measured here.
11. Hardening scope: only relations are schema-qualified. Functions and operators are resolved
    through `pg_catalog, <schema>` and Postgres never looks in `pg_temp` for them implicitly; a
    role that may create objects in the engine's schema, or a superuser, is outside the model. The
    attack tests use `SET ROLE` on a superuser connection (the privilege check is the same) except
    for the removal test, which logs in as a real role. The production marker path is covered by a
    unit test of the option builder, not by a pool that reads the environment (that read is one
    line in `connect_pool`).
12. ~~Backup and restore were not exercised with the feature on.~~ **Done**: the backup guide has
    a section for the feature (ownership after a restore, the fingerprint, the reconciler cursor).
    The owner of the capture objects after a restore is checked now (**done**, see gap 4). A
    restore by another role with `--no-owner` brings back the fingerprint too, so once the
    engine's role has access again start-up runs no DDL; it is the ownership check that finds the
    wrong owner and refuses to start, with the `ALTER ... OWNER TO` that fixes it, and the watchdog
    reports it while the engine runs. A restore without privileges (`--no-privileges`, as `vitral
    backup restore` runs it) also loses the revokes on the functions, which the same check finds.
    If the restore kept the privileges but not the owner, start-up used to fail earlier, when its
    tenant-key check could not call `vitral_tenant_key`.

## Open questions

- ~~What does the transition-table collection cost an **engine** bulk write (a large import
  through the engine's own pool), where the trigger returns at once but Postgres has already
  collected the tuples?~~ Answered, measured on a local setup (5 repetitions, one session, a shared
  machine): within about 10% (the noise) for `INSERT ... SELECT` and `UPDATE` from a few hundred
  to tens of thousands of rows and for a `COPY` of ten thousand rows. A bulk `DELETE`, cheap on its
  own, showed about 1.35x to 1.6x at the largest size tried; at smaller sizes the two tables
  measured disagreed (no change to about 1.6x). Not measured: concurrent bulk writes, larger statements, whether the transition
  tables spilled to disk, other `work_mem` settings. A row-level trigger with a `WHEN` on
  `application_name` might skip the collection, and would also see logical-replication apply. Not
  compared; the statement-level trigger stays.
- How many `Point`/`Index` reads of the reference scenes are recorded without a tenant? That share
  is what a coarse change over-invalidates.
- What is the cost and the failure behavior of the cases in gap 10, in particular a multi-flush
  that widens?
- ~~Is a rebuild step for the derived tables best driven from the `ext` commits (re-read the live row
  under `FOR UPDATE`, rebuild with the same code the engine uses)?~~ Answered: yes, that is how the
  reconciler works. How it should behave while an index is still building is still open (see gap
  1: during a big rebuild an index read can see a table that is partly rebuilt).
- ~~Should wide changes be delayed on the delivery side only (never for validation), or limited at
  the source?~~ Answered: on the delivery side only (`VITRAL_EXT_GLOBAL_MIN_SECS`).
- Is a logical-replication backend worth adding for deployments that can run it, knowing it can only
  offer best-effort optimistic concurrency and needs row-level identity on `documents`?

## Recommended next steps

1. ~~Add the rebuild step for index, search and vector entries (gap 1) before calling the feature
   usable for tables read that way.~~ Done: derived entries are rebuilt after an external commit
   (see "Indexes, search and vectors" in the ops guide).
2. ~~Add the delivery-side debounce and the table-wide delay, and an alert on wide commits per
   minute next to the conflict counters.~~ Done: table-wide changes are spaced on the delivery side
   (`VITRAL_EXT_GLOBAL_MIN_SECS`), with the `ext_wide_flood` alert.
3. ~~Add the hint endpoint and the SQL function, going through a wide-aware `write_commit`.~~ Done:
   `POST /admin/external-write` (through `write_commit_as`), and `vitral_ext_hint` for a writer's own
   transaction (through `vitral_ext_stage_as`, a sibling of the capture's `vitral_ext_stage`, and the
   same flush, with an `ext-hint` or `ext-notify` origin carried in `ext_pending`).
4. ~~Add the watchdog (trigger enabled, owner, fingerprint) and make restore keep ownership.~~
   Done: the watchdog (triggers and fingerprint), the `ext_capture_broken` alert, the owner check
   of the capture objects at start-up and in the watchdog (`ext_owner_problems`; gaps 4 and 12),
   and the backup and restore notes and the runbook in `docs/operations/external-writes.md`.
5. ~~Measure the writer's cost and the single-row engine overhead, then decide between the
   statement-level and the row-level trigger.~~ Done, measured on a local setup (the open items of
   gap 10 are not part of it). In short, the capture adds a roughly fixed cost per statement and
   per commit for the external writer. Many tiny autocommit statements are therefore several times
   slower than with the capture off, while statements of a few hundred rows or more, and bulk
   loads, cost little. Single-row engine mutations are not slowed measurably unless the external
   writer is saturating the database. Bulk writes through the engine's own pool were within about
   10% too, except a bulk `DELETE` (about 1.35x to 1.6x at the largest size tried, on a statement
   that is cheap on its own; see the open questions). The guidance for writers is to batch (see "Cost for
   the writer" in the ops guide). The statement-level trigger stays.
6. Scope: the feature is supported only on a Postgres you run yourself, with a role that has the
   rights the install needs. Managed Postgres services are not supported for now.
7. Before the label goes past beta:
   - ~~a SQL hint function, so a writer can announce a change from inside its own transaction~~
     (done: `vitral_ext_hint`);
   - more real-world use, in particular of the cases listed in gap 10.
