//! Commit numbering without a global lock in the mutation transaction.
//!
//! A mutation inserts its row in `commits` without a number (`num` NULL) and commits: different tenants
//! commit in parallel and Postgres groups their flushes. Then a sequence step numbers the already
//! committed rows in `id` order, in a short transaction under `ADVISORY_LOCK_KEY` (one step at
//! a time for the whole database), and notifies with a single `NOTIFY live`.
//!
//! Why a reader with "num > cursor" does not skip anything: only the steps assign `num`, one at a time,
//! with sequence values greater than all previous ones, and a step starts (takes the
//! lock and a new snapshot) after the previous one committed. All numbers of a step become
//! visible together, at its COMMIT, and before those of any later step. A step that
//! fails leaves a gap that nobody fills afterwards: the reader only sees increasing numbers.
//!
//! The mutation responds with its `num` (the client compares commits): it waits for a step to number it.
//! Waits in one process are grouped: while a step runs, arrivals wait their turn and
//! the next step numbers them all together.
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

use sqlx::{Column, PgPool, Row};
use tokio::sync::Notify;

use crate::limits::ADVISORY_LOCK_KEY;

/// Numbers assigned by this process's latest steps that nobody has picked up yet.
const DONE_MAX: usize = 65_536;

/// After this, `settle` does not start another step: with a stuck pool each attempt holds the turn
/// until `acquire_timeout`, and everyone waiting for the turn would be left queued.
const SETTLE_MAX: Duration = Duration::from_secs(5);

/// Past `SETTLE_MAX`, `settle` only queries the table (the background loop numbers every second)
/// up to this limit; only then does it return an error for an already durable commit.
const SETTLE_GIVEUP: Duration = Duration::from_secs(30);

/// Steps in flight at once per process. The second sends its query while the first is returning:
/// in the database it waits for the lock and runs as soon as the first commits, so the lock does not
/// sit idle during the round trip. The order does not change: each step takes the lock and its snapshot
/// after the previous one's COMMIT.
const IN_FLIGHT: usize = 2;

/// An engine's commit signal (wakes up delivery) and its sequencer.
pub struct Kick {
    live: Notify,
    pass: tokio::sync::Semaphore,
    /// The steps' own connections: without the `test_before_acquire` ping (one more round trip
    /// per step) and without waiting behind mutations in the main pool.
    seq_pool: std::sync::OnceLock<PgPool>,
    background: Notify,
    /// Wakes the external-writes reconciler when a step numbered commits (`extreconcile.rs`).
    /// Nobody waits on it while the feature is off.
    reconcile: Notify,
    done: Mutex<(HashMap<i64, i64>, VecDeque<i64>)>,
}

impl Default for Kick {
    fn default() -> Self {
        Self::new()
    }
}

impl Kick {
    pub fn new() -> Self {
        Self {
            live: Notify::new(),
            pass: tokio::sync::Semaphore::new(IN_FLIGHT),
            seq_pool: std::sync::OnceLock::new(),
            background: Notify::new(),
            reconcile: Notify::new(),
            done: Mutex::new((HashMap::new(), VecDeque::new())),
        }
    }

