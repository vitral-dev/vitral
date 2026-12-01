//! Process pressure for the job lane: own CPU (sampled from /proc) and clients
//! waiting for an isolate. Jobs only use what is left; clients and fan-out go first.
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

/// Client or fan-out executions waiting for an isolate right now.
pub static WAITING: AtomicUsize = AtomicUsize::new(0);

/// Process CPU in thousandths of the available cores (1000 = all at 100%). Starts full
/// and stays that way if /proc cannot be read: with no measurement, jobs run one at a time.
static CPU_PERMILLE: AtomicU64 = AtomicU64::new(1000);

static SAMPLER: LazyLock<()> = LazyLock::new(|| {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get()) as f64;
    let _ = std::thread::Builder::new().name("vitral-cpu".into()).spawn(move || {
        let mut last = ticks();
        let mut at = std::time::Instant::now();
        loop {
            std::thread::sleep(Duration::from_millis(250));
            let now = ticks();
            let elapsed = at.elapsed().as_secs_f64();
            at = std::time::Instant::now();
            if let (Some(a), Some(b)) = (last, now) {
                // /proc/self/stat counts in ticks of 1/100 s (USER_HZ on Linux).
                let used = (b.saturating_sub(a)) as f64 / 100.0;
                let frac = (used / elapsed / cores).clamp(0.0, 1.0);
                CPU_PERMILLE.store((frac * 1000.0) as u64, Ordering::Relaxed);
            }
            last = now;
        }
    });
});

fn ticks() -> Option<u64> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    // After the name (in parentheses) come fields 3..; utime and stime are fields 14 and 15.
    let rest = &stat[stat.rfind(')')? + 2..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    Some(fields.get(11)?.parse::<u64>().ok()? + fields.get(12)?.parse::<u64>().ok()?)
}

/// Fraction of CPU used by the process (0..1 of all cores) over the last quarter second.
pub fn cpu() -> f64 {
    LazyLock::force(&SAMPLER);
    CPU_PERMILLE.load(Ordering::Relaxed) as f64 / 1000.0
}

/// How many job mutations may run at once right now (`max` = `limits::job_mutations()`).
/// With clients waiting for an isolate or the CPU nearly full, one (jobs never stop entirely);
/// with moderate CPU, a quarter; with idle CPU, all of them.
pub fn job_limit(max: usize) -> usize {
    let cpu = cpu();
    // Guaranteed floor (`VITRAL_JOB_MIN`, default 1): under pressure jobs never go below
    // this. Capped at max/4 so the floor never cancels the brake for clients or CPU.
    let floor = crate::limits::job_min().min(max / 4).max(1).min(max.max(1));
    if WAITING.load(Ordering::Relaxed) > 0 || cpu > crate::limits::job_cpu_high() {
        floor
    } else if cpu > crate::limits::job_cpu_low() {
        (max / 4).max(floor)
    } else {
        max
    }
}

/// Marks a client execution as waiting for an isolate while it lives. Only `start` creates it.
pub struct Waiting(());

impl Waiting {
    pub fn start() -> Self {
        WAITING.fetch_add(1, Ordering::Relaxed);
        Waiting(())
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        WAITING.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn with_clients_waiting_jobs_run_one_at_a_time() {
        let _w = super::Waiting::start();
        // Without VITRAL_JOB_MIN (tests do not set it) the floor is 1.
        assert_eq!(super::job_limit(16), 1);
    }
}
