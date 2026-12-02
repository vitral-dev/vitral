//! Function logs: `console.log/info/warn/error/debug` of queries, mutations, actions, and
//! httpActions.
//!
//! - Capture: the isolate stores each line in the in-flight call's `Sink` (`log` op, without
//!   crossing to the host thread). Each call has a cap on lines, on bytes per line, and in total; what
//!   goes over the cap is counted and a final line says so.
//! - Before it is truncated into the buffer, each line goes through `envvars::logged`: no environment
//!   variable value of 4 characters or more is left in the clear (to the database, the log, or the client).
//! - They are stored in `function_logs` from a background writer with its own small pool;
//!   the call never waits on the database. When the queue is full they are dropped (`logs_dropped` counter).
//! - Retention: `VITRAL_LOG_RETENTION_HOURS` (168) and `VITRAL_LOG_MAX_ROWS` (1,000,000).
//! - `VITRAL_LOGS=off` turns capture off; `VITRAL_CLIENT_LOG_LINES=1` returns the lines to
//!   the client (`logLines` of `/api/query` and `/api/mutation`, and of `mutation_ok` over WebSocket).
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde::Serialize;
use sqlx::PgPool;
use tokio::sync::mpsc;

/// Lines per call.
pub const MAX_LINES: usize = 256;
/// Bytes per line (cut at a character boundary).
pub const MAX_LINE_BYTES: usize = 4 * 1024;
/// Bytes per call, summing all of its lines.
pub const MAX_CALL_BYTES: usize = 64 * 1024;
/// Rows queued for the database; beyond this they are dropped.
const QUEUE: usize = 8192;
const BATCH: usize = 512;
const DEFAULT_RETENTION_HOURS: u64 = 168;
const DEFAULT_MAX_ROWS: u64 = 1_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Debug,
    Log,
    Info,
    Warn,
    Error,
}

