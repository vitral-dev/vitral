//! CPU time by area (thread time: `CLOCK_THREAD_CPUTIME_ID`, not wall clock), to see where the
//! engine's CPU goes without `perf`. A `Scope` measures only code that does not yield the thread (no `await`
//! in the middle): an isolate thread runs a whole call blocked on it, so there it covers
//! the entire execution; on tokio threads only synchronous work is measured (building and serializing).
//! Also, the accumulated CPU of each process thread type (by name, from /proc/self/task).
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

#[derive(Clone, Copy)]
pub enum Area {
    /// Client call (query, mutation) in its isolate, end to end.
    IsoClient = 0,
    /// Fan-out re-execution in its isolate.
    IsoFanout = 1,
    /// Job or cron in its isolate.
    IsoJob = 2,
    /// Cleaning up globalThis after each call.
    IsoReset = 3,
    /// Creating a V8 runtime (new isolate).
    IsoNew = 4,
    /// Fan-out: building and serializing the result for each subscriber.
    FanoutSend = 5,
    /// WebSocket send (one poll of the sink: framing and writing).
    WsSend = 6,
    /// Incoming message: JSON parsing.
    WsRecv = 7,
    // Tokio tasks: the CPU of each poll (a poll runs entirely on one thread). They cover the
    // async work a `Scope` cannot measure: SQL, row (de)serialization, the bridge to the
    // isolate. What runs in an isolate is not included (it is another thread).
    /// Reader of each WebSocket: queries, new subscriptions and bringing them up to date.
    TaskWs = 8,
    /// A mutation from a WebSocket (its own task).
    TaskMutation = 9,
    /// Writer of each WebSocket.
    TaskWsWriter = 10,
    /// Fan-out: reading commits, re-running groups, delivering.
    TaskDrain = 11,
    /// Job workers.
    TaskJobs = 12,
    /// Cron and cleanup loop.
    TaskCron = 13,
    /// Sequencer loop.
    TaskSeq = 14,
    /// Fan-out LISTEN and polling.
    TaskListener = 15,
    /// Re-execution of a fan-out group (its own task, outside `task_drain`).
    TaskGroup = 16,
    /// Fan-out: decoding the changes of the commits read (⊂ `task_drain`).
    DrainParse = 17,
    /// Fan-out: marking touched subscriptions and building the groups (⊂ `task_drain`).
    DrainMatch = 18,
    /// HTTP requests (`/api`, `/http`, files, metrics).
    TaskHttp = 19,
}

const NAMES: [&str; AREAS] = [
    "iso_client",
    "iso_fanout",
    "iso_job",
    "iso_reset",
    "iso_new",
    "fanout_send",
    "ws_send",
    "ws_recv",
    "task_ws",
    "task_mutation",
    "task_ws_writer",
    "task_drain",
    "task_jobs",
    "task_cron",
    "task_seq",
    "task_listener",
    "task_group",
    "drain_parse",
    "drain_match",
    "task_http",
];

const AREAS: usize = 20;
static NS: [AtomicU64; AREAS] = [const { AtomicU64::new(0) }; AREAS];
/// For a `Scope`: times measured. For a task: polls.
static COUNT: [AtomicU64; AREAS] = [const { AtomicU64::new(0) }; AREAS];

/// Every `Area` variant has a name: a new one without a name does not compile.
const _: () = assert!(Area::TaskHttp as usize == AREAS - 1);

/// CPU consumed by this thread, in ns (`None` if the clock failed: that sample is not counted).
pub fn thread_ns_opt() -> Option<u64> {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `ts` is a valid timespec and the clock exists on Linux.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    (rc == 0).then(|| ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64)
}

/// Like `thread_ns_opt`, but 0 if the clock failed (for differences measured with `since`).
pub fn thread_ns() -> u64 {
    thread_ns_opt().unwrap_or(0)
}

/// Adds this thread's CPU since `start` (from `thread_ns_opt`) to `area`; with no sample, nothing.
pub fn since(area: Area, start: Option<u64>) {
    if let (Some(start), Some(now)) = (start, thread_ns_opt()) {
        add(area, now.saturating_sub(start));
    }
}

pub fn add(area: Area, ns: u64) {
    NS[area as usize].fetch_add(ns, Ordering::Relaxed);
    COUNT[area as usize].fetch_add(1, Ordering::Relaxed);
}

/// Measures thread CPU from creation until drop. It is not `Send`: the clock belongs to the
/// thread, so it cannot cross an `.await` in a task that may switch threads (does not compile).
pub struct Scope {
    area: Area,
    start: Option<u64>,
    _not_send: std::marker::PhantomData<*const ()>,
}

impl Scope {
    pub fn new(area: Area) -> Self {
        Self { area, start: thread_ns_opt(), _not_send: std::marker::PhantomData }
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        since(self.area, self.start);
    }
}

/// A future that adds the thread CPU of each of its polls to `area`. Do not nest them: the
/// inner one would also be counted in the outer one.
pub struct Tracked<F> {
    area: Area,
    inner: std::pin::Pin<Box<F>>,
}

pub fn track<F: std::future::Future>(area: Area, inner: F) -> Tracked<F> {
    Tracked { area, inner: Box::pin(inner) }
}

