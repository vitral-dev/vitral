//! The monotonic clock of the in-memory parts that measure an interval or wait for one: the token
//! buckets of `quota.rs`, the loop of `alerts.rs` and the rounds of `extwatchdog.rs`. The engine
//! runs on [`SystemClock`]; a test passes a [`ManualClock`] and moves it by hand. The database's
//! time (`now()`, `clock_timestamp()`) and a scene's `Date` do not go through here.

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use tokio::sync::watch;

pub trait Clock: Debug + Send + Sync {
    fn now(&self) -> Instant;

    /// Completes once `time` has passed on this clock, counted from the call (not the first poll).
    fn sleep(&self, time: Duration) -> BoxFuture<'static, ()>;
}

#[derive(Debug)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep(&self, time: Duration) -> BoxFuture<'static, ()> {
        Box::pin(tokio::time::sleep(time))
    }
}

/// The shared [`SystemClock`].
pub fn system() -> Arc<dyn Clock> {
    static SYSTEM: LazyLock<Arc<SystemClock>> = LazyLock::new(|| Arc::new(SystemClock));
    SYSTEM.clone()
}

/// A clock that stands still until [`ManualClock::advance`]. Only tests use it.
#[derive(Debug)]
pub struct ManualClock {
    /// A watch channel is a lock around the state plus a wakeup that cannot be missed: a receiver
    /// that checks the state and then waits is woken by any change made since the check.
    state: watch::Sender<Manual>,
}

#[derive(Debug)]
struct Manual {
    now: Instant,
    next_id: u64,
    /// The deadline of every sleep that is not over yet.
    asleep: BTreeMap<u64, Instant>,
}

impl ManualClock {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self {
            state: watch::Sender::new(Manual {
                now: Instant::now(),
                next_id: 0,
                asleep: BTreeMap::new(),
            }),
        }
    }

    /// Moves the clock and ends the sleeps whose deadline it reaches.
    pub fn advance(&self, by: Duration) {
        self.state.send_modify(|m| {
            m.now += by;
            let now = m.now;
            m.asleep.retain(|_, until| *until > now);
        });
    }

    /// Waits until a task sleeps on this clock. A sleep that an `advance` has ended does not count,
    /// even if its task has not run since: after an `advance`, this waits for the next sleep.
    pub async fn sleeping(&self) {
        let mut state = self.state.subscribe();
        let _ = state.wait_for(|m| !m.asleep.is_empty()).await;
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Instant {
        self.state.borrow().now
    }

    fn sleep(&self, time: Duration) -> BoxFuture<'static, ()> {
        let mut id = 0;
        self.state.send_modify(|m| {
            id = m.next_id;
            m.next_id += 1;
            if !time.is_zero() {
                m.asleep.insert(id, m.now + time);
            }
        });
        let mut state = self.state.subscribe();
        let entry = Asleep {
            state: self.state.clone(),
            id,
        };
        Box::pin(async move {
            let _ = state.wait_for(|m| !m.asleep.contains_key(&id)).await;
            drop(entry);
        })
    }
}

/// Takes a sleep out of the list when its future is dropped before the deadline.
struct Asleep {
    state: watch::Sender<Manual>,
    id: u64,
}

impl Drop for Asleep {
    fn drop(&mut self) {
        self.state
            .send_if_modified(|m| m.asleep.remove(&self.id).is_some());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;

    const SEC: Duration = Duration::from_secs(1);

    #[test]
    fn time_moves_only_by_hand() {
        let clock = ManualClock::new();
        let start = clock.now();
        assert_eq!(clock.now(), start);
        clock.advance(SEC * 90);
        assert_eq!(clock.now() - start, SEC * 90);
    }

    #[test]
    fn a_sleep_ends_at_its_deadline_and_not_before() {
        let clock = ManualClock::new();
        let mut sleep = clock.sleep(SEC * 2);
        assert!((&mut sleep).now_or_never().is_none());
        clock.advance(SEC);
        assert!((&mut sleep).now_or_never().is_none());
        clock.advance(SEC);
        assert!((&mut sleep).now_or_never().is_some());
        assert!(clock.sleep(Duration::ZERO).now_or_never().is_some());
    }

    #[test]
    fn an_advance_before_the_first_poll_counts() {
        let clock = ManualClock::new();
        let sleep = clock.sleep(SEC);
        clock.advance(SEC);
        assert!(sleep.now_or_never().is_some());
    }

    #[test]
    fn sleeping_ignores_a_sleep_that_ended_or_was_dropped() {
        let clock = ManualClock::new();
        assert!(clock.sleeping().now_or_never().is_none());
        let ended = clock.sleep(SEC);
        assert!(clock.sleeping().now_or_never().is_some());
        clock.advance(SEC);
        assert!(clock.sleeping().now_or_never().is_none());
        drop(ended);
        let dropped = clock.sleep(SEC);
        drop(dropped);
        assert!(clock.sleeping().now_or_never().is_none());
    }

    /// The sleeper runs on another thread, so advances land at any point of its check and wait.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_advance_is_missed() {
        const TURNS: u32 = 2_000;
        let clock = Arc::new(ManualClock::new());
        let sleeper = clock.clone();
        let task = tokio::spawn(async move {
            for _ in 0..TURNS {
                sleeper.sleep(SEC).await;
            }
        });
        let drive = async {
            for _ in 0..TURNS {
                clock.sleeping().await;
                clock.advance(SEC);
            }
            task.await.unwrap();
        };
        tokio::time::timeout(SEC * 30, drive)
            .await
            .expect("a sleep never ended");
    }
}