impl Level {
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "debug" => Self::Debug,
            "log" => Self::Log,
            "info" => Self::Info,
            "warn" => Self::Warn,
            "error" => Self::Error,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Log => "log",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }

    fn tag(self) -> &'static str {
        match self {
            Self::Debug => "[DEBUG]",
            Self::Log => "[LOG]",
            Self::Info => "[INFO]",
            Self::Warn => "[WARN]",
            Self::Error => "[ERROR]",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Line {
    pub ts_ms: i64,
    pub level: Level,
    pub text: String,
    /// Table only: the details of an internal error do not go to the client (`client_lines`).
    pub private: bool,
}

/// The line a failed call ends with (`capture`).
pub struct FailLine {
    pub text: String,
    /// An internal error: it is stored, but does not reach the client (which gets `public_message`).
    pub private: bool,
}

impl FailLine {
    pub fn public(text: impl Into<String>) -> Option<Self> {
        Some(Self { text: text.into(), private: false })
    }
}

#[derive(Default)]
struct Buf {
    lines: Vec<Line>,
    bytes: usize,
    /// Lines that did not fit (line or byte cap).
    dropped: u32,
}

/// The lines of a call (and of anything nested in it: an action's `runMutation`).
#[derive(Default)]
pub struct Sink {
    buf: Mutex<Buf>,
}

impl Sink {
    pub fn push(&self, level: Level, text: String) {
        // Strip `process.env` values first, then cut: the other way round, a long secret or one
        // crossing the cut was left half there and no longer matched.
        let mut text = crate::envvars::logged(&text);
        cut_line(&mut text);
        let mut buf = self.buf.lock().unwrap_or_else(|e| e.into_inner());
        if buf.lines.len() >= MAX_LINES || buf.bytes + text.len() > MAX_CALL_BYTES {
            buf.dropped += 1;
            return;
        }
        buf.bytes += text.len();
        buf.lines.push(Line { ts_ms: now_ms(), level, text, private: false });
    }

    /// The error line the call ended with: it gets in even when the cap is full (it is the one
    /// that matters most), masked and cut like the others.
    fn push_final(&self, level: Level, text: String, private: bool) {
        let mut text = crate::envvars::logged(&text);
        cut_line(&mut text);
        let mut buf = self.buf.lock().unwrap_or_else(|e| e.into_inner());
        buf.bytes += text.len();
        buf.lines.push(Line { ts_ms: now_ms(), level, text, private });
    }

    fn mark(&self) -> Mark {
        let buf = self.buf.lock().unwrap_or_else(|e| e.into_inner());
        Mark { lines: buf.lines.len(), dropped: buf.dropped }
    }

    fn rewind(&self, mark: Mark) {
        let mut buf = self.buf.lock().unwrap_or_else(|e| e.into_inner());
        if buf.lines.len() > mark.lines {
            buf.lines.truncate(mark.lines);
            buf.bytes = buf.lines.iter().map(|l| l.text.len()).sum();
        }
        buf.dropped = mark.dropped;
    }

    /// The lines (already stripped of variable values: see `push`), plus the cap line if needed.
    pub fn take(&self) -> Vec<Line> {
        let mut buf = std::mem::take(&mut *self.buf.lock().unwrap_or_else(|e| e.into_inner()));
        if buf.dropped > 0 {
            crate::metrics::bump(crate::metrics::Counter::LogLinesCut, buf.dropped as u64);
            buf.lines.push(Line {
                ts_ms: now_ms(),
                private: false,
                level: Level::Warn,
                text: format!(
                    "{} log lines omitted (per-call cap: {MAX_LINES} lines, {} KiB)",
                    buf.dropped,
                    MAX_CALL_BYTES / 1024
                ),
            });
        }
        buf.lines
    }
}

/// Cuts to `MAX_LINE_BYTES` (at a character boundary) and marks the cut with `…`.
fn cut_line(text: &mut String) {
    if text.len() > MAX_LINE_BYTES {
        let mut cut = MAX_LINE_BYTES;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
        text.push('…');
    }
}

/// Where the call was (lines and omitted count) before an attempt: see `rewind`.
#[derive(Clone, Copy, Default)]
pub struct Mark {
    lines: usize,
    dropped: u32,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

tokio::task_local! {
    static SINK: Arc<Sink>;
}

/// The `Sink` of the current call (`isolate::start_on` takes it for the `Job`).
pub fn current() -> Option<Arc<Sink>> {
    if !enabled() {
        return None;
    }
    SINK.try_with(|s| s.clone()).ok()
}

/// How many lines the call has so far; `rewind` erases those of an attempt that is retried
/// (a mutation conflict: only the attempt that commits is kept).
pub fn mark() -> Mark {
    SINK.try_with(|s| s.mark()).unwrap_or_default()
}

pub fn rewind(mark: Mark) {
    let _ = SINK.try_with(|s| s.rewind(mark));
}

/// An engine line in the current call (e.g. the error a job failed with).
pub fn note(level: Level, text: &str) {
    let _ = SINK.try_with(|s| s.push(level, text.to_string()));
}

pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        !matches!(
            std::env::var("VITRAL_LOGS").as_deref().map(str::trim),
            Ok("off" | "0" | "false" | "no")
        )
    })
}

/// `VITRAL_CLIENT_LOG_LINES=1`: the lines also go in the response to the client.
pub fn to_clients() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        matches!(
            std::env::var("VITRAL_CLIENT_LOG_LINES").as_deref().map(str::trim),
            Ok("1" | "on" | "true" | "yes")
        )
    })
}

/// Format of log lines sent to the client: `[LOG] text`.
pub fn client_lines(lines: &[Line]) -> Vec<String> {
    if !to_clients() {
        return Vec::new();
    }
    lines.iter().filter(|l| !l.private).map(|l| format!("{} {}", l.level.tag(), l.text)).collect()
}

/// Which call the lines belong to.
pub struct Meta<'a> {
    pub function: &'a str,
    pub kind: &'static str,
    pub tenant: Option<&'a str>,
}

/// Runs `fut` collecting its lines. If there is already a call around it (an action's nested
/// mutation), its lines go to that one and nothing is stored here. A failing call also leaves its
/// error as an `error` line. Returns the result and the lines (empty if they went to the outer call).
pub async fn capture<T, E, F>(
    writer: Option<&Writer>,
    meta: Meta<'_>,
    fail: impl Fn(&E) -> Option<FailLine>,
    fut: F,
) -> (Result<T, E>, Vec<Line>)
where
    F: std::future::Future<Output = Result<T, E>>,
{
    capture_as(writer, meta, fail, Result::is_ok, fut).await
}

