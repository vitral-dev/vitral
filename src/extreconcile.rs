//! Keeps `index_entries`, `search_index` and `vectors` in step with rows of `documents` that were
//! written straight to Postgres (see `extwrites.rs` and `docs/operations/external-writes.md`).
//!
//! The capture records an external write as a `commits` row with `origin = 'ext'`, which re-runs
//! live queries, but the engine's own write path is what maintains the derived tables, and a raw
//! `INSERT` does not run it. This background task does that work afterwards. `POST
//! /admin/external-write` (`exthint.rs`) writes the same kind of commit, with `origin =
//! 'ext-hint'`, for a write the triggers did not see; it is handled exactly like an `ext` commit:
//!
//! - It walks the numbered `ext` and `ext-hint` commits after a persisted cursor
//!   (`ext_reconcile_state`) and uses
//!   them only as a list of `(table, id)`: `commits.changed` is slimmed (values over 128 bytes
//!   become `{"$omitted": true}`, which covers every vector and most searchable text), so the
//!   derived entries are always rebuilt from the **current** row, never from the commit.
//! - Documents are handled in short transactions of at most [`BATCH_DOCS`], sorted by
//!   `(table, id)`. Each one is read `FOR UPDATE` (the row lock an engine write takes, so the two
//!   serialize and the result always matches the latest row) and synced with a full
//!   `search::sync_document_lenient` (which also does `indexes::sync_document`) under a savepoint.
//!   A row that is gone clears its entries. An invalid vector (wrong dimension, not numbers) is
//!   not an error: its `vectors` row is removed, the rest of the document is synced, and the
//!   document is counted in `ext_reconcile_invalid_docs`. If a document fails for another reason
//!   (a database error specific to its content, for example text too long for `tsvector`), the
//!   batch is run again with each document isolated: that document's entries are cleared, it is
//!   counted, and the rest continue. The sync is idempotent, so a crash between a batch and the
//!   cursor update only repeats work.
//! - Any other error on a document (a trigger that fails, anything the database does not attribute
//!   to the content) fails the pass: the cursor stays and the pass is retried. An error that the
//!   database attributes to the statement is counted per document in `ext_reconcile_skipped`
//!   (one row from the first failure), across passes and restarts. An environmental error (no
//!   SQLSTATE, or class 08, 53, 55, 57 or 40: a lost connection, a timeout, a lock not available,
//!   a shutdown) fails the pass but is never counted. At `quarantine_after` failed passes in a row
//!   (default 5; `attempts >= quarantine_after`) the document is quarantined
//!   (`ext_reconcile_quarantined`, a per-process counter): its derived entries are left as they
//!   are (clearing them could hide a loss), and it is still tried by a commit that names it and by
//!   every table walk, without being able to fail the pass. A later successful sync removes it
//!   (`DELETE FROM ext_reconcile_skipped` does the same by hand). A content error on a quarantined
//!   document clears its entries and counts it as invalid, as for any other document.
//! - A coarse change (`id: "*"`, from a statement over the row cap, an untrusted tenant or a
//!   transaction over its cap) is rebuilt per table (and tenant, when it names one): the table's
//!   documents are walked by id in batches, then the entries whose document no longer exists are
//!   deleted in bounded batches. `TRUNCATE` (a global change), and a reconciler that has been away
//!   longer than the retained commit history, rebuild every table that declares an index, a
//!   search or a vector.
//!
//! **When subscribers see fresh entries.** The `ext` commit itself re-runs the subscribers as soon
//! as it is numbered, but at that moment the derived entries may still be old. So the work is also
//! announced with an `ext-reconcile` commit: one coarse change per `(table, tenant)` touched.
//! Fan-out treats it like any other commit and re-runs the subscriptions that read that table for
//! that tenant, now against the new entries. A batch of individual documents writes its own
//! `ext-reconcile` commit in the same transaction as its writes; a table rebuild writes none per
//! batch and announces once, after the last one. The commit takes the same advisory locks an engine
//! commit takes (document row locks first, tenant locks last), so a mutation that read an index
//! before a per-document batch and validates after it conflicts and runs again; against a table
//! rebuild a mutation conflicts only with that last step. Between the two commits a subscriber of
//! an index, a search or a vector read can see one result computed from old entries; the second
//! run converges. Point reads and lists never depend on the entries and are right from the first
//! run. `ext-reconcile` commits are never walked by this task, and nothing is written for a table
//! that declares no index, search or vector.
//!
//! One worker at a time: a session-level advisory lock on a dedicated connection (per schema) makes
//! a second engine on the same database wait. Everything here only runs when the feature is on.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sqlx::{Connection as _, PgConnection, PgPool, Postgres, Transaction};
use tokio::sync::watch;

