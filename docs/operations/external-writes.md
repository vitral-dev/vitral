# Writes made directly in Postgres (experimental, off by default)

> **Experimental.** This is a spike: it is off unless you opt in, it has known gaps (see "What it
> does not do"), and its behavior may change. With `VITRAL_EXTERNAL_WRITES` unset the engine behaves
> exactly as before: nothing is installed and nothing changes for writers or readers.

A live query normally re-runs when a Vitral mutation commits. A row of `documents` written some
other way (psql, a worker, an import script) writes no change record, so a running subscription
keeps showing the old result. With this feature on, such writes to the tables you name are recorded
too, and the subscriptions that read them re-run.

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

- two staging tables (`ext_pending`, `ext_mark`), unlogged and empty outside a transaction;
- SQL functions, and four statement-level triggers on `documents` (insert, update, delete,
  truncate; all `ENABLE ALWAYS`) plus one deferred constraint trigger on `ext_mark`;
- two columns on `commits` (`origin`, `wide`), added with constant defaults when the schema is
  applied, whether or not the feature is on.

The engine's database role must own `documents`. The DDL runs under a short `lock_timeout` and
retries, so it does not stall engine writes behind a long transaction. The installed version is
fingerprinted (allowlist, caps, function bodies and privileges), so a boot with the same settings
runs no DDL, and an upgrade of the capture code is applied at the next start.

Before any trigger exists, the install checks that the SQL key used for locking equals the
engine's (`tenant_key`). On a mismatch it refuses to start and leaves nothing installed (the whole
install rolls back). The check also runs at every start when nothing needs installing: if it fails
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

Turn it off by unsetting the variable (or `off`): the next start drops the triggers and functions.
The staging tables and the two `commits` columns stay. If the objects are owned by a role other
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
table, for every tenant. Re-runs always execute under the subscriber's own identity and `access`
rules; the change itself is never sent to a client.

The engine's own writes are not captured again: its sessions carry `application_name`
`vitral-engine` (set when the feature is on) and the trigger returns at once, and as a second
layer the COMMIT-time step discards what it staged if the same transaction already wrote an engine
commit. (A session that merely uses that application name hides its writes; it is a convention,
not a security boundary.)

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

## What it does not do

- **Derived data is not rebuilt.** Index entries (`withIndex`), the search index and vectors are
  maintained by the engine's own writes. A row written from psql leaves them stale, and the
  subscriptions that read through them re-run against the stale entries. Reads by id, `where`
  lists and tenant lists are correct. Until a rebuild step exists, use it for tables read that way.
- Not captured: `ALTER TABLE ... DISABLE TRIGGER`, a superuser dropping the triggers, a migration
  that recreates `documents` (the next start reinstalls), rows applied by logical replication
  (it fires row triggers only), `files`, `auth_sessions` and the other engine tables.
- Not measured: a transaction that starts row-level and then widens (the shared scope lock becomes
  exclusive inside one transaction) can deadlock with another such writer and holds up new engine
  commits while it waits; deferred checks queued after the COMMIT-time step run under the tenant
  locks; `SET CONSTRAINTS ALL IMMEDIATE` holds the locks until COMMIT. None loses data silently
  (the writer's transaction aborts and rolls back), but they are failure modes a writer can see.
- No debounce and no limit on table-wide changes: a writer that keeps committing table-wide changes
  re-runs every subscriber of that table each time, and each one stops all engine commits while it
  holds the scope lock.
- No admin endpoint or SQL function to say "this table changed" yet.
- One engine replica, as everywhere else in Vitral.