/// Like `capture`, with its own `ok`: a failing job returns `Ok(JobTick::Failed)`.
pub async fn capture_as<T, E, F>(
    writer: Option<&Writer>,
    meta: Meta<'_>,
    fail: impl Fn(&E) -> Option<FailLine>,
    ok: impl Fn(&Result<T, E>) -> bool,
    fut: F,
) -> (Result<T, E>, Vec<Line>)
where
    F: std::future::Future<Output = Result<T, E>>,
{
    if !enabled() || SINK.try_with(|_| ()).is_ok() {
        return (fut.await, Vec::new());
    }
    let sink = Arc::new(Sink::default());
    let out = SINK.scope(sink.clone(), fut).await;
    if let Err(err) = &out
        && let Some(line) = fail(err)
    {
        sink.push_final(Level::Error, line.text, line.private);
    }
    let lines = sink.take();
    if !lines.is_empty()
        && let Some(writer) = writer
    {
        writer.submit(&meta, ok(&out), &lines);
    }
    (out, lines)
}

/// A row for `function_logs`.
struct Row {
    ts_ms: i64,
    exec_id: String,
    function: String,
    kind: &'static str,
    tenant: Option<String>,
    level: Level,
    message: String,
    ok: bool,
}

enum Msg {
    Row(Row),
    /// Replies once everything queued before it has been inserted (or failed).
    Flush(tokio::sync::oneshot::Sender<()>),
}

/// Queue to an engine's `function_logs` writer.
#[derive(Clone)]
pub struct Writer {
    tx: mpsc::Sender<Msg>,
}

impl Writer {
    /// Background writer and pruner, with a 2-connection pool separate from the calls' pool
    /// (same options, same database and schema).
    pub fn spawn(pool: &PgPool) -> Self {
        let opts = (*pool.connect_options()).clone();
        let own = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .acquire_timeout(Duration::from_secs(10))
            .connect_lazy_with(opts);
        let (tx, rx) = mpsc::channel(QUEUE);
        tokio::spawn(write_loop(own.clone(), rx));
        tokio::spawn(prune_loop(own));
        Self { tx }
    }

    /// All of the call's lines or none: a full queue never leaves half an execution.
    fn submit(&self, meta: &Meta<'_>, ok: bool, lines: &[Line]) {
        let Ok(permits) = self.tx.try_reserve_many(lines.len()) else {
            crate::metrics::bump(crate::metrics::Counter::LogsDropped, lines.len() as u64);
            return;
        };
        crate::metrics::bump(crate::metrics::Counter::LogLines, lines.len() as u64);
        let exec_id = ulid::Ulid::new().to_string();
        for (permit, line) in permits.zip(lines) {
            permit.send(Msg::Row(Row {
                ts_ms: line.ts_ms,
                exec_id: exec_id.clone(),
                function: meta.function.to_string(),
                kind: meta.kind,
                tenant: meta.tenant.map(str::to_string),
                level: line.level,
                message: line.text.clone(),
                ok,
            }));
        }
    }

    /// Waits (with a cap) for everything queued so far to reach the database. Used at shutdown:
    /// without it the process exited with the last batch still in the queue.
    pub async fn flush(&self, wait: Duration) -> bool {
        let (done, rx) = tokio::sync::oneshot::channel();
        let sent = tokio::time::timeout(wait, self.tx.send(Msg::Flush(done))).await;
        if !matches!(sent, Ok(Ok(()))) {
            return false;
        }
        matches!(tokio::time::timeout(wait, rx).await, Ok(Ok(())))
    }
}

async fn write_loop(pool: PgPool, mut rx: mpsc::Receiver<Msg>) {
    let mut batch = Vec::with_capacity(BATCH);
    let mut rows = Vec::with_capacity(BATCH);
    let mut flushes = Vec::new();
    loop {
        if rx.recv_many(&mut batch, BATCH).await == 0 {
            return;
        }
        for msg in batch.drain(..) {
            match msg {
                Msg::Row(row) => rows.push(row),
                Msg::Flush(done) => flushes.push(done),
            }
        }
        if !rows.is_empty()
            && let Err(err) = insert(&pool, &rows).await
        {
            // No values: the rows are already masked, but the sqlx error does not carry rows anyway.
            eprintln!("function logs: could not store {} lines: {err}", rows.len());
            crate::metrics::bump(crate::metrics::Counter::LogsWriteFailed, rows.len() as u64);
        }
        rows.clear();
        for done in flushes.drain(..) {
            let _ = done.send(());
        }
    }
}

