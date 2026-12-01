use std::time::Duration;

use serde_json::Value;
use sqlx::{Postgres, Transaction};

use crate::db::{self, Session};
use crate::isolate::{self, CallFail, Fail, Pool};

/// Isolate already taken, always before opening the transaction: that way waiting for an isolate does not hold
/// a connection, and nobody waits for an isolate while holding a connection while someone else waits for a connection
/// while holding an isolate (no `drive` takes the connection first). Serves its ops against `tx`.
pub async fn drive_running(
    mut running: isolate::Running,
    tx: &mut Transaction<'_, Postgres>,
    session: &mut Session,
) -> Result<Value, CallFail> {
    loop {
        tokio::select! {
            biased;
            req = running.bridge_rx.recv() => {
                match req {
                    Some(req) => {
                        let res = dispatch_atomic(tx, session, req.cmd).await;
                        if matches!(res, Err(Fail::Internal(_)) | Err(Fail::Retry)) {
                            session.engine_fault = true;
                        }
                        let _ = req.reply.send(res);
                    }
                    None => {
                        return match running.done_rx.await {
                            Ok(value) => value,
                            Err(_) => Err(CallFail::internal("isolate closed")),
                        };
                    }
                }
            }
            res = &mut running.done_rx => {
                return match res {
                    Ok(value) => value,
                    Err(_) => Err(CallFail::internal("isolate closed")),
                };
            }
        }
    }
}

/// A mutation transaction that opens with the first op that hits the database. While the
/// script starts and only declares things (the whole bundle runs on every call), the mutation holds no
/// pool connection. On open it reads `c0` and the database clock in a single round trip.
pub struct LazyTx<'p> {
    pool: &'p sqlx::PgPool,
    tx: Option<Transaction<'static, Postgres>>,
    opened: Option<std::time::Instant>,
    pub c0: i64,
    /// Database snapshot at open time (`pg_current_snapshot()`): validation looks at the commits whose
    /// transaction was not visible in it.
    pub snapshot: String,
    pub now_ms: i64,
}

impl<'p> LazyTx<'p> {
    pub fn new(pool: &'p sqlx::PgPool) -> Self {
        Self {
            pool,
            tx: None,
            opened: None,
            c0: 0,
            snapshot: String::new(),
            now_ms: 0,
        }
    }

    pub fn is_open(&self) -> bool {
        self.tx.is_some()
    }

    pub async fn get(&mut self) -> Result<&mut Transaction<'static, Postgres>, String> {
        if self.tx.is_none() {
            let asked = std::time::Instant::now();
            let begun = self.pool.begin().await;
            crate::metrics::DB_ACQUIRE.since(asked);
            if matches!(begun, Err(sqlx::Error::PoolTimedOut)) {
                crate::metrics::bump(crate::metrics::Counter::DbAcquireTimeout, 1);
            }
            let mut tx = begun.map_err(|err| err.to_string())?;
            let (c0, snapshot, now_ms): (i64, String, i64) = sqlx::query_as(
                "SELECT (SELECT coalesce(max(num), 0)::bigint FROM commits), \
                 pg_current_snapshot()::text, \
                 (extract(epoch FROM clock_timestamp()) * 1000)::bigint",
            )
            .fetch_one(&mut *tx)
            .await
            .map_err(|err| err.to_string())?;
            self.c0 = c0;
            self.snapshot = snapshot;
            self.now_ms = now_ms;
            self.opened = Some(std::time::Instant::now());
            self.tx = Some(tx);
        }
        Ok(self.tx.as_mut().expect("abierta"))
    }

    fn record(&mut self) {
        if let Some(at) = self.opened.take() {
            crate::metrics::TX_HOLD.since(at);
        }
    }

    pub async fn commit(&mut self) -> Result<(), sqlx::Error> {
        let out = match self.tx.take() {
            Some(tx) => tx.commit().await,
            None => Ok(()),
        };
        self.record();
        out
    }

    /// Commits with `sql` (which ends in `COMMIT; BEGIN`) in a single round trip and returns its
    /// rows. The empty transaction that `BEGIN` opens is released without waiting: sqlx queues its
    /// ROLLBACK for the connection's next use, off the response path.
    pub async fn commit_with(
        &mut self,
        sql: &str,
    ) -> Result<Vec<sqlx::postgres::PgRow>, sqlx::Error> {
        let Some(mut tx) = self.tx.take() else {
            return Ok(Vec::new());
        };
        // Boxed as `'static + Send`, owning the transaction and the text: otherwise rustc cannot prove
        // the `raw_sql` future is `Send` for every lifetime, and the caller's `tokio::spawn`
        // does not compile.
        type Done = (
            Transaction<'static, Postgres>,
            Result<Vec<sqlx::postgres::PgRow>, sqlx::Error>,
        );
        let sql = sql.to_owned();
        let fut: std::pin::Pin<Box<dyn std::future::Future<Output = Done> + Send>> =
            Box::pin(async move {
                let out = sqlx::Executor::fetch_all(&mut *tx, sql.as_str()).await;
                (tx, out)
            });
        let (tx, out) = fut.await;
        match &out {
            Ok(_) => drop(tx),
            Err(_) => {
                let _ = tx.rollback().await;
            }
        }
        self.record();
        out
    }

    pub async fn rollback(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.rollback().await;
        }
        self.record();
    }
}