impl<F: std::future::Future> std::future::Future for Tracked<F> {
    type Output = F::Output;
    fn poll(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<F::Output> {
        let start = thread_ns_opt();
        let out = self.inner.as_mut().poll(cx);
        since(self.area, start);
        out
    }
}

/// CPU of every live process thread, summed by name (`comm`, up to 15 characters: that is why
/// isolates are named `rf-isolate`), in ns. Threads that have already
/// exited are not counted (extra isolate threads, for example).
fn threads() -> serde_json::Map<String, Value> {
    let tick = ticks_per_sec();
    let mut by_name: std::collections::BTreeMap<String, u64> = Default::default();
    if let Ok(dir) = std::fs::read_dir("/proc/self/task") {
        for task in dir.flatten() {
            let path = task.path();
            let name = std::fs::read_to_string(path.join("comm")).unwrap_or_default().trim().to_string();
            let Some(ns) = std::fs::read_to_string(path.join("stat")).ok().and_then(|s| stat_ns(&s, tick)) else {
                continue;
            };
            *by_name.entry(name).or_default() += ns;
        }
    }
    by_name.into_iter().map(|(k, v)| (k, json!(v))).collect()
}

/// utime + stime from a /proc/.../stat line, in ns.
fn stat_ns(stat: &str, tick: u64) -> Option<u64> {
    // The name is in parentheses and may contain spaces: count from the last ')'.
    let rest = stat.get(stat.rfind(')')? + 2..)?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    Some((utime + stime) * (1_000_000_000 / tick.max(1)))
}

fn ticks_per_sec() -> u64 {
    // SAFETY: sysconf has no preconditions.
    let t = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if t > 0 { t as u64 } else { 100 }
}

/// `areas`: task areas (`task_*`) and isolate areas (`iso_*`, another thread) do not overlap;
/// `Scope` areas on tokio threads are inside their task (`fanout_send` ⊂ `task_group`,
/// `drain_parse` and `drain_match` ⊂ `task_drain`, `ws_send` ⊂ `task_ws_writer`,
/// `ws_recv` ⊂ `task_ws`): do not add them up. `threads` and `process_ns` accumulate since the
/// process started (`reset` does not zero them). Meant for a slow scrape: it reads /proc for
/// every thread.
pub fn snapshot() -> Value {
    let areas: serde_json::Map<String, Value> = NAMES
        .iter()
        .enumerate()
        .map(|(i, n)| {
            (
                n.to_string(),
                json!({"ns": NS[i].load(Ordering::Relaxed), "count": COUNT[i].load(Ordering::Relaxed)}),
            )
        })
        .collect();
    let process_ns = process_ns().unwrap_or(0);
    json!({"areas": areas, "threads": threads(), "process_ns": process_ns})
}

/// Accumulated process CPU (all threads), in ns.
pub fn process_ns() -> Option<u64> {
    std::fs::read_to_string("/proc/self/stat")
        .ok()
        .and_then(|s| stat_ns(&s, ticks_per_sec()))
}

pub fn reset() {
    for i in 0..NAMES.len() {
        NS[i].store(0, Ordering::Relaxed);
        COUNT[i].store(0, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_counts_cpu_and_not_waits() {
        let before = NS[Area::WsRecv as usize].load(Ordering::Relaxed);
        {
            let _s = Scope::new(Area::WsRecv);
            let mut x = 0u64;
            for i in 0..20_000_000u64 {
                x = x.wrapping_mul(31).wrapping_add(i);
            }
            std::hint::black_box(x);
        }
        let busy = NS[Area::WsRecv as usize].load(Ordering::Relaxed) - before;
        assert!(busy > 1_000_000, "spinning 20M loops costs more than 1 ms of CPU: {busy}");
        let before = NS[Area::WsSend as usize].load(Ordering::Relaxed);
        {
            let _s = Scope::new(Area::WsSend);
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let idle = NS[Area::WsSend as usize].load(Ordering::Relaxed) - before;
        assert!(idle < 10_000_000, "sleeping is not CPU: {idle}");
    }

    #[tokio::test]
    async fn task_counts_its_polls_and_not_its_waits() {
        let before = NS[Area::TaskCron as usize].load(Ordering::Relaxed);
        let spin = track(Area::TaskCron, async {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let t0 = thread_ns();
            let mut x = 0u64;
            for i in 0..20_000_000u64 {
                x = x.wrapping_mul(31).wrapping_add(i);
            }
            std::hint::black_box(x);
            thread_ns() - t0
        })
        .await;
        let ns = NS[Area::TaskCron as usize].load(Ordering::Relaxed) - before;
        assert!(ns >= spin, "counts the spin: {ns} < {spin}");
        assert!(ns < spin + 100_000_000, "and not the 200 ms wait: {ns} vs {spin}");
    }

    #[test]
    fn stat_reads_even_when_name_has_spaces() {
        let line = "123 (a b) S 1 2 3 4 5 6 7 8 9 10 250 50 0 0";
        assert_eq!(stat_ns(line, 100), Some(300 * 10_000_000));
        assert_eq!(stat_ns("1 (x)", 100), None, "a truncated line does not panic");
    }
}