use crate::anno::{self, Change, Scope};
use crate::db::{Mode, Session};
use crate::extwrites::Config;
use crate::isolate::Fail;
use crate::metrics::{self, Counter};
use crate::registry::Registry;
use crate::sequence::Kick;

/// Class of the session-level advisory lock that makes one engine the reconciler (two-integer
/// form, with a hash of the schema as the second part: advisory locks are database-wide and
/// several engines can share a database, each in its own schema). Distinct from the scope and
/// tenant classes of `mutate.rs` (58234, 58235) and from the install lock of `extwrites.rs`.
const LOCK_CLASS: i32 = 58_237;

/// Documents per transaction.
pub const BATCH_DOCS: usize = 100;

/// `ext` commits read per pass.
const COMMITS_PER_PASS: i64 = 50;

/// Fallback poll: the task is also woken whenever this process numbers commits.
const POLL: Duration = Duration::from_secs(1);

/// Wait after a failed pass.
const BACKOFF: Duration = Duration::from_secs(2);

/// If the reconciler has not completed a pass for this long, the `commits` rows it would have
/// walked may already be pruned (the engine keeps 24 hours), so it rebuilds everything instead of
/// trusting the cursor.
const GAP_SECS: i64 = 20 * 3600;

/// Orphan entries deleted per statement.
const SWEEP_BATCH: i64 = 1000;

/// What a pass returns when the engine is shutting down.
const STOPPED: &str = "stopped";

type Shared = Arc<Mutex<Registry>>;

/// Starts the task when the feature is on; does nothing otherwise.
pub fn spawn(
    pool: PgPool,
    registry: Shared,
    kick: Arc<Kick>,
    cfg: &Config,
    mut cancel: watch::Receiver<bool>,
) {
    if !cfg.enabled() {
        return;
    }
    let worker = Worker {
        pool,
        registry,
        kick: Arc::clone(&kick),
        quarantine_after: i32::try_from(cfg.quarantine_after).unwrap_or(i32::MAX),
    };
    tokio::spawn(async move {
        // Held for as long as this task is the reconciler; closing the connection releases it.
        let mut leader: Option<PgConnection> = None;
        loop {
            if *cancel.borrow() {
                break;
            }
            if let Some(conn) = leader.as_mut()
                && conn.ping().await.is_err()
            {
                leader = None;
            }
            if leader.is_none() {
                leader = take_lead(&worker.pool).await;
            }
            let mut wait = POLL;
            if leader.is_some() {
                match worker.pass(&cancel).await {
                    Ok(true) => continue,
                    Ok(false) => {}
                    Err(err) if err == STOPPED => break,
                    Err(err) => {
                        metrics::bump(Counter::ExtReconcileErrors, 1);
                        eprintln!(
                            "vitral: external writes reconcile: {}",
                            crate::envvars::logged(&err)
                        );
                        wait = BACKOFF;
                    }
                }
            }
            let stop = tokio::select! {
                changed = cancel.changed() => changed.is_err() || *cancel.borrow(),
                _ = kick.reconcile_notified() => false,
                _ = tokio::time::sleep(wait) => false,
            };
            if stop {
                break;
            }
        }
    });
}

async fn take_lead(pool: &PgPool) -> Option<PgConnection> {
    let mut conn = PgConnection::connect_with(&*pool.connect_options())
        .await
        .ok()?;
    let got: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1, hashtext(current_schema()))")
        .bind(LOCK_CLASS)
        .fetch_one(&mut conn)
        .await
        .ok()?;
    got.then_some(conn)
}