    /// Completes when a step of this process numbered commits (the reconciler also polls: a step
    /// run by another process does not wake this one).
    pub fn reconcile_notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.reconcile.notified()
    }

    /// Wakes up this process's delivery.
    pub fn notify_one(&self) {
        self.live.notify_one();
    }

    pub fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.live.notified()
    }

    /// Requests a background step (import and file commits, which do not wait for their number).
    pub fn sequence_soon(&self) {
        self.background.notify_one();
    }

    fn seq_pool(&self, pool: &PgPool) -> &PgPool {
        self.seq_pool.get_or_init(|| {
            sqlx::postgres::PgPoolOptions::new()
                .acquire_timeout(crate::limits::acquire_timeout())
                .max_connections(IN_FLIGHT as u32)
                .min_connections(0)
                .test_before_acquire(false)
                .connect_lazy_with((*pool.connect_options()).clone())
        })
    }

    fn take(&self, id: i64) -> Option<i64> {
        self.done.lock().ok()?.0.remove(&id)
    }

    fn remember(&self, assigned: &[(i64, i64)]) {
        if assigned.is_empty() {
            return;
        }
        // The step's NOTIFY arrives too, but local delivery has no reason to wait for it.
        self.live.notify_one();
        self.reconcile.notify_one();
        let Ok(mut done) = self.done.lock() else {
            return;
        };
        let (map, order) = &mut *done;
        for &(id, num) in assigned {
            map.insert(id, num);
            order.push_back(id);
        }
        while order.len() > DONE_MAX {
            if let Some(old) = order.pop_front() {
                map.remove(&old);
            }
        }
    }

    /// The `num` of commit `id`, already committed. Runs (or waits for) a step if needed.
    pub async fn settle(&self, pool: &PgPool, id: i64) -> Result<i64, String> {
        let asked = std::time::Instant::now();
        // The commit is already durable: a transient error is not a failure, so retry.
        let mut last = String::new();
        // At least one own step per call, even if the turn arrives after `SETTLE_MAX`: otherwise
        // the whole queue behind a slow step would time out without anyone numbering.
        let mut passed = false;
        let mut round = 0u32;
        loop {
            round = round.saturating_add(1);
            let timed_out;
            {
                let turn_asked = std::time::Instant::now();
                let _turn = self.pass.acquire().await.map_err(|err| err.to_string())?;
                crate::metrics::SETTLE_TURN.since(turn_asked);
                if let Some(num) = self.take(id) {
                    crate::metrics::SETTLE_WAIT
                        .get(crate::metrics::path())
                        .since(asked);
                    return Ok(num);
                }
                timed_out = passed && asked.elapsed() >= SETTLE_MAX;
                if !timed_out {
                    passed = true;
                    match pass(self.seq_pool(pool)).await {
                        Ok(assigned) => self.remember(&assigned),
                        Err(err) => last = err,
                    }
                    if let Some(num) = self.take(id) {
                        crate::metrics::SETTLE_WAIT
                            .get(crate::metrics::path())
                            .since(asked);
                        return Ok(num);
                    }
                }
            }
            // Another process's step numbered it.
            let num: Result<Option<Option<i64>>, _> =
                sqlx::query_scalar("SELECT num FROM commits WHERE id = $1")
                    .bind(id)
                    .fetch_optional(pool)
                    .await;
            match num {
                Ok(Some(Some(num))) => {
                    crate::metrics::SETTLE_WAIT
                        .get(crate::metrics::path())
                        .since(asked);
                    return Ok(num);
                }
                // Deleted by the 24 h cleanup: it cannot be a freshly committed one.
                Ok(None) => return Err(format!("commit {id} disappeared")),
                Ok(Some(None)) => {}
                Err(err) => last = err.to_string(),
            }
            if asked.elapsed() >= SETTLE_GIVEUP {
                break;
            }
            let nap = if timed_out { 100 } else { u64::from(round.min(20)) };
            tokio::time::sleep(Duration::from_millis(nap)).await
        }
        Err(format!("commit {id} without a number: {last}"))
    }

    /// One step per turn (for the background loop).
    pub async fn run_pass(&self, pool: &PgPool) -> Result<usize, String> {
        let _turn = self.pass.acquire().await.map_err(|err| err.to_string())?;
        let assigned = pass(self.seq_pool(pool)).await?;
        self.remember(&assigned);
        Ok(assigned.len())
    }
}

