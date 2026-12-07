# Writes made directly in Postgres (beta, off by default)

> **Beta.** Supported only on a Postgres you run yourself (your own server or VPS), and meant for
> deployments whose writers you trust. The role Vitral connects as must be the role that owns
> `documents` and the engine's other objects (it installs and repairs the capture, so it also needs
> `CREATE` in the engine's schema), not a limited role. Managed Postgres services (Supabase, Neon,
> RDS and similar) are not supported for now: their restricted roles and settings have not been
> tested with this feature. With
> `VITRAL_EXTERNAL_WRITES` unset the engine behaves exactly as before: nothing is installed and
> nothing changes for writers or readers. Turned on, it has known limits (see "What it does not
> do"), among them:
>
> - It covers rows of `documents` only, not physical tables you created yourself.
> - Writers are trusted: a raw write skips the engine's schema checks, quotas and access rules.
> - Writes made while a capture trigger is off are not recorded. The [watchdog](#the-watchdog)
>   re-enables a trigger it finds off and re-runs every subscription, but a trigger turned off and
>   back on between two checks goes unnoticed: announce such writes with
>   `POST /admin/external-write`.
> - A table-wide raw commit takes the exclusive scope lock and stops every engine commit while it
>   is held. How **often** a writer can take it is limited: a table-wide COMMIT waits, holding no
>   scope lock, until `VITRAL_EXT_WIDE_LOCK_MIN_MS` (default 1000) has passed since the previous
>   one took it. A COMMIT that holds a lock on `documents` that blocks the engine's own writes
>   (`TRUNCATE`, `ALTER TABLE documents DISABLE TRIGGER`, `LOCK TABLE documents IN SHARE MODE`) is
>   not limited at all: sleeping with that lock held would stop every engine read and write. How
>   **long** a writer holds it is not limited by the engine: a writer that stays in its
>   transaction after the commit step keeps it (the [watchdog](#the-watchdog) reports it; set
>   `idle_in_transaction_session_timeout` and `statement_timeout` on writer roles). The limit
>   does not promise the engine a gap between two holds, and it holds back writers that are
>   careless, not hostile ones. The delivery spacing (`VITRAL_EXT_GLOBAL_MIN_SECS`) does not soften
>   the lock.
> - Some cases where writers can deadlock are not measured (see "What it does not do").
> - The documented deployment is one engine replica.
>
> Live queries typically re-run under about a second after the write, plus the re-run itself;
> index, search and vector subscriptions re-run a second time after the rebuild, and table-wide
> changes can wait up to `VITRAL_EXT_GLOBAL_MIN_SECS` more. Behavior may still change between
> releases.

A live query normally re-runs when a Vitral mutation commits. A row of `documents` written some
other way (psql, a worker, an import script) writes no change record, so a running subscription
keeps showing the old result. With this feature on, such writes to the tables you name are recorded
too, and the subscriptions that read them re-run.

The capture uses triggers on `documents` in the same Postgres. It is not logical replication and does
not read the WAL.

It covers **rows of `documents`**, which is where every scene table lives. It does not cover
physical tables you created yourself next to Vitral (a scene cannot read those).

## Turn it on

**Where it runs.** Only on a Postgres you control, as in the note at the top. The role in
`DATABASE_URL` installs the capture objects and repairs them later, so it must own them and have
`CREATE` in the engine's schema. What the engine checks, and what happens when the privileges are
wrong, is in the **Privileges** paragraph below.

```sh
VITRAL_EXTERNAL_WRITES=orders,imports_*   # these tables
VITRAL_EXTERNAL_WRITES='*'                # every table that is not reserved
```

Names are document table names (`table_name`); `*` is a wildcard. The `_auth` tables and the other
reserved names are never captured. The other variables are in
[docs/configuration.md](../configuration.md#writes-made-directly-in-postgres-beta).
Every process that runs against the same schema (a separate worker, the old and the new process of
a rolling deploy) must use the same `VITRAL_EXTERNAL_WRITES` and `VITRAL_EXT_*` settings and the
same version: there is one install per schema. See
[Processes with different settings](#processes-with-different-settings) for what happens when they
differ.

At start-up, when the feature is on, the engine installs (or upgrades) a few objects in its own
schema, under an advisory lock so that two engines starting together do not collide:

- two staging tables (`ext_pending`, `ext_mark`), unlogged and empty outside a transaction, and a
  one-row table (`ext_reconcile_state`) that remembers how far the rebuild of derived data got
  (see [Indexes, search and vectors](#indexes-search-and-vectors));
- two sequences (`ext_wide_last`, `ext_wide_throttled`) that hold the state of the limit on
  table-wide commits (see [Table-wide changes arrive late](#table-wide-changes-arrive-late));
- SQL functions (one of them, `vitral_ext_hint`, is for writers to call: see [In the writer's own
  transaction](#in-the-writers-own-transaction)), and four statement-level triggers on `documents`
  (insert, update, delete, truncate; all `ENABLE ALWAYS`) plus one deferred constraint trigger on
  `ext_mark`;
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
tables or the functions. The one exception is a writer that announces its own changes with
`vitral_ext_hint`: it needs `EXECUTE` on that function, which you grant to it (see [In the writer's
own transaction](#in-the-writers-own-transaction)). The install keeps such a grant when it replaces
the function; turning the feature off drops the function, and its grant with it.

No role other than the engine's (and the schema's owner) may hold `CREATE` on the engine's schema:
the functions have that schema on their `search_path`, so a role that can create objects there
could add an overload that runs as the engine role. At start-up, with the feature on, the engine
checks the schema's privileges and **refuses to start** if `PUBLIC` or another role has `CREATE`,
naming the holders; an existing install is left in place. Run `REVOKE CREATE ON SCHEMA <schema>
FROM PUBLIC` (and from those roles). A new PostgreSQL 15+ cluster does not grant `PUBLIC` `CREATE`
on `public`, but a cluster upgraded from PostgreSQL 14 or older keeps it: revoke it before enabling.
Two limits of that check. A `GRANT CREATE` made while the engine is running does not stop it: the
[watchdog](#the-watchdog) repeats the check every `VITRAL_EXT_WATCHDOG_SECS` and **reports** the
holders (an error in the log, `ext_schema_create_exposed` in `/metrics`, the `ext_schema_exposed`
[alert](alerts.md)), but it does not change privileges; revoking is up to you, and until you do the
functions are exposed (and so are the kept install's, while a refused start waits for the revoke).
With the checks off (`VITRAL_EXT_WATCHDOG_SECS=0`) such a grant is not seen until the next start.
And the schema's owner is trusted **together with the members of the owner role** (on PostgreSQL 15+
the owner of `public` is `pg_database_owner`, whose member is the database owner), because they can
create objects there anyway.

**Who owns the capture objects.** The functions run as their owner, so who owns them, and who may
call them or write the staging tables, matters as much as their text. At start-up, with the feature
on, the engine reads the catalogs twice. The first read is before the install and looks at what the
install cannot change: who owns an object that exists, which privileges another role holds on it,
and the triggers on the tables the capture writes. The second is after the install (also when the
install found its fingerprint already recorded and ran no DDL) and looks at everything. The engine
**refuses to start** unless all of these hold:

- Every `vitral_*` function the install creates (`vitral_ext_hint` and `vitral_ext_stage_as`
  included), the tables `ext_pending`, `ext_mark`, `ext_reconcile_state` and
  `ext_reconcile_skipped`, `documents` (the capture triggers belong to its owner), `commits` (the
  flush writes it as the owner), `schema_state` (the install writes its fingerprint there as the
  owner) and the sequences `ext_wide_last` and `ext_wide_throttled` (the state of the [limit on
  table-wide commits](#how-often-the-scope-lock-is-taken); they follow no table, so their owner is
  looked at) are owned by a trusted role: the engine's role, the schema's owner, or a member of the
  schema's owner (so, on a schema owned by `pg_database_owner`, the database owner). A role the
  engine's role is a member of may own one too, but only if it cannot log in and every member of
  it is trusted as well: any other member, or anybody who logs in as it, can act as the owner and
  replace the function. On PostgreSQL 16+ a membership counts only if it lets the engine's role
  use the other one (`INHERIT` or `SET`): a role that the engine's role only administers, which is
  what `CREATEROLE` gives it for every role it creates, is a stranger. When the engine's role is a
  superuser, any other superuser may own one as well: it can already do anything. An object that
  does not exist is not reported here: the triggers and the fingerprint cover an incomplete
  install. The same goes for a table that inherits from `documents`, `commits` or `schema_state`,
  or is a partition of one: it has an owner and privileges of its own.
- No role other than the owner and the trusted roles holds any of these privileges, and `PUBLIC`
  holds none:
  - `EXECUTE` on a capture function. The exception is `EXECUTE` on `vitral_ext_hint` for the roles
    you granted it to (never `PUBLIC`).
  - `INSERT`, `UPDATE`, `DELETE`, `TRUNCATE`, `TRIGGER`, `REFERENCES` or `MAINTAIN` (PostgreSQL 17)
    on the four staging tables, on `commits` and on `schema_state`, and `INSERT`, `UPDATE` or
    `REFERENCES` on single columns of them. A foreign key to one of them would make the flush's
    deletes fail. A role that can `DELETE` the fingerprint in `schema_state` makes every process
    reinstall the capture and announce a change to every table at its next round, which is a cheap
    way to keep the engine busy; `TRIGGER` on it runs code as the engine, because the install
    writes that row as the engine.
  - `TRIGGER` on `documents`: a trigger runs as whoever writes next, the capture's owner included.
  - `UPDATE` on the sequences those tables own (`ext_pending_seq_seq`, the two of `commits`):
    `setval` to the maximum makes every write that takes a number from them fail. The same on
    `ext_wide_last` and `ext_wide_throttled`: `setval` on the first can push the time of the last
    table-wide commit into the future, so that every one sleeps for the whole interval, or into the
    past, so that none does. `USAGE` is closed on those two as well: `nextval` on one inflates the
    count of commits that waited, or moves the time of the last by a millisecond.

  A role that the engine's role is a member of is not trusted with a privilege: every other member
  of it holds the privilege too. So a grant to such a role is reported, which matters most on
  hosted platforms, where the admin role is often a member of the API roles and default privileges
  grant those roles everything. A grant to a superuser is not looked at: it can do anything
  anyway. `SELECT`, `USAGE` on any other sequence and the DML grants on `documents` (your writers
  need them) are not looked at either.
- Every trigger on `documents`, `commits` or a staging table (or on a table that inherits from one
  of them) that is not the capture's runs a function owned by a trusted role or by a superuser.
  Whoever owns that function can replace its body, and it runs as whoever writes the table next,
  the capture's owner included. An audit trigger of your own is fine when the engine's role owns
  its function. A trigger that is disabled is not looked at.
- The functions that run as their owner (`vitral_ext_stage`, `vitral_ext_stage_as`,
  `vitral_ext_hint`, `vitral_ext_flush` and the four `vitral_ext_capture_*`) are still `SECURITY
  DEFINER` and still pin `search_path = pg_catalog, <schema>, pg_temp`.

A start refused by the first read has installed nothing and changed nothing. One refused by the
second leaves the capture triggers installed, and they keep staging changes that no engine
drains: fix the list, or unset `VITRAL_EXTERNAL_WRITES` and start, which removes them.

**What the install puts right, the start puts right.** An install that finds the fingerprint it
wants and every trigger in place runs no DDL, so a restore without privileges (which leaves
`PUBLIC` able to execute every function) or a function altered since is not repaired by it. When
the second read finds nothing else wrong than that (`PUBLIC` can `EXECUTE` a function, or a
function lost `SECURITY DEFINER` or its pinned `search_path`) and the engine's role can replace
every capture function (it owns it, belongs to the role that does, or is a superuser), the engine
does not refuse: it logs how many problems it found, runs the install in full whatever the
fingerprint says, and reads again. Only what is left is refused. That is the case after `vitral
backup restore`, so there is nothing to run by hand (see
[Backups](backups.md#what-a-restore-does-to-them)). A grant to another role, a foreign owner or a
function the engine's role cannot replace is not something an install fixes, and refuses as
before. The grant of `vitral_ext_hint` that a restore without privileges takes away is yours to
give again.

The error names each object, who owns it or who holds the privilege, and the statement to run:
`ALTER FUNCTION ... OWNER TO`, `ALTER TABLE ... OWNER TO`, `REVOKE ...`, `DROP TRIGGER ...` (or
`ALTER FUNCTION ... OWNER TO` for the trigger's function), or `ALTER FUNCTION ... SECURITY DEFINER
SET search_path = ...`. The objects are left in place. An install that runs puts back the revokes
on `PUBLIC` and the `SECURITY DEFINER` settings itself; it cannot change an owner or revoke from
another role. When Postgres refuses an install or a repair (SQLSTATE `42501`, `must be owner of
function ...` or `permission denied for function ...`), the error adds who owns what (only that:
the objects the engine's role does not own and cannot act as the owner of, not the grants), and
for `permission denied for schema ...` that the engine's role needs `USAGE` and `CREATE` on the
schema. A database restored by another role with `pg_restore --no-owner` is caught here even
though its fingerprint matches (see [Backups](backups.md#what-a-restore-does-to-them)). The
[watchdog](#the-watchdog) repeats the check while the engine runs, and only reports: it does not
run the install for these. The check reads the catalogs only: it takes no lock on `documents`. It
does not read the bodies of the functions. A superuser can do anything and is outside it, as
everywhere else on this page.

**A role that writes every table is warned about, not refused.** A member of `pg_write_all_data`
(PostgreSQL 14+) or `pg_maintain` (PostgreSQL 17+) writes or locks every table without a grant,
the capture's own included. It gains no way to run code as the engine's role, but it can lose,
forge or delay deliveries and write `commits`. The membership is cluster-wide, and often belongs to
another application on the same cluster or to a role the platform manages, so it does not stop the
start: the engine logs a warning that names each member and the `REVOKE` that removes it, and the
[watchdog](#the-watchdog) logs the same and counts the members in `ext_owner_warnings`, a gauge of
their own that no alert reads. They are not in `ext_owner_problems`, so a deployment that accepts
them does not keep that alert firing, and a real problem that comes later still changes it.
Superusers, the roles the check trusts, and roles that cannot connect to this database (no
`CONNECT`) are left out. Members that you cannot change (a platform's admin role, say) are yours
to accept.

**Default privileges.** `ALTER DEFAULT PRIVILEGES ... GRANT ... ON TABLES` (or `FUNCTIONS`,
`SEQUENCES`) for the engine's role, or for a role the platform created it with, grants on every
object that role creates. The install removes every privilege of any role but the owner on the
staging tables, their sequences and the functions it creates in that run (it looks at what exists
before it starts), in the same transaction, so such defaults cannot make the first start refuse,
nor an upgrade that has to drop and create a function. What exists already keeps its grants: the
`EXECUTE` on `vitral_ext_hint` that you granted, or a `SELECT` on a staging table that you gave a
monitoring role. Defaults still matter for objects the install does not create, `documents`,
`commits` and `schema_state` among them (a default `GRANT ALL ON TABLES` gives a writer role
`TRIGGER` on `documents` and `DELETE` on the fingerprint),
and for a capture installed by an older version: there, fix the defaults first (`\ddp` in `psql`
shows them; `ALTER DEFAULT PRIVILEGES FOR ROLE <engine role> [IN SCHEMA <schema>] REVOKE ALL ON
TABLES FROM <role>`, and the same for `SEQUENCES` and `FUNCTIONS`), then run the `REVOKE`
statements the error lists.

**An owner the engine's role cannot act as.** The schema's owner (or a member of it) is accepted as
the owner of the objects, but that does not let the engine's role maintain them: only the owner, a
member of it or a superuser can replace a function or alter a table. When the engine's role is
none of those, the start goes on with a warning in the log that lists each such object, and the
capture works. That is the case for a database restored by a role that is the schema's owner or a
member of it: `public` on PostgreSQL 14 and older is owned by `postgres`, and so is a database
that a superuser owns. On PostgreSQL 15+ with the usual `CREATE DATABASE app OWNER app`, `public`
belongs to `pg_database_owner` and the trusted roles are `app` and its members: a superuser such as
`postgres` that restored with `--no-owner` is in neither set, and the start is **refused**, with
the `ALTER ... OWNER TO` list. Where the start does go on, every later install with another
allowlist, every upgrade that replaces a function and every watchdog repair then fails with
SQLSTATE `42501` until you run the `ALTER ... OWNER TO <engine role>` the warning names; the error
of that install lists the same objects. The `SECURITY DEFINER` functions also run as that owner,
which after such a restore is often a superuser. A superuser engine gets no warning.

Turn it off by unsetting the variable (or `off`): the next start drops the triggers and functions.
The staging tables, the two `commits` columns, the `ext_reconcile_state` table and the two
`ext_wide_*` sequences stay. Turning it
back on after more than 20 hours off therefore rebuilds the derived entries of every table (see
*Restarts* below), because the table remembers when the last pass ended. If the objects are owned by a role other
than the engine's (for example after `pg_restore --no-owner` run by another role) and the engine
may not drop them, the engine logs a warning that says who owns what and **starts anyway**: the
leftover triggers keep capturing until someone drops the `vitral_*` triggers and functions as their
owner (or restores the ownership), and the engine retries at every start. The ownership check above
does not run with the feature off. With the feature on, the same situation means the install cannot
replace the functions: the engine refuses to start, and the error names the objects and the
`ALTER ... OWNER TO` that fixes them.

**Order of rollout.** Upgrade every engine first, then enable. Disable first, then downgrade. An
older engine does not know the new kinds of change record and would re-run too little.

**Upgrading from a release without the limit on table-wide commits.** The install text changed, so
the first start of the new release reinstalls the capture whether or not you changed a setting (the
trigger DDL waits for a lock on `documents` for up to the install's `lock_timeout`, and retries),
and it adds the two `ext_wide_*` sequences. From then on a writer that does many table-wide commits
is slowed to one per second by default (`VITRAL_EXT_WIDE_LOCK_MIN_MS`; `0` restores the old
behavior): see [How often the scope lock is taken](#how-often-the-scope-lock-is-taken).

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
  [the admin route or the SQL function](#telling-the-engine-about-a-change-it-did-not-see)) lists: its index keys, its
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
  lock and waits for any engine commit. Before it asks for that lock it also waits for its turn
  and for the interval since the previous table-wide commit (`VITRAL_EXT_WIDE_LOCK_MIN_MS`), as
  described below. An engine commit does not take that wait, except through a row the writer
  changed (see below).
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
  the [admin route or the SQL function](#telling-the-engine-about-a-change-it-did-not-see) wait. Row-level changes,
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

### How often the scope lock is taken

The delay above is on the delivery side only. At COMMIT a table-wide raw change (`TRUNCATE`, a
statement or transaction over the row or tenant caps, a row whose tenant does not match, or a
table-wide `vitral_ext_hint`) takes the exclusive scope lock, which stops every engine commit while
it is held. `VITRAL_EXT_WIDE_LOCK_MIN_MS` (default `1000`; `0` turns the limit off; more than
`60000` is clamped to it, with a warning at start-up) limits how often that can happen:

1. The COMMIT first takes a lock of its own (an advisory lock, class 58238, keyed by the schema),
   so table-wide commits go through one at a time. It is taken **before** the scope lock, and
   nothing else takes it: an engine commit, a row-level or tenant-level external commit and the
   admin route never wait for it.
2. If the previous table-wide commit took the scope lock less than that many milliseconds ago, the
   COMMIT sleeps for the rest of the interval (`pg_sleep`). The sleep is at most the setting, and
   it holds **no scope lock**, so engine commits that touch none of the rows this writer changed
   go on meanwhile. (One that writes a row this writer inserted, updated or deleted waits for the
   writer's transaction to end: see below.)
3. Then it takes the scope lock and goes on as before.

A COMMIT that holds a lock on `documents` that blocks the engine's own writes (`ACCESS EXCLUSIVE`,
as a `TRUNCATE` takes, or `SHARE`, `SHARE ROW EXCLUSIVE` or `EXCLUSIVE`) skips steps 1 and 2: it
would sleep with that lock held, and every engine read and write of `documents`, subscriptions
included, would wait for the whole sleep. It goes straight to the scope lock, as it did before the
limit existed.

So a writer that commits table-wide changes in a loop is slowed to one per interval, and its COMMIT
is delayed by at most the interval **plus its turn**: with several such writers each waits for
those ahead of it, which is the point. While it waits it still holds its own row locks and
transaction, so keep such transactions short, and batch table-wide writes into one transaction.
The first table-wide commit after a quiet period is not delayed at all. The time is kept in a
sequence (`ext_wide_last`, milliseconds since the epoch) and the count of commits that slept for
the rest of the interval in another (`ext_wide_throttled`; one that only waited for its turn at the
gate is not counted); a sequence does not conflict, so a writer on `REPEATABLE READ` or
`SERIALIZABLE` cannot fail because of it. A rollback does not undo them: the lock was taken. Both
are covered by the [ownership check](#turn-it-on): a role other than the owner that can `UPDATE`
one (`setval`) can push the time forward so that every table-wide commit sleeps, or back so that
none does.

```sql
SELECT to_timestamp(last_value / 1000.0) AS last_table_wide_commit
FROM ext_wide_last WHERE is_called;
SELECT last_value AS commits_that_waited FROM ext_wide_throttled WHERE is_called;
```

What it does not limit, and what it costs:

- **How long the lock is held.** A writer that runs `SET CONSTRAINTS ALL IMMEDIATE` or `PREPARE
  TRANSACTION` after its COMMIT-time step, or simply stays in its transaction, holds the exclusive
  lock until that transaction ends. The [watchdog](#the-watchdog) logs such a holder (a prepared
  transaction included) and counts it in `ext_wide_lock_long_holds`, and cancels nothing. The fix is
  on the writer's role: `idle_in_transaction_session_timeout` and `statement_timeout` (and
  `lock_timeout`), as in [What the writer must know](#what-the-writer-must-know). It also reports a
  writer that holds the **shared** scope lock for long, which row-level flushes under `SET
  CONSTRAINTS ALL IMMEDIATE` leave held to the end of the transaction, but only while a request
  for the exclusive lock is waiting for it: Postgres queues every later shared request, so every
  engine commit, behind that waiting request, so the engine is stopped as surely as by an
  exclusive holder. A long shared hold nobody waits for is how such a writer works, and is not
  reported.
- **The gap between two holds.** The interval runs from the moment the previous table-wide commit
  **took** the lock, not from when it let it go. If a holder keeps the lock longer than the interval
  (deferred checks that run after the COMMIT-time step, a slow COMMIT), the next table-wide commit
  takes it as soon as it is free, and the engine is promised no gap between the two. The limit is on
  how often the lock is taken, not on how much of the time it is held.
- **Writers that do not cooperate.** The limit holds back a careless writer, not a hostile one.
  `pg_advisory_xact_lock(58234, 0)` can be called by any role (`PUBLIC` has `EXECUTE` on it unless
  you revoked it), so a writer can take the scope lock directly, with no gate and no sleep; the
  documented `SET CONSTRAINTS ALL IMMEDIATE` path does the same. So can a writer that locks the
  table itself (`LOCK TABLE documents IN SHARE MODE`), because a COMMIT that holds such a lock
  skips the gate (see above); that costs the writer more than it saves, since it blocks every
  engine write to `documents` for as long as it holds the lock, but it is a way around the limit.
  The engine does not trust a setting a session can write: the gate is skipped only for a
  transaction that the lock table (`pg_locks`) shows holding the scope lock, or a blocking lock
  on `documents`. Writers are trusted with `documents` as before (see
  [What it does not do](#what-it-does-not-do)); the watchdog finds a long hold, whoever causes it.
- **Engine commits that touch a row the waiting writer changed.** An engine mutation writes its
  document rows before it asks for the scope lock. If it writes a row the waiting writer inserted,
  updated or deleted, Postgres makes it wait for that writer's transaction to end: the writer's
  turn at the gate plus its sleep, and with several writers queued that is the sum of their
  intervals. The mutation holds one of the engine's pool connections the whole time. It does not
  deadlock with the gate (the engine holds no scope lock yet, and the writer then needs only the
  scope lock), but it is a wait: engine commits never wait for the *gate* itself, only for the rows
  of a writer that is in it.
- **`lock_timeout` and `statement_timeout` run during the wait.** They cover the wait for the gate
  and the sleep, not only the lock waits that were already there. With several writers that commit
  table-wide changes in a loop, each waits about its number in the queue times the interval, so a
  `lock_timeout` of 5 s on a role turns those COMMITs into rollbacks where they used to succeed.
  Size the timeouts for the queue, or batch the table-wide writes into one transaction.
- **DDL on `documents`.** While a writer sleeps it holds a row-exclusive lock on `documents`. A
  reinstall (the watchdog's, or an upgrade; its `DROP TRIGGER` needs `ACCESS EXCLUSIVE`) queues
  behind it, and every engine query on `documents` then queues behind the reinstall's request until
  the install's short `lock_timeout` gives up and it retries. This was true of any long writer
  transaction; a long interval widens the window. Keep `VITRAL_EXT_WIDE_LOCK_MIN_MS` small
  (the default is 1 s) on a deployment that reinstalls often.
- **A transaction that already holds the scope lock**, shared or exclusive, from an earlier flush
  of its own (it ran `SET CONSTRAINTS ALL IMMEDIATE` and was row-level first, then widened) skips
  the wait: asking for the gate while holding the scope lock would invert the lock order and could
  deadlock with the writer that holds the gate. It is the case the `ALL IMMEDIATE` advice already
  warns against.
- **Other schemas.** The limit is **per schema** (the gate is keyed by the schema), but the scope
  lock is shared by the whole database. With several engine schemas in one database, each schema
  allows one table-wide commit per interval, and every one of them stops the engines of all the
  schemas while it is held.
- **The admin route** (`POST /admin/external-write`) and engine mutations that touch a whole table
  take the exclusive lock without the gate. They are the operator's and the engine's own.

The lock order is gate, then scope lock, then tenant locks. A writer that waits for the gate holds
none of them, and a holder of the gate asks for the scope lock only, so the gate adds no wait
cycle of its own. Waits through row locks (an engine mutation that waits for a row an external
transaction wrote) can still form a cycle with the scope lock, as before; Postgres reports it as
`deadlock detected` and aborts one transaction.

`/metrics` has two counters. `ext_wide_commits` counts the table-wide and global changes of raw
writes the engine has seen: one per table of a commit (each table of a transaction that went
table-wide counts), and one for a global change. `ext_wide_delayed` counts, of those, the ones that
arrived within the delay of their scope's last delivery and so were held for a later wake, whether
they started the hold or joined one already waiting. A held change that a newer one supersedes still
counts, and the one delivered when the wake fires is not counted again. With the delay off it stays
at 0. The `ext_wide_flood` [alert](alerts.md) warns when more than 30 arrive per minute for two
minutes.

## The watchdog

The install is checked at start-up, but the objects can change while the engine runs: someone runs
`ALTER TABLE documents DISABLE TRIGGER ...`, a superuser drops a trigger, a migration recreates
`documents`. Every `VITRAL_EXT_WATCHDOG_SECS` (default 60; `0` turns it off) a background task reads
the catalogs, on a connection of its own, and checks that:

- the four statement triggers on `documents` and the constraint trigger on `ext_mark` exist and are
  `ENABLE ALWAYS`;
- the functions `vitral_ext_hint` and `vitral_ext_stage_as` exist, with the argument list of the
  install, and are `SECURITY DEFINER`: one that is not is logged and the capture is reinstalled,
  but nothing is announced, because no write was missed. A function that was dropped comes back
  **without its grants**: grant `EXECUTE` on `vitral_ext_hint` to your writer roles again (see [In
  the writer's own transaction](#in-the-writers-own-transaction)), or their calls fail with
  `42501`;
- a fingerprint is recorded for the install, and, if it is not the one this configuration
  produces, that it is not a different process's (see
  [Processes with different settings](#processes-with-different-settings));
- no role other than the engine's (and the schema's owner) can `CREATE` in the engine's schema;
- the capture objects are owned by a trusted role, nobody else can call the functions or write the
  staging tables, and the functions that run as their owner still do (the check start-up makes, in
  [Privileges](#turn-it-on)).
- the sequences `ext_wide_last` and `ext_wide_throttled` exist: one that was dropped is logged and
  the capture is reinstalled like a missing hint function (nothing is announced), because a
  table-wide COMMIT fails without them;
- no session other than the engine's, and no prepared transaction, has held the exclusive scope
  lock for a transaction older than 30 seconds, nor the shared one while a request for the
  exclusive one waits (see below).

**A missing or disabled trigger, or no recorded fingerprint** is logged as an error that names
what is wrong, and the capture is reinstalled with the install of start-up: the same advisory lock,
`lock_timeout` and retries, and the same check of the SQL tenant key. The one difference is that
the repair does not run the privilege check that start-up does, which refuses exactly when a role
can `CREATE` in the schema: the objects are already there, and leaving the capture broken would not
make that exposure smaller. The exposure is reported separately (below). Then:

- Writes made while the capture was off were **not recorded one by one** and cannot be recovered
  from here. To make up for it, the engine announces **one global change**, the one a `TRUNCATE`
  records, with a rebuild: every subscriber re-runs, and the [reconciler](#indexes-search-and-vectors)
  rebuilds the index, search and vector entries of every table that has them, from the current
  rows. That includes a table that was emptied while the capture was off, which a per-table
  announcement could not know about. The announcement is delivered like any other global change,
  so it can wait up to `VITRAL_EXT_GLOBAL_MIN_SECS` behind an earlier one.
- If the repair fails (the objects belong to another role, an object of the install was replaced by
  something that conflicts with it, the database is out of reach), the engine logs it, counts it in
  `ext_watchdog_failures`, **keeps running** and tries again at the next round. Until then the
  capture stays as it was found. The announcement is owed from the round that finds the capture
  broken, not from the repair: a repair whose install committed but whose check afterwards failed
  (no connection from the pool, for example), and a repair that worked but whose announcement
  failed, are both announced at the next round that finds the capture healthy.
- **The announcement that is owed is kept in memory only.** If the process stops or crashes after
  the repair committed and before the announcement was made, nothing remembers it: the next start
  finds a healthy capture and announces nothing. After such a restart, with a repair in the log
  and no announcement after it (its log line starts "announced a change to every table"), send
  [one `table` hint for each table](#telling-the-engine-about-a-change-it-did-not-see) that live
  queries read, with the rebuild on. The route refuses `*` as a table, so it takes one request per
  table.

**What a repair costs.** It is not free, so size the interval for it and think before you `DISABLE
TRIGGER` on purpose:

- The `DROP`/`CREATE TRIGGER` statements take an `ACCESS EXCLUSIVE` lock on `documents`. Writes
  to it queue behind them for up to `lock_timeout` (then the install retries).
- The global announcement makes **every** subscriber re-run once, in every tenant, and makes the
  reconciler resync every document of every table with an index, a search index or a vector index
  and sweep entries that no document owns. On a large database that is minutes of reconciler work,
  not seconds. With several processes on the same schema, each one that sees the same broken
  capture announces once, so the cost is multiplied. `ext_watchdog_disagreements` has no alert: watch
  it during a rolling deploy.

**A role that can `CREATE` in the schema** is logged as an error that names the roles, and counted
in `ext_schema_create_exposed`: a gauge with the number of such roles as of the last round (`0`
when none). The engine does not stop, and it does not revoke anything. A repair made in the same
round reinstalls the `SECURITY DEFINER` functions all the same (see above): fix the privilege, or
the functions stay exposed.

**An object another role owns or can use** (a function, staging table, `documents`, `commits` or
`schema_state` with a foreign owner; an extra `EXECUTE`, write, column or `TRIGGER` grant, including
one to a role the engine's role is a member of; `UPDATE`, or `USAGE` on the two sequences of the
limit, on a sequence; a trigger of another role's function on `documents` or `commits`; a function
that is no longer `SECURITY DEFINER` or has another `search_path`) is logged as an error that lists
each problem with the statement that fixes it, and counted in `ext_owner_problems`: a gauge with
the number of problems as of the last round (`0` when there are none). It is logged again only when
the list changes, and once more when it is empty again. The watchdog **does not reinstall** for it:
a repair cannot change an owner, and a role that does not own the objects cannot replace them. The
engine does not stop and does not change owners or privileges, so the capture keeps working while
you fix it, but a function that runs as another role is only as trustworthy as that role. A repair
made in the same round for a missing trigger runs first, and puts back the revokes and the
`SECURITY DEFINER` settings if the engine's role owns the functions; the check then reads what is
left. The grant of `vitral_ext_hint` to a role is not a problem. With the checks off
(`VITRAL_EXT_WATCHDOG_SECS=0`) a change is not seen until the next start.

**A member of `pg_write_all_data` or `pg_maintain` that can connect to the database**, which
start-up only warns about, is logged once as a warning (again when the list changes) and counted in
`ext_owner_warnings`, apart from the problems above.

**A long hold of the scope lock** is logged once for each transaction (the backend's pid, role,
`application_name` and the age of its transaction) and counted in `ext_wide_lock_long_holds`, a
gauge with the number of such backends and prepared transactions as of the last round. The check
reads `pg_locks` for the advisory lock `(58234, 0)`, held in exclusive mode, or in shared mode while
a request for the exclusive mode is waiting (every engine commit then queues behind that request;
a shared hold that nobody waits for is how row-level writers work and is not reported), and
`pg_stat_activity` for the sessions that do not carry the engine's `application_name`; the age is
that of the **transaction**, not of the lock, and a later long transaction of the same backend is
logged again. (A session
whose `application_name` starts with `vitral-engine` is taken for the engine's own and is not
reported, as everywhere in this feature.) A **prepared transaction** has no backend: it is found
through `pg_prepared_xacts`, logged by its identifier (`gid`) and owner, and its age is the time
since `PREPARE TRANSACTION`. It keeps the lock until `COMMIT PREPARED` or `ROLLBACK PREPARED`, which
no timeout of the writer's role will do for you. Nothing is cancelled or terminated: the engine does
not know whether the writer is stuck or busy. The role the engine connects as needs to see the
other roles' sessions (a superuser, or a member of `pg_read_all_stats`); without that
`pg_stat_activity` hides their start times and no session is reported. The check cannot tell a
healthy `0` from that case, so the engine logs once at start-up when its role has neither. The real
fix is on the writer's role:

```sql
ALTER ROLE loader SET idle_in_transaction_session_timeout = '30s';
ALTER ROLE loader SET statement_timeout = '60s';
```

The same round copies the number of table-wide commits that slept for the limit
(`VITRAL_EXT_WIDE_LOCK_MIN_MS`) into the `ext_wide_throttled` gauge. The two reads do not depend on
each other: if one cannot run (the sequence is gone and could not be repaired, say), the other still
does, and each failure is counted in `ext_watchdog_check_errors`.

### Processes with different settings

The install is one per schema, so **every process that runs against the same schema must use the
same `VITRAL_EXTERNAL_WRITES` and `VITRAL_EXT_*` settings and the same version**: a separately
deployed worker, the old and the new process of a rolling deploy. The fingerprint depends on the
allowlist, the row and tenant caps and the install SQL of the version. At start-up the last process
to boot installs its own, as before.

The watchdog does not turn a disagreement into a loop. When every trigger is in place and the
recorded fingerprint is another one that was written **after** this process's own install, another
process installed its configuration. The writes are being captured, just with that process's
settings, so this process does not reinstall its own over it (the other would put its own back at its
next round, with the cost above each time) and announces nothing. It logs an error once for each
such install, counts it in `ext_watchdog_disagreements`, and carries on. Make the settings equal
(restart the process that is out of date) and the next start settles it. A fingerprint that
differs without a later install time (for example `schema_state` restored from an older backup)
is not another process: it is repaired like a missing trigger.

### Timing and counters

The latency is the interval: a trigger that is disabled can stay so, and the writes made meanwhile
go unrecorded, for up to `VITRAL_EXT_WATCHDOG_SECS` plus the time of the repair. Shorten it if that
is too long; each round costs a few small catalog queries. The first check comes one interval after
start-up (start-up itself checked everything).

A check that cannot run (the 4 s statement timeout, no connection in 5 s) is not a broken capture.
It is logged and counted in `ext_watchdog_check_errors`, and only when the checks fail for three
rounds in a row does the engine count a failure in `ext_watchdog_failures` (and again for each
further round, while it lasts).

`/metrics` counters:

- `ext_watchdog_checks`: rounds.
- `ext_watchdog_repairs`: reinstalls this process ran after a round found the capture broken. It
  is not counted when another process put the capture back first (the repair then finds it
  healthy and changes nothing; the announcement is still made), nor when the check after the
  install failed (that one is a failure, below, and is still announced). A reinstall that only
  put back a missing hint function counts here too, although no capture broke, so it also fires the
  `ext_capture_broken` alert.
- `ext_watchdog_failures`: a repair (including one whose check after the install failed) or an
  announcement that failed, or a round from the third in a row in which the checks could not run;
  one per failure, so a round can count more than one.
- `ext_watchdog_check_errors`: checks that could not run.
- `ext_watchdog_disagreements`: installs by another process with other settings that the watchdog
  found.
- `ext_schema_create_exposed`: the gauge above. `POST /metrics` resets the counters but leaves it
  alone until the next round.
- `ext_owner_problems`: the gauge of the ownership and privilege problems above. Left alone by
  `POST /metrics` too. A check that could not run is counted in `ext_watchdog_check_errors`, not
  here.
- `ext_owner_warnings`: the gauge of the roles that can connect and reach every table through
  `pg_write_all_data` or `pg_maintain`. Rewritten at each round and left alone by `POST /metrics`.
  No alert: it stays at the number of members you accepted.
- `ext_wide_throttled`: a gauge, the database's count of table-wide commits that slept for the rest
  of `VITRAL_EXT_WIDE_LOCK_MIN_MS` since the install (the sequence resets with a reinstall that
  recreates it); a commit that only waited for its turn at the gate is not counted. Rewritten at
  each round, so it needs the watchdog on; `POST /metrics` leaves it alone. No alert.
- `ext_wide_lock_long_holds`: a gauge, the backends and prepared transactions found holding the
  exclusive scope lock, or the shared one while a request for the exclusive one waits, in a
  transaction older than 30 seconds (above): the age is that of the transaction, not of the lock.
  `0` when none, and also `0` when the engine's role cannot see other roles' sessions (see above).
  No alert.
- `ext_commits`: external commits the drain has seen: raw writes, and announcements from the admin
  route and the watchdog; the reconciler's own commits are not counted.

The `ext_capture_broken`, `ext_schema_exposed` and `ext_owner_problems` [alerts](alerts.md) are
critical: the first fires on a repair or a failure in the window, the second while a role can
`CREATE`, the third while an object has a wrong owner or grant. A short database stall does not
fire the first.

## Telling the engine about a change it did not see

Some writes never reach the triggers: a bulk load run after `ALTER TABLE documents DISABLE
TRIGGER`, a restore, a migration, a table that is not in `VITRAL_EXTERNAL_WRITES`. Subscribers keep
their old result and the index, search and vector entries stay as they were. Once the write is
done, say so with one request. (The [watchdog](#the-watchdog) only announces a change when it finds a trigger still off at one
of its rounds, every `VITRAL_EXT_WATCHDOG_SECS`. A load run as `DISABLE TRIGGER`, load, `ENABLE
TRIGGER` that finishes between two rounds is never seen, so always announce such a load yourself.
To keep the triggers off for longer, run the engine with `VITRAL_EXT_WATCHDOG_SECS=0` meanwhile.)

There are two ways to say so. A process that holds the admin token sends the request below. A
writer that is already in a transaction on the database can instead
[call a SQL function](#in-the-writers-own-transaction) next to its writes, so the announcement
commits with them.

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
rebuild to the ids you list. Subscribers of other tenants are not re-run by the hint itself; with `rebuild`, an id that now belongs to another tenant also re-runs that tenant's readers once its entries are rebuilt. Use a `rows` hint to save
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

### In the writer's own transaction

`vitral_ext_hint` does the same from SQL, for a writer that has a transaction open: a load made
while the triggers are disabled (see above), or any write the triggers cannot see. Call it next to
the writes:

```sql
BEGIN;
-- ... writes the triggers do not see ...
SELECT vitral_ext_hint('orders', 'acme', ARRAY['o1', 'o2']);   -- or just ('orders', 'acme')
COMMIT;
```

```
vitral_ext_hint(table_name text, tenant_id text default null,
                ids text[] default null, rebuild boolean default true) returns void
```

The arguments mean what the route's fields mean (`table`, `tenantId`, `ids`, `rebuild`), with the
same limits (a table of at most 128 bytes, a tenant or an id of at most 256, at most 1000 ids, no
control characters) and the same scopes: `ids` and a tenant limit only the rebuild and re-run the
whole tenant's subscribers, a tenant alone re-runs that tenant's, and a null tenant or `'*'` is
table-wide (and `ids` then need a tenant; an empty `tenant_id` or an empty `ids` array is refused,
as the route refuses them). A call that breaks a rule fails with SQLSTATE `22023` and stages
nothing.

- **It commits with your transaction.** The call only stages the announcement, in the same
  staging tables the triggers use, and the COMMIT-time step writes it as one `commits` row, with
  the locks of any other external commit (the tenant's, or the exclusive scope lock for a
  table-wide hint). If the transaction rolls back, nothing was announced. A route request is sent
  after the data has committed, and one sent too early re-runs subscribers against the old rows;
  here the data and the announcement become visible together. The COMMIT-time step is the one
  described in [What the writer must know](#what-the-writer-must-know): it can wait or fail on a
  lock, and the transaction then rolls back.
- **It is delivered like the route's hint.** The origin is `ext-hint`, or `ext-notify` with
  `rebuild => false`. A transaction that also made captured writes has one commit, and its origin
  is `ext`: the reconciler then rebuilds everything the commit lists, a hint that asked for no
  rebuild included. A table-wide hint is spaced by `VITRAL_EXT_GLOBAL_MIN_SECS` and counts in
  `ext_wide_commits`, and the caps apply as to any transaction: more tenants than
  `VITRAL_EXT_TENANT_CAP` make it table-wide, and more staged changes than `VITRAL_EXT_TXN_ROW_CAP`
  (a call with 600 ids, with the default cap) collapse to one change per tenant, so the rebuild
  covers the tenant and not just the ids.
- **The table must be in `VITRAL_EXTERNAL_WRITES`.** Unlike the route, which is for the operator
  and accepts any document table, the function refuses a table that the setting does not name, and a
  reserved one, and `*`. To announce another table, use the route.

**Who may call it.** Nobody until you grant it: `EXECUTE` is revoked from `PUBLIC`, like every
`vitral_*` function the install creates. Grant it to the roles that write and should announce, and
give them `USAGE` on the engine's schema (a role that can write `documents` has it already):

```sql
GRANT USAGE ON SCHEMA <schema> TO loader;
GRANT EXECUTE ON FUNCTION <schema>.vitral_ext_hint(text, text, text[], boolean) TO loader;
```

The function is `SECURITY DEFINER`, so the caller needs no rights on the staging tables and none on
the staging functions `vitral_ext_stage` and `vitral_ext_stage_as`, which stay closed to every other
role (they accept any list of changes). This function takes no change list: it checks its
arguments, builds the only changes a hint can make (one coarse change for a tenant or table, or one
per id) and stages those. Like the other `SECURITY DEFINER` functions here it pins `search_path =
pg_catalog, <schema>, pg_temp`. So a role with `EXECUTE` can make subscribers re-run and derived
entries be rebuilt, in any tenant of an allowed table, and nothing else: it cannot write or change a
document, cannot read one, and cannot make a client receive anything it could not read.

What it can cost is work, and time under a lock. A re-run of every affected subscription and a
rebuild of what it names. And the scope locks of the COMMIT-time step, which the role decides how
long to hold: it needs no rights on `documents`, so `BEGIN; SET CONSTRAINTS ALL IMMEDIATE; SELECT
vitral_ext_hint('orders');` followed by nothing holds the exclusive scope lock of a table-wide hint
until that transaction ends, and every engine commit waits for it. A tenant hint does the same to
that tenant's commits (and a prepared transaction holds its locks until `COMMIT PREPARED`: see
[What the writer must know](#what-the-writer-must-know)). Set `idle_in_transaction_session_timeout`
and `lock_timeout` on the roles you grant it to, and grant it only to writers you already trust
with `documents`.

**When it refuses.** The hint only stages the announcement; the flush trigger on `ext_mark` delivers
it. If that trigger is missing or not `ENABLE ALWAYS`, the call fails with SQLSTATE `55000` and
stages nothing, so nothing piles up unseen. The mark that arms the flush is a row, written by the
function itself: a session that sets the `vitral.ext_mark` setting by hand cannot make the call skip
it. (An engine that is switched off by a release older than this function drops the triggers and
leaves `vitral_ext_hint` behind, where it refuses. A start of this release with the feature off
drops it, with the rest.) The [watchdog](#the-watchdog) also checks that `vitral_ext_hint` and
`vitral_ext_stage_as` exist, and reinstalls them if one was dropped. A function that comes back this
way has **no grants**: run the `GRANT EXECUTE` above again for the writer roles, or they get
`42501`. The checks of the arguments assume a database in UTF8 (the byte limits are UTF-8 bytes).

## What the writer must know

- Supply `version` on insert (`1`): the column has no default.
- Put `tenantId` in `data`, equal to the `tenant_id` column. A mismatch, or a missing
  `data.tenantId`, makes the change table-wide.
- The writer's COMMIT can now fail or wait where it did not before: `lock_timeout`, `deadlock
  detected` and `statement_timeout` during the COMMIT-time step abort the transaction and roll the
  data back with it (retry as for any serialization failure); under `SERIALIZABLE`, `40001` is
  possible. For a table-wide COMMIT, `lock_timeout` and `statement_timeout` also run during the
  wait for its turn and for the rest of `VITRAL_EXT_WIDE_LOCK_MIN_MS`: with several writers queued
  each waits about its place in the queue times the interval, so a short `lock_timeout` turns those
  COMMITs into rollbacks (see [how often the scope lock is taken](#how-often-the-scope-lock-is-taken)).
- Deferred checks queued after the first captured statement (deferred foreign keys, constraint
  triggers of your own) run after the COMMIT-time step, **while the tenant locks are held**: the
  tenant's engine commits wait for them. Write the captured tables last in a transaction that has
  deferred constraints.
- Do not use `SET CONSTRAINTS ALL IMMEDIATE` or two-phase commit (`PREPARE TRANSACTION`) on
  captured tables. The first makes the step run after every statement (every statement is still
  recorded, but the locks are then held until COMMIT); a prepared transaction keeps its locks until
  `COMMIT PREPARED`. The engine limits how often a table-wide COMMIT can take the exclusive scope
  lock, not how long a writer holds it afterwards: set `idle_in_transaction_session_timeout` and
  `statement_timeout` on writer roles.
- A table-wide COMMIT (empty or mismatched tenant, over the caps, `TRUNCATE`, a hint for a whole
  table) is slowed to one per `VITRAL_EXT_WIDE_LOCK_MIN_MS` (default 1 s) across all writers of the
  schema: its COMMIT waits for its turn and for the rest of the interval (a `TRUNCATE` does not
  wait). Batch such changes into one transaction.
- Writers are trusted: a raw write skips the engine's schema checks, quotas and access rules. They
  are not trusted with the engine role: a writer with DML on `documents` only cannot reach the
  capture helpers (above).
- A document table literally named `*` is an ordinary table. Only the capture's own marker (the
  coarse change the triggers write for `TRUNCATE` and for unattributable writes) counts as a change
  to every table.

### Cost for the writer

Each statement and each commit of a listed table pays a small, roughly fixed cost for the capture
(hundreds of microseconds on a local setup). Many tiny autocommit statements are therefore several
times slower than with the capture off, while statements of a few hundred rows or more, and bulk
loads, cost little. So batch: put many rows in one statement, and many statements in one
transaction, instead of one transaction per row. A statement over `VITRAL_EXT_STMT_ROW_CAP` rows
(or a transaction over `VITRAL_EXT_TXN_ROW_CAP`) is recorded as one coarse change, which is cheap
to capture but re-runs more subscriptions and rebuilds more derived data (see [What is
captured](#what-is-captured)). The engine's own sessions pay little: single-row engine writes show
no measurable slowdown (within noise) unless an external writer saturates the database. Every bulk
statement of the engine on `documents` pays for the rows Postgres collects before the trigger can see that the
session is the engine's. For `INSERT ... SELECT` and `UPDATE` of a few hundred to tens of
thousands of rows, and a `COPY` of ten thousand rows, that stayed within about 10%, which is the
noise of the measurement. It showed only on `DELETE`, which is cheap on its own: about 1.35x to 1.6x at
the largest size tried; at smaller sizes the two tables measured disagreed (no change to about
1.6x). This was measured with one session and the default `work_mem`; concurrent bulk writes and
larger statements were not measured. Turning the feature on
also adds a smaller cost to small statements on tables that are not listed: the trigger fires for
them too and only then sees that the table is out of scope.

## Writer checklist

For anyone who writes to `documents` directly. Each line links to the text above.

- Insert with `version` `1`, and `tenantId` in `data` equal to the `tenant_id` column. A mismatch
  makes the change table-wide ([What the writer must know](#what-the-writer-must-know)).
- Ask for DML on `documents` and nothing else. The staging tables and the `vitral_*` functions are
  not for writers ([Privileges](#turn-it-on)), except `vitral_ext_hint`, which the operator may
  grant you.
- Expect COMMIT to wait or fail on `lock_timeout`, `deadlock detected`, `statement_timeout` or
  `40001`, and retry the whole transaction ([What the writer must know](#what-the-writer-must-know)).
- Write the captured tables last in a transaction that has deferred constraints. Do not use `SET
  CONSTRAINTS ALL IMMEDIATE` or `PREPARE TRANSACTION` on them ([What the writer must
  know](#what-the-writer-must-know)).
- Keep statements and transactions small. Over the row caps a change turns coarse, and the rebuild
  of derived data then costs as much as the table ([What is captured](#what-is-captured),
  [Indexes, search and vectors](#indexes-search-and-vectors)).
- Group batch work into few transactions, and avoid table-wide writes (empty or mismatched tenant,
  `TRUNCATE`): they arrive up to `VITRAL_EXT_GLOBAL_MIN_SECS` late, and a writer that does many of
  them is slowed to one COMMIT per `VITRAL_EXT_WIDE_LOCK_MIN_MS` ([Table-wide changes arrive
  late](#table-wide-changes-arrive-late)). Batch them.
- Set `idle_in_transaction_session_timeout` and `statement_timeout` on your role: the engine does
  not limit how long you hold the scope lock once your COMMIT-time step has run.
- A write the triggers do not see (a table outside the allowlist, `DISABLE TRIGGER`, a restore, a
  migration) is announced after it commits ([Telling the engine about a change it did not
  see](#telling-the-engine-about-a-change-it-did-not-see)), or with `vitral_ext_hint` in the same
  transaction, if the operator granted you `EXECUTE` on it ([In the writer's own
  transaction](#in-the-writers-own-transaction)).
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
are counted from process start, and `POST /metrics` resets them. Five are gauges that a
[watchdog](#the-watchdog) round rewrites (`ext_schema_create_exposed`, `ext_owner_problems`,
`ext_owner_warnings`, `ext_wide_throttled`, `ext_wide_lock_long_holds`) and a reset leaves alone.
The state that outlives a restart is in the tables below.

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
| `ext_wide_throttled` | gauge: table-wide commits that slept for `VITRAL_EXT_WIDE_LOCK_MIN_MS` | Low. Growing means a writer commits table-wide changes in a loop: find it (see the alert below). |
| `ext_wide_lock_long_holds` | gauge: sessions and prepared transactions holding the exclusive scope lock (or the shared one, while a request for the exclusive one waits) in a transaction over 30 s (the age of the transaction, not of the lock) | `0`. |
| `ext_owner_problems` | gauge: ownership and privilege problems of the capture objects (see the alert below) | `0`. |
| `ext_owner_warnings` | gauge: roles that can connect and reach every table through `pg_write_all_data` or `pg_maintain` | `0`, or the members you accepted. No alert. |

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

Besides the watchdog's `ext_capture_broken` and `ext_schema_exposed` (see [the
watchdog](#the-watchdog)), two [alerts](alerts.md) belong to this feature.

**`ext_owner_problems`** (critical): some capture object has an owner or a grant it should not have,
or a function lost its `SECURITY DEFINER` settings. The log line of the watchdog (`vitral: external
writes watchdog: the capture objects are not owned or protected ...`) lists each problem with the
statement that fixes it; run them as the object's owner or a superuser. To look yourself, in the
engine's schema:

```sql
-- who owns what: every row should show the engine's role (or an owner the check accepts: the
-- schema's owner, a member of it, a role the engine's role belongs to)
SELECT p.proname AS object, pg_get_userbyid(p.proowner) AS owner, p.prosecdef AS definer, p.proacl::text AS acl
FROM pg_proc p
WHERE p.pronamespace = (SELECT oid FROM pg_namespace WHERE nspname = current_schema())
  AND p.proname LIKE 'vitral\_%'
UNION ALL
SELECT c.relname, pg_get_userbyid(c.relowner), NULL, c.relacl::text
FROM pg_class c
WHERE c.relnamespace = (SELECT oid FROM pg_namespace WHERE nspname = current_schema())
  AND (c.relname IN ('documents', 'commits', 'schema_state', 'ext_pending', 'ext_mark',
                     'ext_reconcile_state', 'ext_reconcile_skipped')
       -- the sequences of those tables: ext_pending_seq_seq, commits_num_seq, commits_id_seq
       OR (c.relkind = 'S' AND (c.relname LIKE 'ext\_%' OR c.relname LIKE 'commits\_%')))
ORDER BY 1;
-- triggers other than the capture's on the tables it writes: the owner of each function
SELECT c.relname AS "table", t.tgname AS trigger, p.oid::regprocedure AS function, pg_get_userbyid(p.proowner) AS owner
FROM pg_trigger t
JOIN pg_class c ON c.oid = t.tgrelid
JOIN pg_proc p ON p.oid = t.tgfoid
WHERE c.relnamespace = (SELECT oid FROM pg_namespace WHERE nspname = current_schema())
  AND c.relname IN ('documents', 'commits', 'schema_state', 'ext_pending', 'ext_mark',
                    'ext_reconcile_state', 'ext_reconcile_skipped')
  AND NOT t.tgisinternal AND p.proname NOT LIKE 'vitral\_ext\_%';
```

In an ACL, an entry with no role before the `=` is `PUBLIC`. A function should show only the owner
(`owner=X/owner`), plus the roles you granted `vitral_ext_hint` to. After a restore with
`--no-privileges` the ACL is empty (`NULL`) for every function, which means `PUBLIC` can execute it:
a start finds that and puts the revokes and the `SECURITY DEFINER` settings back by running the
install in full as the engine's role (see [Backups](backups.md#what-a-restore-does-to-them)). A
running engine's watchdog only reports it; restart the engine to have it put right. No install
changes an owner.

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
to `POST /admin/external-write`, or to `vitral_ext_hint` in a writer's transaction, with `*` or no
tenant: send a tenant or ids, or fewer calls. The commit does not say which of the two made it;
look for the writers that were granted `EXECUTE` on the function.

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
  the triggers and functions, `vitral_ext_hint` included, so a writer that calls it gets `function
  does not exist` until the feature is on again, and the `GRANT` on it has to be made again.
  Nothing is captured or rebuilt while it is off.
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
  described in [Turn it on](#turn-it-on). One that says the capture objects are not owned or
  protected as the capture needs lists the objects and the statements to run (`ALTER ... OWNER TO`,
  `REVOKE ...`); run them as the owner or a superuser, then start again. A long list of `REVOKE`
  lines on the first start, or again after an upgrade, almost always comes from default privileges
  (`\ddp`): fix them as described in [Turn it on](#turn-it-on) so that the revokes stay. One that
  says `vitral_tenant_key(...)` differs from the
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
record. If you go back with the feature on, the older engine's install replaces the staging function
and the flush and leaves `vitral_ext_hint` and `vitral_ext_stage_as` where they are; the capture
keeps working, and a hint then becomes an ordinary `ext` commit.

Backups and restores of a deployment with the feature on are in
[backups.md](backups.md#direct-postgres-writes-beta).

## What it does not do

- **Derived data lags a little and is rebuilt after the fact** (above): between the external commit
  and the rebuild, an index, search or vector read returns the old entries. A write that is not
  captured (a table outside the allowlist, or one made while a trigger was off, until the
  [watchdog](#the-watchdog) repairs it) is not rebuilt until you
  [announce it](#telling-the-engine-about-a-change-it-did-not-see). The rebuild does not re-check
  the engine's other rules (schema validation, quotas, `access`): the row stays as written.
- Not captured one by one: writes made while a trigger is disabled (`ALTER TABLE ... DISABLE
  TRIGGER`), after a superuser dropped the triggers, or on a `documents` that a migration
  recreated. The [watchdog](#the-watchdog) finds the broken capture within
  `VITRAL_EXT_WATCHDOG_SECS` (default 60 s; never, with `0`), reinstalls it and announces one
  global change: subscribers re-run and derived data is rebuilt, so the result converges, but
  the engine never learns which rows changed, and a write that was made and undone while the
  capture was off leaves no trace. If the repair fails (an ownership problem, for example) the
  capture stays broken, with an error in the log, `ext_watchdog_failures` and the
  `ext_capture_broken` alert, until someone fixes it.
- The watchdog does not read the **bodies** of the capture functions. The recorded fingerprint is
  the hash of the install script, not of what is in the catalog, so a function that its owner or a
  superuser replaced in place (`CREATE OR REPLACE FUNCTION vitral_ext_capture_ins ...`) while the
  triggers stay enabled is not noticed. It checks that the triggers exist and are enabled, not
  that they still do what the engine installed. What it does check is who owns them and who may
  call them (see [Privileges](#turn-it-on)), so the role that could replace one is a role you
  trust.
- The watchdog does not choose between processes with different settings: it leaves the install
  that was written last in place and reports the disagreement (see
  [Processes with different settings](#processes-with-different-settings)).
- Not captured at all: rows applied by logical replication (it fires row triggers only), `files`,
  `auth_sessions` and the other engine tables. For the ones that write `documents`,
  `POST /admin/external-write`, or `vitral_ext_hint` in the writer's transaction, makes
  subscribers and derived data catch up once you say what changed.
- Not measured: a transaction that starts row-level and then widens (the shared scope lock becomes
  exclusive inside one transaction) can deadlock with another such writer and holds up new engine
  commits while it waits; deferred checks queued after the COMMIT-time step run under the tenant
  locks; `SET CONSTRAINTS ALL IMMEDIATE` holds the locks until COMMIT. None loses data silently
  (the writer's transaction aborts and rolls back), but they are failure modes a writer can see.
- No limit on how long a writer holds the exclusive scope lock. How often table-wide COMMITs can
  take it is limited, and their delivery is spaced (see [Table-wide changes arrive
  late](#table-wide-changes-arrive-late)), but each one still stops all engine commits while it
  holds the lock, and still conflicts with the mutations that read the table. A writer that stays
  in its transaction after the COMMIT-time step (`SET CONSTRAINTS ALL IMMEDIATE`, `PREPARE
  TRANSACTION`) holds it until the transaction ends: the watchdog only reports it, and a
  transaction that widens after an earlier flush of its own is not slowed by the limit.
  `idle_in_transaction_session_timeout` and `statement_timeout` on the writer role are the fix.
- One engine replica, as everywhere else in Vitral.