async fn insert(pool: &PgPool, rows: &[Row]) -> Result<(), sqlx::Error> {
    let mut ts = Vec::with_capacity(rows.len());
    let mut exec = Vec::with_capacity(rows.len());
    let mut function = Vec::with_capacity(rows.len());
    let mut kind = Vec::with_capacity(rows.len());
    let mut tenant = Vec::with_capacity(rows.len());
    let mut level = Vec::with_capacity(rows.len());
    let mut message = Vec::with_capacity(rows.len());
    let mut ok = Vec::with_capacity(rows.len());
    for r in rows {
        ts.push(r.ts_ms);
        exec.push(r.exec_id.as_str());
        function.push(r.function.as_str());
        kind.push(r.kind);
        tenant.push(r.tenant.as_deref());
        level.push(r.level.as_str());
        // Postgres does not store NUL in text.
        message.push(r.message.replace('\0', "\u{FFFD}"));
        ok.push(r.ok);
    }
    sqlx::query(
        "INSERT INTO function_logs (ts, exec_id, function, kind, tenant, level, message, ok) \
         SELECT to_timestamp(t / 1000.0), e, f, k, tn, l, m, o \
         FROM unnest($1::bigint[], $2::text[], $3::text[], $4::text[], $5::text[], $6::text[], $7::text[], $8::bool[]) \
              AS x(t, e, f, k, tn, l, m, o)",
    )
    .bind(ts)
    .bind(exec)
    .bind(function)
    .bind(kind)
    .bind(tenant)
    .bind(level)
    .bind(message)
    .bind(ok)
    .execute(pool)
    .await?;
    Ok(())
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(default)
}

pub fn retention_hours() -> u64 {
    env_u64("VITRAL_LOG_RETENTION_HOURS", DEFAULT_RETENTION_HOURS)
}

pub fn max_rows() -> u64 {
    env_u64("VITRAL_LOG_MAX_ROWS", DEFAULT_MAX_ROWS)
}

/// Deletes expired rows and whatever exceeds the row cap (oldest first).
pub async fn prune(pool: &PgPool) -> Result<u64, String> {
    let old = sqlx::query("DELETE FROM function_logs WHERE ts < now() - make_interval(hours => $1)")
        .bind(retention_hours().clamp(1, i32::MAX as u64) as i32)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?
        .rows_affected();
    // Count rows, not ids: a failed batch leaves gaps in the sequence. Row number `cap + 1`
    // (counting back from the newest) and everything older is deleted.
    let over = sqlx::query(
        "DELETE FROM function_logs WHERE id <= (SELECT id FROM function_logs ORDER BY id DESC OFFSET $1 LIMIT 1)",
    )
    .bind(max_rows().clamp(1, i64::MAX as u64) as i64)
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?
    .rows_affected();
    Ok(old + over)
}

async fn prune_loop(pool: PgPool) {
    let mut tick = tokio::time::interval(Duration::from_secs(600));
    loop {
        tick.tick().await;
        if let Err(err) = prune(&pool).await {
            eprintln!("function logs: prune: {err}");
        }
    }
}

/// Filters for `vitral logs` and `GET /admin/logs`.
#[derive(Default, Clone, Debug)]
pub struct Filter {
    pub function: Option<String>,
    pub tenant: Option<String>,
    /// This level and more severe ones.
    pub level: Option<Level>,
    pub since_ms: Option<i64>,
    /// Only rows with a greater `id` (to follow: the next query asks from `Page::cursor`).
    pub after_id: Option<i64>,
    /// Only settled rows (see `SETTLE`): what `follow` uses so it never skips any.
    pub settled: bool,
    pub limit: i64,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub id: i64,
    pub ts: String,
    pub exec_id: String,
    pub function: String,
    pub kind: String,
    pub tenant: Option<String>,
    pub level: String,
    pub message: String,
    pub ok: bool,
}

fn levels_from(level: Option<Level>) -> Vec<&'static str> {
    let all = [Level::Debug, Level::Log, Level::Info, Level::Warn, Level::Error];
    let min = level.unwrap_or(Level::Debug);
    let at = all.iter().position(|l| *l == min).unwrap_or(0);
    all[at..].iter().map(|l| l.as_str()).collect()
}

