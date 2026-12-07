# Scheduled backups and restore

The engine backs up **the Postgres database and the files in `FILE_ROOT`** together, on a schedule,
with retention, to a local directory and (optionally) to an S3-compatible bucket (R2, S3, MinIO,
B2…). Each backup is verified when it finishes and touches the file watched by the `backup_stale`
alert.

## What is in a backup

`vitral-YYYYMMDDTHHMMSSZ/` (UTC; `-0002`, `-0003`… if two land in the same second).

| file | what it is |
|---|---|
| `db.dump` | `pg_dump --format=custom --no-owner` of **the whole database** (including `vector` and any other schema) when the engine uses `public`; otherwise only the engine's schema. Taken from an exported snapshot (`pg_export_snapshot`, `REPEATABLE READ READ ONLY`), so it is consistent even with concurrent writes. |
| `files.zip` | all of `FILE_ROOT` except `incoming/` (half-finished uploads) and `.vitral-restore/` (restore staging and the tree kept from the previous restore), uncompressed. Files stored in a bucket (`s3:` rows) are not included. |
| `manifest.json` | `format`, `name`, `createdAt`, `database`, `schema`, `engineVersion`; SHA-256 and size of each part; documents per table, a digest of all documents (from the same snapshot as the dump), `ready` files, last commit; `files.count` and `files.missing` |

`pg_dump` includes the `auth_*` engine tables (sessions, refresh-token hashes, password PHC strings, verified emails, challenge hashes, signing-key ciphertext, rate-limit counters, auth audit). Those rows are hashes and ciphertext, plus email addresses and user ids. `vitral export` does not include those engine tables. If document rows use a reserved name, export fails and names them instead of leaving them out. See [auth-area.md](auth-area.md).

The backup is written to `NAME.partial/`, verified there and only then renamed. A directory without
`.partial` is complete and verified. One that fails verification is deleted and does not take a
retention slot. Stale `.partial` directories older than 6 h are removed when pruning. In S3 the
manifest is uploaded last: without a manifest the backup does not count.

The database goes first and files second. A file uploaded between the two parts is an extra
(harmless); one deleted and swept right in between is missing and counted in `files.missing` (the
backup log says so).

The `vitral env` variables travel **encrypted** inside the dump: restoring them requires the same
`VITRAL_MASTER_KEY`. Keep it separately (a secrets manager), not next to the backup.

## Configuration