impl Drop for LazyTx<'_> {
    fn drop(&mut self) {
        // The transaction rolls back on drop (sqlx); we still count how long it was held.
        self.record();
    }
}

/// Like `drive`, with the lazy transaction: in-memory ops do not open it.
pub async fn drive_lazy(
    isolates: &Pool,
    lazy: &mut LazyTx<'_>,
    session: &mut Session,
    source: String,
    timeout: Duration,
) -> Result<Value, CallFail> {
    let mut running = isolate::start_in(isolates, source, timeout).await?;
    loop {
        tokio::select! {
            biased;
            req = running.bridge_rx.recv() => {
                match req {
                    Some(req) => {
                        let cmd = req.cmd;
                        let res = match db::is_local(&cmd) {
                            true => db::run_local(session, cmd),
                            false => {
                                let opened = lazy.is_open();
                                match lazy.get().await {
                                    Err(err) => Err(Fail::Internal(err)),
                                    Ok(_) => {
                                        if !opened {
                                            session.now_ms = lazy.now_ms;
                                        }
                                        let tx = lazy.tx.as_mut().expect("abierta");
                                        dispatch_atomic(tx, session, cmd).await
                                    }
                                }
                            }
                        };
                        if matches!(res, Err(Fail::Internal(_)) | Err(Fail::Retry)) {
                            session.engine_fault = true;
                        }
                        let _ = req.reply.send(res);
                    }
                    None => {
                        return match running.done_rx.await {
                            Ok(value) => value,
                            Err(_) => Err(CallFail::internal("isolate closed")),
                        };
                    }
                }
            }
            res = &mut running.done_rx => {
                return match res {
                    Ok(value) => value,
                    Err(_) => Err(CallFail::internal("isolate closed")),
                };
            }
        }
    }
}

/// Savepoint only for ops that run SQL. `now`, `newId` and declarations live in memory:
/// they cannot leave the transaction half-done or abort it, and they used to cost two statements each.
/// Reads keep it: a read that fails in SQL would abort the transaction, and the handler
/// could no longer catch the error and carry on.
fn needs_savepoint(cmd: &crate::cmd::Cmd) -> bool {
    use crate::cmd::Cmd;
    !matches!(
        cmd,
        Cmd::Now
            | Cmd::NewId
            | Cmd::IdentityUsed
            | Cmd::Register { .. }
            | Cmd::DefineTable { .. }
            | Cmd::Cron { .. }
            | Cmd::Migration { .. }
            | Cmd::Index { .. }
            | Cmd::HttpRoute { .. }
            | Cmd::SearchIndex { .. }
            | Cmd::VectorIndex { .. }
            | Cmd::Unit { .. }
            | Cmd::Fetch { .. }
            | Cmd::RunMutation { .. }
    )
}

/// An op in a mutation is atomic: if it fails halfway (e.g. the document was already
/// written and the vector was not), it is rolled back with a savepoint and its recorded
/// changes are discarded. Without this, a handler that catches the error would commit half of it.
async fn dispatch_atomic(
    tx: &mut Transaction<'_, Postgres>,
    session: &mut Session,
    cmd: crate::cmd::Cmd,
) -> Result<Value, Fail> {
    if !matches!(session.mode, db::Mode::Mutation) || !needs_savepoint(&cmd) {
        return db::dispatch(tx, session, cmd).await;
    }
    let sql = |e: sqlx::Error| Fail::Internal(e.to_string());
    let changes = session.changes.len();
    sqlx::query("SAVEPOINT vitral_op")
        .execute(&mut **tx)
        .await
        .map_err(sql)?;
    let res = db::dispatch(tx, session, cmd).await;
    match &res {
        Ok(_) => {
            sqlx::query("RELEASE SAVEPOINT vitral_op")
                .execute(&mut **tx)
                .await
                .map_err(sql)?;
        }
        Err(_) => {
            sqlx::query("ROLLBACK TO SAVEPOINT vitral_op")
                .execute(&mut **tx)
                .await
                .map_err(sql)?;
            sqlx::query("RELEASE SAVEPOINT vitral_op")
                .execute(&mut **tx)
                .await
                .map_err(sql)?;
            session.changes.truncate(changes);
        }
    }
    res
}