type LogRow = (i64, chrono::DateTime<chrono::Utc>, String, String, String, Option<String>, String, String, bool);

/// How old an inserted row must be for `follow` to treat it as settled. With several replicas,
/// a batch with lower ids can commit slightly after one with higher ids; if the cursor moved
/// past them, those rows would never be seen. Following runs with this delay.
pub const SETTLE: &str = "2 seconds";

/// A page and where the next one continues from.
pub struct Page {
    pub rows: Vec<Entry>,
    /// For the next page's `after_id`: the last settled id seen (from the page or, if the page
    /// was not full, from the whole table, so rows that fail the filter are not scanned again).
    pub cursor: i64,
}

/// The rows that pass the filter. Without `after_id`, the last `limit` rows (in order); with
/// `after_id`, the first `limit` after it. Page and cursor come from the same snapshot.
pub async fn query(pool: &PgPool, f: &Filter) -> Result<Page, String> {
    let limit = f.limit.clamp(1, 5000);
    let mut q = sqlx::QueryBuilder::<sqlx::Postgres>::new(
        "SELECT id, ts, exec_id, function, kind, tenant, level, message, ok FROM function_logs WHERE true",
    );
    // Only the filters that are set: that way the plan uses (function, id), (tenant, id) or the primary key.
    if let Some(function) = &f.function {
        q.push(" AND function = ").push_bind(function.clone());
    }
    if let Some(tenant) = &f.tenant {
        q.push(" AND tenant = ").push_bind(tenant.clone());
    }
    if f.level.is_some_and(|l| l != Level::Debug) {
        q.push(" AND level = ANY(").push_bind(levels_from(f.level)).push("::text[])");
    }
    if let Some(since) = f.since_ms {
        q.push(" AND ts >= to_timestamp(").push_bind(since).push("::bigint / 1000.0)");
    }
    if f.settled {
        q.push(format!(" AND inserted_at < now() - interval '{SETTLE}'"));
    }
    match f.after_id {
        Some(after) => {
            q.push(" AND id > ").push_bind(after).push(" ORDER BY id LIMIT ").push_bind(limit);
        }
        None => {
            q.push(" ORDER BY id DESC LIMIT ").push_bind(limit);
        }
    }
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    let mut rows: Vec<LogRow> = q.build_query_as().fetch_all(&mut *tx).await.map_err(|e| e.to_string())?;
    rows.sort_by_key(|r| r.0);
    let full = rows.len() as i64 >= limit;
    let cursor = match (full, rows.last()) {
        (true, Some(last)) if f.after_id.is_some() => last.0,
        _ => {
            let sql = if f.settled {
                format!("SELECT coalesce(max(id), 0)::bigint FROM function_logs WHERE inserted_at < now() - interval '{SETTLE}'")
            } else {
                "SELECT coalesce(max(id), 0)::bigint FROM function_logs".to_string()
            };
            let max: i64 = sqlx::query_scalar(&sql).fetch_one(&mut *tx).await.map_err(|e| e.to_string())?;
            max.max(rows.last().map_or(0, |r| r.0)).max(f.after_id.unwrap_or(0))
        }
    };
    tx.commit().await.map_err(|e| e.to_string())?;
    let rows = rows
        .into_iter()
        .map(|(id, ts, exec_id, function, kind, tenant, level, message, ok)| Entry {
            id,
            ts: ts.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            exec_id,
            function,
            kind,
            tenant,
            level,
            message,
            ok,
        })
        .collect();
    Ok(Page { rows, cursor })
}