/// One step: numbers the committed rows without a number in `id` order and notifies (one round trip).
/// Each statement gets its own snapshot (READ COMMITTED): the UPDATE's is taken with the lock already held,
/// so it sees the previous step's numbers.
async fn pass(pool: &PgPool) -> Result<Vec<(i64, i64)>, String> {
    let started = std::time::Instant::now();
    let mut conn = pool.acquire().await.map_err(|err| err.to_string())?;
    crate::metrics::SEQ_ACQUIRE.since(started);
    // `seq_mark` marks: server ms since it received the query (`statement_timestamp()` is
    // the same for every statement in a simple query). They add no round trips.
    let mark = |tag: &str| {
        format!(
            "SELECT '{tag}'::text AS seq_mark, \
             (extract(epoch FROM clock_timestamp() - statement_timestamp()) * 1000)::float8 AS ms; "
        )
    };
    let sql = format!(
        "BEGIN; \
         SELECT pg_advisory_xact_lock({ADVISORY_LOCK_KEY}); \
         {lock} \
         WITH todo AS (SELECT id, nextval('commits_num_seq') AS n \
                       FROM (SELECT id FROM commits WHERE num IS NULL ORDER BY id) q) \
         UPDATE commits c SET num = todo.n FROM todo WHERE c.id = todo.id RETURNING c.id, c.num; \
         {update} \
         SELECT pg_notify('live', 'seq') WHERE pg_current_xact_id_if_assigned() IS NOT NULL; \
         {notify} \
         COMMIT;",
        lock = mark("lock"),
        update = mark("update"),
        notify = mark("notify"),
    );
    let sent = std::time::Instant::now();
    let mut assigned = Vec::new();
    let mut marks: [Option<f64>; 3] = [None; 3];
    // Boxed as `'static + Send` (see `LazyTx::commit_with`).
    type Done = (
        sqlx::pool::PoolConnection<sqlx::Postgres>,
        Result<Vec<sqlx::postgres::PgRow>, sqlx::Error>,
    );
    let fut: std::pin::Pin<Box<dyn std::future::Future<Output = Done> + Send>> =
        Box::pin(async move {
            let out = sqlx::Executor::fetch_all(&mut *conn, sql.as_str()).await;
            (conn, out)
        });
    let (mut conn, fetched) = fut.await;
    let round_trip = sent.elapsed();
    let out: Result<(), sqlx::Error> = match fetched {
        Ok(rows) => rows.iter().try_for_each(|row| {
            let first = row.columns().first().map(|c| c.name());
            if first == Some("seq_mark") {
                // An unreadable mark is just dropped: the step already committed and its numbers stand.
                if let (Ok(tag), Ok(ms)) = (row.try_get::<String, _>(0), row.try_get::<f64, _>(1)) {
                    let slot = match tag.as_str() {
                        "lock" => 0,
                        "update" => 1,
                        _ => 2,
                    };
                    marks[slot] = Some(ms);
                }
            } else if first == Some("id") && row.columns().len() == 2 {
                assigned.push((row.try_get::<i64, _>(0)?, row.try_get::<i64, _>(1)?));
            }
            Ok(())
        }),
        Err(err) => Err(err),
    };
    if let Err(err) = out {
        // The transaction was aborted or left half-done: it is closed before returning the connection. If
        // the connection is broken (no ping when acquired), it is discarded instead of going back to the pool.
        if sqlx::query("ROLLBACK").execute(&mut *conn).await.is_err() {
            conn.close_on_drop();
        }
        return Err(err.to_string());
    }
    crate::metrics::bump(crate::metrics::Counter::SeqPasses, 1);
    crate::metrics::bump(crate::metrics::Counter::SeqPassRows, assigned.len() as u64);
    crate::metrics::SEQ_PASS
        .get(crate::metrics::path())
        .since(started);
    if let [Some(lock), Some(update), Some(notify)] = marks {
        let ms = |v: f64| Duration::from_secs_f64((v.max(0.0)) / 1000.0);
        let total = round_trip.as_secs_f64() * 1000.0;
        crate::metrics::SEQ_LOCK_WAIT.record(ms(lock));
        crate::metrics::SEQ_UPDATE.record(ms(update - lock));
        crate::metrics::SEQ_NOTIFY.record(ms(notify - update));
        crate::metrics::SEQ_COMMIT.record(ms(total - notify));
        crate::metrics::SEQ_HOLD.record(ms(total - lock));
    }
    assigned.sort_unstable_by_key(|&(_, num)| num);
    Ok(assigned)
}

/// A step without `Kick` (for a query that saw a commit without a number). Steps are still serialized
/// by the database lock; whoever waits in `settle` finds their number in the table.
pub async fn pass_now(pool: &PgPool) -> Result<usize, String> {
    pass(pool).await.map(|assigned| assigned.len())
}

/// Background loop: numbers what nobody is waiting for (import, files, a mutation whose process died
/// after committing) on request and, as a safety net, every second.
pub fn spawn(
    pool: PgPool,
    kick: std::sync::Arc<Kick>,
    mut cancel: tokio::sync::watch::Receiver<bool>,
) {
    tokio::spawn(crate::cpu::track(crate::cpu::Area::TaskSeq, async move {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                changed = cancel.changed() => {
                    if changed.is_err() || *cancel.borrow() {
                        break;
                    }
                }
                _ = kick.background.notified() => {}
                _ = tick.tick() => {}
            }
            let _ = kick.run_pass(&pool).await;
        }
    }));
}