fn db_err(err: sqlx::Error) -> String {
    err.to_string()
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// A document to reconcile. `tenants` are the tenants its changes named (the one it was in and
/// the one it is in now): all of them are announced, whatever the live row says. The first is
/// also the hint for a row that no longer exists (the live row's own tenant is used otherwise).
struct Doc {
    table: String,
    id: String,
    tenants: Vec<String>,
}

/// What the commits of one pass ask for.
#[derive(Default)]
struct Work {
    /// Every table (a global change, or an undecodable commit).
    global: bool,
    /// Tables with a coarse change, with the tenants it names (`*`: all of them).
    tables: BTreeMap<String, BTreeSet<String>>,
    /// Individual documents, sorted by `(table, id)`, with every tenant their changes name (the
    /// change's own first, if it names one).
    docs: BTreeMap<(String, String), Vec<String>>,
}

#[derive(Default)]
struct Done {
    reconciled: u64,
    invalid: u64,
}

fn coarse(change: &Change) -> bool {
    [change.before.as_ref(), change.after.as_ref()]
        .into_iter()
        .flatten()
        .any(anno::is_unknown)
}

fn has_derived(registry: &Registry, table: &str) -> bool {
    if !registry.indexes_for(table).is_empty() {
        return true;
    }
    let (searches, vectors) = registry.fields_for(table);
    !searches.is_empty() || !vectors.is_empty()
}

/// Why a batch failed. `doc` names the document when its own sync failed with an error that says
/// nothing about its content (those failures are counted towards a quarantine).
struct BatchFail {
    msg: String,
    doc: Option<(String, String)>,
}

impl From<String> for BatchFail {
    fn from(msg: String) -> Self {
        Self { msg, doc: None }
    }
}

/// A quarantined document that failed again and was left as it is. `counts`: the error says
/// something about the document (see [`counts_against_document`]), so it is counted.
struct Left {
    msg: String,
    counts: bool,
}

/// Whether a failed sync is counted towards quarantining the document. Only an error the database
/// attributes to the statement or the data counts. No SQLSTATE (a lost connection, a pool
/// timeout) and the environmental classes do not: connection (08), resources (53), operator
/// intervention (57, which includes `57014` statement timeout) and object not in prerequisite
/// state (55, which includes `55P03` lock not available), and transaction rollback (40). Those
/// fail the pass and it is retried with the cursor in place.
fn counts_against_document(sqlstate: Option<&str>) -> bool {
    sqlstate.is_some_and(|state| {
        !["08", "53", "57", "55", "40"]
            .iter()
            .any(|class| state.starts_with(class))
    })
}

/// Longest `last_error` kept in `ext_reconcile_skipped`.
const LAST_ERROR_CHARS: usize = 500;

struct Worker {
    pool: PgPool,
    registry: Shared,
    kick: Arc<Kick>,
    /// Failed passes in a row on one document before it is set aside.
    quarantine_after: i32,
}

impl Worker {
    fn registry(&self) -> std::sync::MutexGuard<'_, Registry> {
        self.registry.lock().unwrap_or_else(|err| err.into_inner())
    }

    /// Every table that declares an index, a search index or a vector index.
    fn derived_tables(&self) -> BTreeSet<String> {
        let registry = self.registry();
        let plan = registry.plan();
        registry
            .all_indexes()
            .into_iter()
            .map(|(table, _, _)| table)
            .chain(plan.searches.into_iter().map(|(table, _, _)| table))
            .chain(plan.vectors.into_iter().map(|(table, _, _)| table))
            .collect()
    }

    /// One pass: the commits after the cursor, up to [`COMMITS_PER_PASS`]. `true` if there may be
    /// more right away.
    async fn pass(&self, cancel: &watch::Receiver<bool>) -> Result<bool, String> {
        let started = Instant::now();
        let state: Option<(i64, i64)> = sqlx::query_as(
            "SELECT cursor, extract(epoch FROM now() - scanned_at)::bigint \
             FROM ext_reconcile_state",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        let (cursor, age) = match state {
            Some(state) => state,
            None => {
                sqlx::query("INSERT INTO ext_reconcile_state (id) VALUES (true) ON CONFLICT DO NOTHING")
                    .execute(&self.pool)
                    .await
                    .map_err(db_err)?;
                (0, 0)
            }
        };
        if age > GAP_SECS {
            return self.rebuild_after_gap(cancel).await.map(|()| true);
        }
        let rows: Vec<(i64, Value, f64)> = sqlx::query_as(
            "SELECT num, changed, (extract(epoch FROM clock_timestamp() - at) * 1000)::float8 \
             FROM commits WHERE origin IN ('ext', 'ext-hint') AND num > $1 ORDER BY num LIMIT $2",
        )
        .bind(cursor)
        .bind(COMMITS_PER_PASS)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let Some(last) = rows.last().map(|(num, _, _)| *num) else {
            // Idle: say we are alive, at most once a minute.
            sqlx::query(
                "UPDATE ext_reconcile_state SET scanned_at = now() \
                 WHERE scanned_at < now() - interval '1 minute'",
            )
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
            return Ok(false);
        };
        let more = rows.len() as i64 == COMMITS_PER_PASS;
        let work = self.plan(&rows);
        self.run(work, cancel).await?;
        sqlx::query(
            "UPDATE ext_reconcile_state SET cursor = GREATEST(cursor, $1), scanned_at = now()",
        )
        .bind(last)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        let spent = started.elapsed();
        for (_, _, lag_ms) in &rows {
            metrics::EXT_RECONCILE_LAG
                .record(Duration::from_secs_f64(lag_ms.max(0.0) / 1000.0) + spent);
        }
        Ok(more)
    }

    /// The tables and documents that the commits changed, keeping only tables that have something
    /// derived to maintain.
    fn plan(&self, rows: &[(i64, Value, f64)]) -> Work {
        let registry = self.registry();
        let mut work = Work::default();
        for (_, changed, _) in rows {
            // A commit that does not decode says nothing about what changed.
            let Ok(changes) = crate::db::changes_from(changed) else {
                work.global = true;
                continue;
            };
            for change in changes {
                let coarse = coarse(&change);
                if coarse && change.table == anno::GLOBAL {
                    work.global = true;
                } else if !has_derived(&registry, &change.table) {
                    continue;
                } else if coarse && !anno::is_row_hint(&change) {
                    // (A hint that names ids is coarse for subscribers but lists documents: it
                    // takes the branch below, so only those documents are rebuilt.)
                    work.tables
                        .entry(change.table)
                        .or_default()
                        .insert(change.tenant_id);
                } else {
                    // The old tenant's subscribers read the entry of the document under its old
                    // tenant; they have to hear that it is gone (`before` / `after` keep their
                    // tenant even when a big document is slimmed).
                    let tenants = work.docs.entry((change.table, change.id)).or_default();
                    let named = [change.before.as_ref(), change.after.as_ref()]
                        .into_iter()
                        .flatten()
                        .filter_map(|doc| doc.get("tenantId").and_then(Value::as_str))
                        .filter(|tenant| !tenant.is_empty())
                        .map(str::to_string);
                    for tenant in std::iter::once(change.tenant_id).chain(named) {
                        if !tenants.contains(&tenant) {
                            tenants.push(tenant);
                        }
                    }
                }
            }
        }
        if work.global {
            work.tables.clear();
            work.docs.clear();
        } else {
            // A table rebuilt for every tenant covers its listed documents.
            let all: BTreeSet<&String> = work
                .tables
                .iter()
                .filter(|(_, tenants)| tenants.iter().any(|t| t.is_empty() || t == anno::ALL_TENANTS))
                .map(|(table, _)| table)
                .collect();
            let all: BTreeSet<String> = all.into_iter().cloned().collect();
            work.docs.retain(|(table, _), _| !all.contains(table));
        }
        work
    }

    async fn run(&self, work: Work, cancel: &watch::Receiver<bool>) -> Result<(), String> {
        if work.global {
            return self.rebuild_everything(cancel).await;
        }
        let docs: Vec<Doc> = work
            .docs
            .into_iter()
            .map(|((table, id), tenants)| Doc { table, id, tenants })
            .collect();
        // Table-level work first: it can be long, and the documents are cheap to redo after it.
        let mut touched = BTreeSet::new();
        for (table, tenants) in &work.tables {
            let everyone = tenants.iter().any(|t| t.is_empty() || t == anno::ALL_TENANTS);
            if everyone {
                self.resync_docs(table, None, cancel).await?;
                touched.insert((table.clone(), anno::ALL_TENANTS.to_string()));
            } else {
                for tenant in tenants {
                    self.resync_docs(table, Some(tenant), cancel).await?;
                    touched.insert((table.clone(), tenant.clone()));
                }
            }
            self.sweep_orphans(table).await?;
            metrics::bump(Counter::ExtReconcileResyncs, 1);
        }
        self.announce_alone(&touched).await?;
        // Sorted by (table, id) already: the BTreeMap order.
        for chunk in docs.chunks(BATCH_DOCS) {
            if *cancel.borrow() {
                return Err(STOPPED.into());
            }
            self.batch_retrying(chunk, false).await?;
        }
        Ok(())
    }

    /// Rebuilds every table with derived structures, then announces it once.
    async fn rebuild_everything(&self, cancel: &watch::Receiver<bool>) -> Result<(), String> {
        let tables = self.derived_tables();
        for table in &tables {
            self.resync_docs(table, None, cancel).await?;
            self.sweep_orphans(table).await?;
            metrics::bump(Counter::ExtReconcileResyncs, 1);
        }
        let touched = tables
            .into_iter()
            .map(|table| (table, anno::ALL_TENANTS.to_string()))
            .collect();
        self.announce_alone(&touched).await
    }

    /// The reconciler was away longer than the commits it walks are kept: rebuild everything and
    /// start from the newest commit.
    async fn rebuild_after_gap(&self, cancel: &watch::Receiver<bool>) -> Result<(), String> {
        metrics::bump(Counter::ExtReconcileGaps, 1);
        eprintln!(
            "vitral: external writes reconcile: no completed pass for over {} hours; rebuilding \
             the derived entries of every table that declares an index, a search or a vector",
            GAP_SECS / 3600
        );
        // Read before the rebuild: a commit that lands during it is walked normally afterwards.
        let newest: i64 = sqlx::query_scalar("SELECT coalesce(max(num), 0)::bigint FROM commits")
            .fetch_one(&self.pool)
            .await
            .map_err(db_err)?;
        self.rebuild_everything(cancel).await?;
        sqlx::query("UPDATE ext_reconcile_state SET cursor = GREATEST(cursor, $1), scanned_at = now()")
            .bind(newest)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    /// Walks the documents of `table` (of one tenant, or all) by id, in batches.
    async fn resync_docs(
        &self,
        table: &str,
        tenant: Option<&str>,
        cancel: &watch::Receiver<bool>,
    ) -> Result<(), String> {
        let mut after: Option<String> = None;
        loop {
            if *cancel.borrow() {
                return Err(STOPPED.into());
            }
            let rows: Vec<(String, String)> = sqlx::query_as(
                "SELECT id, tenant_id FROM documents WHERE table_name = $1 \
                 AND ($2::text IS NULL OR tenant_id = $2) AND ($3::text IS NULL OR id > $3) \
                 ORDER BY id LIMIT $4",
            )
            .bind(table)
            .bind(tenant)
            .bind(&after)
            .bind(BATCH_DOCS as i64)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
            let Some(last) = rows.last().map(|(id, _)| id.clone()) else {
                return Ok(());
            };
            let full = rows.len() == BATCH_DOCS;
            let docs: Vec<Doc> = rows
                .into_iter()
                .map(|(id, tenant)| Doc {
                    table: table.to_string(),
                    id,
                    tenants: vec![tenant],
                })
                .collect();
            self.batch_retrying(&docs, true).await?;
            if !full {
                return Ok(());
            }
            after = Some(last);
        }
    }

    /// Deletes the entries of `table` whose document is gone, in bounded statements.
    async fn sweep_orphans(&self, table: &str) -> Result<(), String> {
        let has_vectors = !self.registry().fields_for(table).1.is_empty();
        for (rows, column) in [
            ("index_entries", "doc_id"),
            ("search_index", "id"),
            ("vectors", "id"),
        ] {
            // The `vectors` table exists only when a scene declares a vector index.
            if rows == "vectors" && !has_vectors {
                continue;
            }
            loop {
                let gone = sqlx::query(&format!(
                    "DELETE FROM {rows} WHERE ctid = ANY(ARRAY( \
                       SELECT x.ctid FROM {rows} x WHERE x.table_name = $1 \
                         AND NOT EXISTS (SELECT 1 FROM documents d \
                                         WHERE d.table_name = x.table_name AND d.id = x.{column}) \
                       LIMIT $2))"
                ))
                .bind(table)
                .bind(SWEEP_BATCH)
                .execute(&self.pool)
                .await
                .map_err(db_err)?
                .rows_affected();
                if gone == 0 {
                    break;
                }
            }
        }
        // A quarantined or failing document that no longer exists has nothing left to wait for.
        sqlx::query(
            "DELETE FROM ext_reconcile_skipped s WHERE s.table_name = $1 AND NOT EXISTS ( \
               SELECT 1 FROM documents d WHERE d.table_name = s.table_name AND d.id = s.id)",
        )
        .bind(table)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }

    /// One batch, and if it fails (a deadlock, a lost connection, or one document the database
    /// cannot store entries for) once more with each document isolated. `walk`: the documents come
    /// from a table walk, not from commits that name them. A quarantined document is tried again
    /// either way, without being able to fail the pass.
    ///
    /// A document whose sync fails in the isolated run with an error that counts against it (see
    /// [`counts_against_document`]) is counted in `ext_reconcile_skipped`. At `quarantine_after`
    /// failed passes in a row it is quarantined: its entries are left as they are, and the batch
    /// runs again without it failing, so the cursor can move on.
    async fn batch_retrying(&self, docs: &[Doc], walk: bool) -> Result<(), String> {
        // Documents counted in this call: the rerun that follows must not count them again.
        let mut counted = BTreeSet::new();
        loop {
            let first = match self.batch(docs, false, walk, &counted).await {
                Ok(done) => return finish(&done),
                Err(first) => first,
            };
            tokio::time::sleep(Duration::from_millis(200)).await;
            match self.batch(docs, true, walk, &counted).await {
                Ok(done) => return finish(&done),
                Err(second) => {
                    if let Some((table, id)) = &second.doc {
                        let attempts = note_failure(&self.pool, table, id, &second.msg).await?;
                        self.log_failure(table, id, &second.msg, attempts);
                        if attempts == self.quarantine_after {
                            counted.insert((table.clone(), id.clone()));
                            continue;
                        }
                    }
                    return Err(format!("{}; again: {}", first.msg, second.msg));
                }
            }
        }
    }

    fn log_failure(&self, table: &str, id: &str, msg: &str, attempts: i32) {
        let msg = crate::envvars::logged(msg);
        let limit = self.quarantine_after;
        if attempts < limit {
            eprintln!(
                "vitral: external writes reconcile: {table}.{id}: {msg}; failed {attempts} of \
                 {limit} passes in a row before it is set aside"
            );
        } else if attempts == limit {
            metrics::bump(Counter::ExtReconcileQuarantined, 1);
            eprintln!(
                "vitral: external writes reconcile: {table}.{id}: quarantined after {attempts} \
                 failed passes in a row (last error: {msg}); it is skipped until a later sync \
                 succeeds, and its derived entries were left as they are"
            );
        } else {
            eprintln!(
                "vitral: external writes reconcile: {table}.{id}: still failing ({attempts} \
                 times, quarantined): {msg}"
            );
        }
    }

    /// One transaction. `isolate`: a document that fails because of its own content (other than
    /// an invalid vector) has its entries cleared and is counted instead of failing the batch; any
    /// other error still fails it, so the pass is retried and the cursor stays, except for a
    /// quarantined document, which is left as it is. `walk`: a table walk (no `ext-reconcile`
    /// commit per batch). Otherwise the `ext-reconcile` commit is written in this transaction.
    /// `counted`: documents already counted by the caller on this pass, not counted again.
    async fn batch(
        &self,
        docs: &[Doc],
        isolate: bool,
        walk: bool,
        counted: &BTreeSet<(String, String)>,
    ) -> Result<Done, BatchFail> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let mut session = Session::new(Mode::Mutation, now_ms(), Arc::clone(&self.registry));
        let mut done = Done::default();
        let mut touched = BTreeSet::new();
        let failing = failing_docs(&mut tx, docs).await?;
        for doc in docs {
            let attempts = failing.get(&(doc.table.clone(), doc.id.clone())).copied();
            let quarantined = attempts.is_some_and(|n| n >= self.quarantine_after);
            let (mut tenant, data) = lock_row(&mut tx, doc).await?;
            let mut outcome = self
                .sync_one(&mut tx, &mut session, doc, &tenant, data.as_ref(), isolate, quarantined, &mut done)
                .await?;
            if data.is_none() {
                // An engine insert of the same id may have committed between the lock above (which
                // had no row to wait for) and the deletes: look again, and rebuild from that row.
                if let (live, Some(row)) = lock_row(&mut tx, doc).await? {
                    tenant = live;
                    outcome = self
                        .sync_one(&mut tx, &mut session, doc, &tenant, Some(&row), isolate, quarantined, &mut done)
                        .await?;
                }
            }
            if let Some(left) = outcome {
                // Quarantined and still failing: its entries are as they were.
                if !left.counts {
                    eprintln!(
                        "vitral: external writes reconcile: {}.{}: {}; left as it is",
                        doc.table,
                        doc.id,
                        crate::envvars::logged(&left.msg)
                    );
                } else if !counted.contains(&(doc.table.clone(), doc.id.clone())) {
                    let attempts =
                        note_failure(&mut *tx, &doc.table, &doc.id, &left.msg).await?;
                    self.log_failure(&doc.table, &doc.id, &left.msg, attempts);
                }
                continue;
            }
            if attempts.is_some() {
                // It synced (or was cleared): whatever kept it from syncing is over.
                sqlx::query("DELETE FROM ext_reconcile_skipped WHERE table_name = $1 AND id = $2")
                    .bind(&doc.table)
                    .bind(&doc.id)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;
                if quarantined {
                    eprintln!(
                        "vitral: external writes reconcile: {}.{}: synced again, no longer quarantined",
                        doc.table, doc.id
                    );
                }
            }
            done.reconciled += 1;
            touched.insert((doc.table.clone(), tenant));
            for named in &doc.tenants {
                touched.insert((doc.table.clone(), named.clone()));
            }
        }
        if !walk {
            announce_in(&mut tx, &touched).await?;
        }
        tx.commit().await.map_err(db_err)?;
        if !walk && !touched.is_empty() {
            self.kick.sequence_soon();
        }
        Ok(done)
    }

    /// Rebuilds the entries of one document from `data` (`None`: remove them), in a savepoint.
    /// `Ok(None)`: done. `Ok(Some(left))`: only for a `tolerate`d (quarantined) document whose
    /// sync failed with an error that does not classify it as invalid; nothing changed for it. A
    /// content error (`Fail::User`, class 22 or 54) is handled the same way for a `tolerate`d
    /// document as in an isolated run: its entries are cleared and it is counted as invalid.
    #[allow(clippy::too_many_arguments)]
    async fn sync_one(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        session: &mut Session,
        doc: &Doc,
        tenant: &str,
        data: Option<&Value>,
        isolate: bool,
        tolerate: bool,
        done: &mut Done,
    ) -> Result<Option<Left>, BatchFail> {
        let mut savepoint = tx.begin().await.map_err(db_err)?;
        session.last_sqlstate = None;
        let synced = crate::search::sync_document_lenient(
            &mut savepoint,
            session,
            &doc.table,
            &doc.id,
            tenant,
            data,
        )
        .await;
        let msg = match synced {
            Ok(invalid) => {
                savepoint.commit().await.map_err(db_err)?;
                if !invalid.is_empty() {
                    done.invalid += 1;
                    eprintln!(
                        "vitral: external writes reconcile: {}.{}: invalid vector in {}; its \
                         vector entry was removed",
                        doc.table,
                        doc.id,
                        invalid.join(", ")
                    );
                }
                return Ok(None);
            }
            Err(Fail::Retry) => {
                return Err(format!("{}.{}: deadlock or serialization failure", doc.table, doc.id).into());
            }
            Err(Fail::User(msg)) => msg,
            // Only an error about the document itself (data exception, program limit exceeded:
            // an index key or a text that is too big) is isolated. A timeout or a lost connection
            // says nothing about the document, and clearing its entries would be a silent loss.
            Err(Fail::Internal(msg))
                if (isolate || tolerate)
                    && session
                        .last_sqlstate
                        .as_deref()
                        .is_some_and(|state| state.starts_with("22") || state.starts_with("54")) =>
            {
                msg
            }
            // Any other error: the pass fails. If it counts against this document it is counted
            // until the document is quarantined; after that the document is left as it is and the
            // batch goes on. An environmental error is never counted.
            Err(Fail::Internal(msg)) => {
                let counts = counts_against_document(session.last_sqlstate.as_deref());
                if tolerate {
                    savepoint.rollback().await.map_err(db_err)?;
                    return Ok(Some(Left { msg, counts }));
                }
                return Err(BatchFail {
                    msg: format!("{}.{}: {msg}", doc.table, doc.id),
                    doc: counts.then(|| (doc.table.clone(), doc.id.clone())),
                });
            }
        };
        savepoint.rollback().await.map_err(db_err)?;
        if !isolate && !tolerate {
            return Err(format!("{}.{}: {msg}", doc.table, doc.id).into());
        }
        // This document alone cannot be synced: leave no stale entry behind.
        eprintln!(
            "vitral: external writes reconcile: {}.{}: {msg}; its entries were removed",
            doc.table, doc.id
        );
        let mut clear = tx.begin().await.map_err(db_err)?;
        session.last_sqlstate = None;
        let cleared = crate::search::sync_document(
            &mut clear, session, &doc.table, &doc.id, tenant, None, None,
        )
        .await;
        if cleared.is_err() {
            let counts = counts_against_document(session.last_sqlstate.as_deref());
            if tolerate {
                clear.rollback().await.map_err(db_err)?;
                return Ok(Some(Left { msg, counts }));
            }
            return Err(BatchFail {
                msg: format!("{}.{}: {msg}", doc.table, doc.id),
                doc: counts.then(|| (doc.table.clone(), doc.id.clone())),
            });
        }
        clear.commit().await.map_err(db_err)?;
        done.invalid += 1;
        Ok(None)
    }

    /// The `ext-reconcile` commit on its own (after a table rebuild, whose batches do not write
    /// one each).
    async fn announce_alone(&self, touched: &BTreeSet<(String, String)>) -> Result<(), String> {
        if touched.is_empty() {
            return Ok(());
        }
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        announce_in(&mut tx, touched).await?;
        tx.commit().await.map_err(db_err)?;
        self.kick.sequence_soon();
        Ok(())
    }
}

fn finish(done: &Done) -> Result<(), String> {
    metrics::bump(Counter::ExtReconciledDocs, done.reconciled);
    metrics::bump(Counter::ExtReconcileInvalidDocs, done.invalid);
    metrics::bump(Counter::ExtReconcileBatches, 1);
    Ok(())
}

/// The documents of `docs` that failed a pass before (and not since), with the failed passes in a
/// row.
async fn failing_docs(
    tx: &mut Transaction<'_, Postgres>,
    docs: &[Doc],
) -> Result<BTreeMap<(String, String), i32>, String> {
    let tables: Vec<&str> = docs.iter().map(|doc| doc.table.as_str()).collect();
    let ids: Vec<&str> = docs.iter().map(|doc| doc.id.as_str()).collect();
    let rows: Vec<(String, String, i32)> = sqlx::query_as(
        "SELECT table_name, id, attempts FROM ext_reconcile_skipped \
         WHERE (table_name, id) IN (SELECT * FROM unnest($1::text[], $2::text[]))",
    )
    .bind(&tables)
    .bind(&ids)
    .fetch_all(&mut **tx)
    .await
    .map_err(db_err)?;
    Ok(rows
        .into_iter()
        .map(|(table, id, attempts)| ((table, id), attempts))
        .collect())
}

/// Counts one more failed pass on a document; returns the passes in a row so far.
async fn note_failure<'e>(
    db: impl sqlx::PgExecutor<'e>,
    table: &str,
    id: &str,
    error: &str,
) -> Result<i32, String> {
    let last: String = crate::envvars::logged(error)
        .chars()
        .take(LAST_ERROR_CHARS)
        .collect();
    sqlx::query_scalar(
        "INSERT INTO ext_reconcile_skipped (table_name, id, attempts, last_error) \
         VALUES ($1, $2, 1, $3) \
         ON CONFLICT (table_name, id) DO UPDATE SET \
           attempts = ext_reconcile_skipped.attempts + 1, \
           last_error = EXCLUDED.last_error, last_at = now() \
         RETURNING attempts",
    )
    .bind(table)
    .bind(id)
    .bind(last)
    .fetch_one(db)
    .await
    .map_err(db_err)
}