/// `30m`, `2h`, `7d`, or an RFC 3339 date: the moment to show from.
pub fn parse_since(text: &str) -> Result<i64, String> {
    let text = text.trim();
    if let Ok(at) = chrono::DateTime::parse_from_rfc3339(text) {
        return Ok(at.timestamp_millis());
    }
    let bad = || format!("since: cannot parse {text:?} (30m, 2h, 7d or RFC 3339)");
    if !text.is_char_boundary(text.len().saturating_sub(1)) {
        return Err(bad());
    }
    let (num, unit) = text.split_at(text.len().saturating_sub(1));
    let n: i64 = num.parse().ok().filter(|n| *n > 0).ok_or_else(bad)?;
    let per = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        _ => return Err(bad()),
    };
    let ms = n.checked_mul(per).and_then(|s| s.checked_mul(1000)).ok_or_else(bad)?;
    Ok(now_ms().saturating_sub(ms))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_per_line_and_per_call() {
        let sink = Sink::default();
        sink.push(Level::Log, "ñ".repeat(MAX_LINE_BYTES));
        let lines = sink.take();
        assert!(lines[0].text.len() <= MAX_LINE_BYTES + '…'.len_utf8());
        assert!(lines[0].text.ends_with('…'));
        for i in 0..(MAX_LINES + 10) {
            sink.push(Level::Info, format!("l{i}"));
        }
        let lines = sink.take();
        assert_eq!(lines.len(), MAX_LINES + 1);
        assert!(lines.last().unwrap().text.starts_with("10 log lines"));
        // By bytes: 20 lines of 4 KiB fill the 64 KiB at the 16th.
        for _ in 0..20 {
            sink.push(Level::Log, "x".repeat(MAX_LINE_BYTES));
        }
        let lines = sink.take();
        assert_eq!(lines.len(), 16 + 1);
    }

    #[tokio::test]
    async fn retried_attempt_does_not_keep_its_lines() {
        let (out, lines) = capture(None, Meta { function: "f", kind: "mutation", tenant: None }, |_: &()| None::<FailLine>, async {
            note(Level::Log, "before");
            let mark = mark();
            note(Level::Log, "attempt 1");
            rewind(mark);
            note(Level::Log, "attempt 2");
            // Nested: its lines go to the outer call.
            let (_, inner) = capture(None, Meta { function: "g", kind: "mutation", tenant: None }, |_: &()| None::<FailLine>, async {
                note(Level::Info, "nested");
                Ok::<_, ()>(())
            })
            .await;
            assert!(inner.is_empty());
            Ok::<_, ()>(())
        })
        .await;
        assert!(out.is_ok());
        let texts: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, ["before", "attempt 2", "nested"]);
    }

    #[test]
    fn levels_and_since() {
        assert_eq!(levels_from(Some(Level::Warn)), vec!["warn", "error"]);
        assert_eq!(levels_from(None).len(), 5);
        let now = now_ms();
        let h = parse_since("2h").unwrap();
        assert!((now - h - 7_200_000).abs() < 5_000);
        assert!(parse_since("2026-10-18T00:00:00Z").is_ok());
        assert!(parse_since("yesterday").is_err());
        // No overflows and no windows into the future.
        assert!(parse_since(&format!("{}d", i64::MAX / 2)).is_err());
        assert!(parse_since("-5m").is_err());
        assert!(parse_since("0h").is_err());
        assert!(parse_since("5ñ").is_err());
    }

    #[test]
    fn final_error_gets_in_even_when_cap_is_full() {
        let sink = Sink::default();
        for i in 0..(MAX_LINES + 3) {
            sink.push(Level::Log, format!("l{i}"));
        }
        sink.push_final(Level::Error, "it blew up".into(), false);
        let lines = sink.take();
        assert_eq!(lines.len(), MAX_LINES + 2);
        assert_eq!(lines[MAX_LINES].text, "it blew up");
        assert!(lines[MAX_LINES + 1].text.starts_with("3 log lines"));
    }

    #[tokio::test]
    async fn internal_error_detail_does_not_reach_client() {
        let (_, lines) = capture(
            None,
            Meta { function: "f", kind: "query", tenant: None },
            |_: &()| Some(FailLine { text: "Uncaught Error: pool exhausted".into(), private: true }),
            async { Err::<(), ()>(()) },
        )
        .await;
        assert_eq!(lines.len(), 1, "it is stored");
        // `client_lines` depends on VITRAL_CLIENT_LOG_LINES (off here): check the filter directly.
        assert!(lines.iter().all(|l| l.private));
    }

    #[test]
    fn retried_attempt_does_not_keep_its_omitted_count_either() {
        let sink = Sink::default();
        let mark = sink.mark();
        for i in 0..(MAX_LINES + 5) {
            sink.push(Level::Log, format!("l{i}"));
        }
        sink.rewind(mark);
        sink.push(Level::Log, "attempt 2".into());
        let lines = sink.take();
        assert_eq!(lines.len(), 1, "no omitted-lines line from the discarded attempt");
    }
}