| variable | default | what it does |
|---|---|---|
| `VITRAL_BACKUP_CRON` | unset (no scheduled backups) | 5-field cron schedule, UTC. `0 9 * * *` = 3:00 a.m. in Monterrey (UTC−6). Requires `DATABASE_URL`. |
| `VITRAL_BACKUP_DIR` | `./data/backups` (`/data/backups` in the image) | local backup directory (a volume separate from `FILE_ROOT`) |
| `VITRAL_BACKUP_KEEP` | `7` | how many **complete** backups to keep (local and in S3; integer ≥ 1). A backup with missing files (`files.missing`) is kept only while it is newer than the KEEP-th complete one, so it never causes an older complete backup to be deleted |
| `VITRAL_BACKUP_S3_BUCKET` | unset | when set, each backup is also uploaded to the bucket |
| `VITRAL_BACKUP_S3_ENDPOINT` | — (required with a bucket) | `https://<account>.r2.cloudflarestorage.com`, `https://s3.us-east-1.amazonaws.com`, … (path-style; must be `http://` or `https://`) |
| `VITRAL_BACKUP_S3_REGION` | `auto` | SigV4 signing region (`auto` for R2; the bucket's region on AWS) |
| `VITRAL_BACKUP_S3_PREFIX` | `vitral/` | key prefix: `PREFIX/vitral-…/db.dump`. A trailing `/` is added; an empty value falls back to `vitral/`. |
| `VITRAL_BACKUP_S3_ACCESS_KEY_ID`, `VITRAL_BACKUP_S3_SECRET_ACCESS_KEY` | — (required with a bucket) | credentials (scoped to that bucket) |
| `VITRAL_PG_DUMP`, `VITRAL_PG_RESTORE` | `pg_dump`, `pg_restore` (in the image, `/usr/lib/postgresql/17/bin/…`) | binary paths (version 17, the server's version, or newer) |
| `VITRAL_ALERT_BACKUP_FILE` | unset | a good backup writes `<createdAt RFC 3339>\n<name>\n` here; `backup_stale` checks the file's age (mtime) |

The configuration is validated on every engine start-up: a malformed cron (it must have exactly 5
fields), a half-configured S3 (`VITRAL_BACKUP_S3_BUCKET is set but X is missing`), a bad endpoint or
`VITRAL_BACKUP_KEEP` that is not an integer ≥ 1 (`VITRAL_BACKUP_KEEP: must be an integer ≥ 1`) prevents the
engine from starting.

Only an engine **with the worker** (the normal server process) runs scheduled backups. With several
replicas, only one takes each turn (`backup_runs`) and keeps it with a heartbeat every minute. If
that replica dies mid-run (deploy, OOM), another one takes the turn over once the 10-minute lease
expires (the scheduler checks every 5 minutes, so in practice 10–15 minutes after the last
heartbeat). A turn missed because the engine was down runs at start-up if it was within the last
24 h, so a restart at cron time does not skip the day's backup. A turn that failed is not
repeated: `backup_stale` reports it. `backup_runs` rows older than 90 days are deleted.

The order is: verified local backup, local pruning, upload to S3 and S3 pruning. If S3 fails, the
local disk is still pruned and the alert file is not touched, so `backup_stale` fires (an error
while pruning S3 is only logged). Each part is uploaded with a single PUT, up to 5 GiB per part in
S3/R2. A larger part fails with a clear error before any upload (there is no multipart) and the
local backup stays.

The transaction that exports the snapshot runs without `statement_timeout` or
`idle_in_transaction_session_timeout` (only that transaction), so a large database or a long
`pg_dump` does not get cut off.

## On a container platform

1. The engine image needs `pg_dump`/`pg_restore` 17. The official image (`Dockerfile`) installs
   `postgresql-client-17` from the PGDG repository (`apt.postgresql.org`). Without it the backup
   fails and says so in the log.
2. Mount a persistent volume for backups, e.g. `/data/backups`, separate from the `FILE_ROOT` one.
3. Service variables:
   ```
   VITRAL_BACKUP_CRON=0 9 * * *
   VITRAL_BACKUP_DIR=/data/backups
   VITRAL_BACKUP_KEEP=7
   VITRAL_ALERT_BACKUP_FILE=/data/backups/.last-ok
   # optional, an off-server copy:
   VITRAL_BACKUP_S3_BUCKET=vitral-backups
   VITRAL_BACKUP_S3_ENDPOINT=https://<account>.r2.cloudflarestorage.com
   VITRAL_BACKUP_S3_ACCESS_KEY_ID=…
   VITRAL_BACKUP_S3_SECRET_ACCESS_KEY=…
   ```
4. A manual backup from the container's terminal: `vitral backup run`.
5. Your platform's own Postgres backups can keep running; these ones also include the files and the
   verification.

## Commands

With `DATABASE_URL`, `FILE_ROOT` and the variables above:

```bash
vitral backup run                         # one now (uploads/prunes like the scheduled one); prints its path
vitral backup list                        # local and in S3
vitral backup verify latest               # SHA-256 sums, pg_restore --list, ZIP
vitral backup verify latest --restore-into postgres://…/scratch   # full test restore
vitral backup restore latest --yes        # or a name / a path; --from-s3 downloads it first
```

`latest` is the newest local backup (by name) whose manifest matches its directory; with
`--from-s3` it is the newest name in the bucket. Instead of `latest` you can pass a backup name or a
path to a backup directory.

Options:

| option | commands | what it does |
|---|---|---|
| `--restore-into URL` | `verify` | test restore into another (empty) database |
| `--from-s3` | `restore` | download the backup from S3 first |
| `--yes` | `restore` | confirm the restore |
| `--dir PATH` | all | use this directory instead of `VITRAL_BACKUP_DIR` |
| `--no-s3` | all | ignore the S3 configuration (`run` skips the upload and S3 pruning; `list` shows only local backups) |

An option used with the wrong command is an error (`--restore-into only goes with verify`,
`--from-s3 only goes with restore`, `--yes only goes with restore`); an unknown one is
`unknown option: --X`. `vitral backup run` does not use the `backup_runs` turn table.

`verify` checks the SHA-256 sums, that `pg_restore --list` reads the dump and contains table data,
and that the ZIP opens and has `files.count` entries. `verify --restore-into` also restores into
another database (empty, with the `vector` extension available) and compares documents per table,
the digest, the `ready` file count and the last commit with the manifest. The files go to a random
temporary directory that is deleted at the end. Do this from time to time: a backup that was never
restored is not tested.

## Restoring

1. **Stop the engine** (stop its container or service). Restoring with the engine running mixes writes.
2. From a terminal with the same image and variables (on a container platform, a one-off container or
   the stopped service's terminal):
   ```bash
   vitral backup restore latest --yes          # or --from-s3 latest if the server was lost
   ```
   - Without `--yes` it only prints what it would replace and stops. (With `--from-s3` the download
     and its verification happen before that check.)
   - It verifies the backup before touching anything. It checks that the target is the backup's:
     the database in `DATABASE_URL` must have the same name as the one in the manifest, and the
     schema must be the engine's.
   - It extracts the files into `FILE_ROOT/.vitral-restore/restore-<timestamp>-<hex>` (inside
     `FILE_ROOT`, so every later rename stays on that filesystem). If `FILE_ROOT` does not exist
     yet, it is created. If extraction fails, a `FILE_ROOT` this restore just created is removed
     and the previous contents are left as they were. An error during extraction or `pg_restore`
     also removes that `restore-…` directory. A crash (the process dies), not an error, can leave
     it behind: a full copy of the backup's files, or a partial one if the crash was during
     extraction. The next restore warns and leaves it there. After you confirm the restore:
     ```bash
     rm -rf /data/files/.vitral-restore/restore-<timestamp>-<hex>
     ```
     If that was the only thing left under `.vitral-restore`, remove that directory too.
   - `pg_restore --clean --if-exists --no-owner --no-privileges --single-transaction
     --exit-on-error`: replaces every object in the backup. If anything fails, the database stays
     as it was and the extracted files are deleted. `FILE_ROOT` is unchanged.
   - It swaps the contents of `FILE_ROOT` for the extracted tree. `FILE_ROOT` itself is never
     renamed or removed, so this works when that path is a mount point (a Docker named volume on
     `/data/files`, as in `deploy/docker-compose.yml` and the steps in
     [deployment.md](deployment.md)). Renaming the mount fails with "Device or resource busy", and
     a staging directory next to it would be a different filesystem. Only `FILE_ROOT` itself may
     be a mount point. A subdirectory such as `blobs/` on its own mount is not supported: the
     swap fails cleanly and is undone. Each top-level entry except
     `.vitral-restore` is renamed into
     `FILE_ROOT/.vitral-restore/before-restore-<timestamp>-<hex>`, then each entry of the extracted
     tree is renamed into `FILE_ROOT`. Afterwards `incoming/` exists and is empty, and the
     `restore-…` directory is removed. The previous tree stays until you delete it (it is not
     included in later backups):
     ```bash
     rm -rf /data/files/.vitral-restore/before-restore-<timestamp>-<hex>
     ```
     If that was the only thing left under `.vitral-restore`, remove that directory too. A
     `before-restore-…` left by an earlier restore stays put; it is not mixed into the new one.
     If `FILE_ROOT` did not exist, or held nothing besides `.vitral-restore`, there is no
     `before-restore-…` directory.
   - A crash or an error in the middle of that swap leaves `FILE_ROOT/.vitral-restore/SWAP`:
     ```
     phase: moving-aside
     extracted: /data/files/.vitral-restore/restore-…
     previous: /data/files/.vitral-restore/before-restore-…
     ```
     `moving-aside` means the old tree is moving into `previous`. A name still in `FILE_ROOT` (anything
     except `.vitral-restore`) has not moved; a name already in `previous` has. If `previous` is
     missing or still empty, the move has not started and `FILE_ROOT` still has the old files; the
     new tree is complete in `extracted`. `moving-in` means that move finished and the extracted tree
     is moving into `FILE_ROOT`. A name still in `extracted` has not moved; a name already in
     `FILE_ROOT` has. If there was nothing to set aside, the phase is `moving-in` from the start and
     `previous` is `-`. The error from a failed swap prints both paths. Another
     `vitral backup restore` refuses to start while `SWAP` exists. The database is already the
     restored one and is not rolled back.
     To finish, delete `SWAP` and run `vitral backup restore` again on the same backup. That is
     safe in every one of these states: whatever the interrupted swap left (the old tree, a partial
     move, or the extracted copy) stays under `.vitral-restore`, and the new run extracts a fresh
     tree and swaps it in. Do not move `extracted` entries up while old names such as `blobs/` or
     `incoming/` are still in `FILE_ROOT`. `mv` into a directory that already exists nests the new
     tree inside the old one (`blobs/blobs`), and deleting `SWAP` afterwards keeps that mixture.
     To finish by hand instead: in `moving-aside`, first move every remaining `FILE_ROOT` entry
     except `.vitral-restore` into `previous`. Then, in either phase, move each `extracted` entry
     up into `FILE_ROOT` only when that destination name is absent, remove the empty `restore-…`
     directory and delete `SWAP`.
   - It measures documents, digest, `ready` files and last commit again and compares them with the
     manifest. If they differ, it fails with the details. At that point the database and
     `FILE_ROOT` have already been replaced; they are not rolled back.
   - `--from-s3` downloads the backup into a `.partial` directory, verifies it and only then
     replaces the local copy with the same name.
3. Start the engine. Client subscriptions are re-created when they reconnect.

For a new server: create the empty database (with `vector`), set the same variables (including
`VITRAL_MASTER_KEY`), restore and start.

If `VITRAL_EXTERNAL_WRITES` is on, read the next section before you restore.

## Direct Postgres writes (beta)

This applies when the engine runs with [`VITRAL_EXTERNAL_WRITES`](external-writes.md) (beta,
off by default). With it off there is nothing extra in a backup.

### What is in the dump

The capture objects live in the engine's schema, so they are in `db.dump` whether it covers the
whole database or only that schema:

- the five triggers (four on `documents`, one on `ext_mark`) and the `vitral_*` functions;
- the staging tables `ext_pending` and `ext_mark` (unlogged, and empty outside a transaction, so
  they hold no rows), `ext_reconcile_state` (the reconciler's cursor and the time of its last pass)
  and `ext_reconcile_skipped` (failed documents), and the sequences `ext_wide_last` and
  `ext_wide_throttled` (the state of the limit on table-wide commits; a restored value is harmless:
  at worst the next table-wide commit waits once);
- the `ext_capture` row of `schema_state` (the fingerprint of the install), and `commits` with its
  `origin` and `wide` columns (the columns exist whether or not the feature is on) and the commit
  records of the last 24 hours.

The derived tables (`index_entries`, `search_index`, `vectors`) come from the same snapshot as
`documents`, so they agree with it up to the restored cursor. Raw writes the reconciler had not
reached yet are handled once the engine runs with the feature on (step 4 below).

### What a restore does to them

`vitral backup restore` runs `pg_restore --clean --if-exists --no-owner --no-privileges` as the
role in `DATABASE_URL`:

- **They are replaced.** Every object in the dump is dropped and created again. An object that
  exists in your database but not in the dump stays (for a schema-scoped backup, see the next
  item). So if the backup was taken with the feature off, the `vitral_*` functions of the live
  database survive the restore, while the four triggers on `documents` go with the table (it is
  dropped and created again). The staging tables, `ext_reconcile_state` and
  `ext_reconcile_skipped` survive too when the backup is older than the first start with the
  feature on, and so does the trigger on `ext_mark`. A backup taken after that has these tables
  (turning the feature off leaves them in place but drops the trigger on `ext_mark`), so they are
  replaced, and the live `ext_mark` goes with its trigger.
- **A schema-scoped backup.** When the engine's schema is not `public`, the dump holds the schema
  itself, and `pg_restore --clean` drops it without `CASCADE`. If the schema still holds an object
  that is not in the dump (the live `vitral_*` functions or the staging tables, when the backup was
  taken with the feature off), the drop fails with `cannot drop schema … because other objects
  depend on it`. The restore runs in one transaction, so it rolls back and the database stays as it
  was. Before such a restore, remove what the backup lacks: start the engine once with the feature
  off (it drops the triggers and functions), then run `DROP TABLE ext_pending, ext_mark,
  ext_reconcile_state, ext_reconcile_skipped` and `DROP SEQUENCE ext_wide_last,
  ext_wide_throttled` in the engine's schema. A restore of the whole
  database (the engine in `public`) does not drop the schema and is not affected.
- **Ownership.** `--no-owner` makes the role that runs `pg_restore` the owner of everything it
  creates, `documents` included. With `vitral backup restore` that is the engine's role, which is
  what the install needs. If another role restores (a superuser, with `pg_restore --no-owner
  --no-privileges`), that role owns every restored object and, because of `--no-privileges`, the
  engine's role has no access to them, so the engine cannot run. Run the restore as the engine's
  role, add `--role=<engine role>`, or change the owners afterwards.

  With the feature on, the engine checks who owns the capture objects at every start, also when
  the restored fingerprint matches and no DDL runs (see [Privileges](external-writes.md#turn-it-on)).
  After a restore by another role, once the engine's role has access again, it refuses to start and
  lists each `vitral_*` function, each staging table, `documents` and `commits` that the other role
  owns, with the statement to run, for example `ALTER FUNCTION "public".vitral_ext_stage(jsonb,
  text[], boolean) OWNER TO "vitral"` or `ALTER TABLE "public".documents OWNER TO "vitral"`. It
  does this before it installs anything, so the refused start has changed nothing. Run the
  statements as the restoring role or a superuser, and start again. An owner that is the schema's
  owner (or a member of it) is accepted, but if the engine's role is not that owner or a member of
  it, the engine can no longer replace or repair those objects: it starts with a warning, and a
  later install with other settings, an upgrade or a watchdog repair fails with `must be owner`
  until you change the owner to the engine's role. That is the case for `public` on PostgreSQL 14
  and older (owned by `postgres`) and for a database owned by the superuser that restored it. On
  PostgreSQL 15+ with the usual `CREATE DATABASE app OWNER app`, `public` belongs to
  `pg_database_owner`, so the trusted roles are `app` and its members: a superuser that restored
  with `--no-owner` is in neither set, and the start is refused (see
  [Privileges](external-writes.md#turn-it-on)). While the engine runs, the
  [watchdog](external-writes.md#the-watchdog) reports the same problems and does not reinstall.
- **Privileges.** `--no-privileges` skips the grants and revokes of the dump. The DML grants on
  `documents` that your writer roles hold are lost, so every direct writer fails with `permission
  denied` until you grant them again (step 2 below). So is the `EXECUTE` on `vitral_ext_hint` that
  you granted to the roles that call it (grant it again in step 2 if the function was in the
  backup, otherwise after step 4). The `REVOKE EXECUTE ... FROM PUBLIC` the install put on the
  `vitral_*` functions is lost too (see [Privileges](external-writes.md#turn-it-on)). The restored
  fingerprint is the one of the backup, and at the next start the engine runs no DDL when the
  fingerprint matches its settings and all five triggers are present and `ENABLE ALWAYS`, so it
  does not put the revokes back by itself. Its check then finds that `PUBLIC` can call the capture
  functions. When that, and the `SECURITY DEFINER` settings, are all that is wrong, and the
  engine's role owns the functions (it does after `vitral backup restore`), the engine logs it,
  runs the install in full whatever the fingerprint says, and checks again: nothing for you to do.
  When another role owns a function the engine's role cannot replace, or anything else is wrong,
  the start **refuses** and lists each problem with the statement to run (see the ownership
  paragraph above).
- **The cursor and the failed documents.** `ext_reconcile_state` comes back as it was at the
  backup. If the dump has none (the backup is older than the first start with the feature on) the
  live table is left alone, and its cursor can be higher than the restored commit numbers: the
  reconciler reads only commits numbered after the cursor, so it would skip new external commits
  until the numbers pass it. The live `ext_reconcile_skipped` is left alone too, and its rows would
  still count towards quarantining the same documents in the restored data. Step 3 below clears
  both.

### Order

1. Stop the engine and restore (steps 1 and 2 of [Restoring](#restoring)). Keep direct writers
   stopped until step 4 is done.
2. Grant DML on `documents` to the writer roles again, and `EXECUTE` on `vitral_ext_hint` to the
   roles that announce their own changes (the function is in the backup only if it was taken with
   the feature on; otherwise grant it after step 4). The install keeps such a grant when it runs.
3. If the dump has no `ext_reconcile_state` (the backup is older than the first start with the
   feature on), run `DELETE FROM ext_reconcile_state` and `DELETE FROM ext_reconcile_skipped`. The
   engine creates the cursor row again at 0. Otherwise leave both: the reconciler resumes from the
   restored cursor and the restored failure counts.
4. Set `VITRAL_EXTERNAL_WRITES` and start the engine (step 3 of Restoring). If the install the
   backup holds is the one this engine wants, the engine runs it in full anyway to put the revokes
   back (see Privileges above), and the capture is back; if the backup was taken with the feature
   off, or by another version or with other settings, this is an ordinary install. If the function
   `vitral_ext_hint` was not in the backup, run `GRANT EXECUTE ON FUNCTION
   <schema>.vitral_ext_hint(text, text, text[], boolean)` now, to the writer roles that call it
   (the function exists only once the install has run; until then those writers get `42501`).
   Writers can start again.
5. Only for a partial restore, or for raw writes made while the feature was off: announce each
   table whose documents the restore replaced, if live queries read it, with
   `POST /admin/external-write` and `"tenantId": "*"` (the route answers 409 until the feature is
   on, so this comes after step 4):

   ```sh
   curl -sS -H "Authorization: Bearer $VITRAL_ADMIN_TOKEN" \
     -d '{"table":"orders","tenantId":"*"}' https://<deployment>/admin/external-write
   ```

   After a whole-database restore the engine has restarted, so clients read the restored data when
   they reconnect, and the derived tables came back with the documents. The announcement is for
   what a restore does not carry: a partial restore (`pg_restore --data-only`, `-t documents`),
   above all with `--disable-triggers`, which stops the capture for that load, or rows written raw
   while the feature was off before the backup was taken. It rebuilds the derived entries and
   re-runs the subscribers of the table. See [Telling the engine about a change it did not
   see](external-writes.md#telling-the-engine-about-a-change-it-did-not-see).

### After a long stop

The engine keeps commit records for 24 hours, and the reconciler walks them from its cursor to find
what changed. If it has not completed a pass for 20 hours, it does not trust the cursor. It
rebuilds the derived entries of every table that declares an index, a search or a vector, announces
that once and moves the cursor to the newest commit. `ext_reconcile_gaps` counts it, and the log
says so. This happens after an outage of the engine, after the feature was off for that long, and
after a restore of a backup older than 20 hours when the dump holds `ext_reconcile_state`, because
the time of the last pass comes back with it. (After step 3's `DELETE` the row comes back with the
time of the restore, so there is no gap.) The cost is the size of those tables. Tables that declare none are not touched. The
rebuild reads the current rows, so it does not need the commit records that were dropped. Raw
writes made while the engine was down for less than that are still in the commit records and are
handled at the next start. Rows written while the feature was off were never captured: announce
them (see [Turn it off and on](external-writes.md#turn-it-off-and-on)).