/// Locks the live row of `doc` the way an engine write does: it waits for a write in flight, and
/// the entries written after come from the row as it is now. Without a row, the tenant is the
/// hint the change gave.
async fn lock_row(
    tx: &mut Transaction<'_, Postgres>,
    doc: &Doc,
) -> Result<(String, Option<Value>), String> {
    let row: Option<(String, Value)> = sqlx::query_as(
        "SELECT tenant_id, data FROM documents WHERE table_name = $1 AND id = $2 FOR UPDATE",
    )
    .bind(&doc.table)
    .bind(&doc.id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_err)?;
    Ok(match row {
        Some((tenant, data)) => (tenant, Some(data)),
        None => (doc.tenants.first().cloned().unwrap_or_default(), None),
    })
}

/// Writes one `ext-reconcile` commit with a coarse change per `(table, tenant)`, under the locks
/// an engine commit would take. An empty or `*` tenant makes it wide (every tenant, the exclusive
/// scope lock), as the capture does for a change it cannot attribute.
async fn announce_in(
    tx: &mut Transaction<'_, Postgres>,
    touched: &BTreeSet<(String, String)>,
) -> Result<(), String> {
    if touched.is_empty() {
        return Ok(());
    }
    let wide = touched
        .iter()
        .any(|(_, tenant)| tenant.is_empty() || tenant == anno::ALL_TENANTS);
    let tenants: Vec<String> = if wide {
        Vec::new()
    } else {
        touched
            .iter()
            .map(|(_, tenant)| tenant.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    };
    let scope = if wide {
        Scope::All
    } else {
        Scope::Tenants(tenants.clone())
    };
    crate::mutate::lock_scope(tx, &scope)
        .await
        .map_err(|err| format!("{err:?}"))?;
    let marker = json!({"$unknown": true});
    let changes: Vec<Change> = touched
        .iter()
        .map(|(table, tenant)| Change {
            table: table.clone(),
            id: "*".into(),
            tenant_id: if tenant.is_empty() {
                anno::ALL_TENANTS.to_string()
            } else {
                tenant.clone()
            },
            before: Some(marker.clone()),
            after: Some(marker.clone()),
        })
        .collect();
    sqlx::query(
        "INSERT INTO commits (changed, tenants, wide, origin) VALUES ($1, $2, $3, 'ext-reconcile')",
    )
    .bind(sqlx::types::Json(&changes))
    .bind(&tenants)
    .bind(wide)
    .execute(&mut **tx)
    .await
    .map_err(db_err)?;
    Ok(())
}
