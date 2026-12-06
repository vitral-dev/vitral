//! Delivery of table-wide changes made straight to Postgres (`extwrites.rs`). Experimental.
//!
//! A table-wide change re-runs every subscriber of its table, so a writer that keeps committing
//! them would keep every one of those subscribers busy. The drain asks [`WideGate::split`] about
//! each batch of commits: the first table-wide change after a quiet period goes through at once,
//! and the ones that follow within `VITRAL_EXT_GLOBAL_MIN_SECS` are merged into one wake that
//! fires when that time is up. A global change (`TRUNCATE`) is gated the same way, as its own
//! scope.
//!
//! Only delivery waits. The commit row is already written and numbered, so optimistic validation
//! sees the change at once; when the wake fires, the change goes through the usual matching with
//! its original number, so a subscriber that has re-run since (and so read the new data) is left
//! alone. Row-level and per-tenant coarse changes, engine commits and reconcile commits are never
//! held. State is in memory: a restart invalidates every subscription anyway.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::anno::{self, Change};

/// Commit rows written by the capture (`commits.origin`).
pub const ORIGIN_EXT: &str = "ext";

/// Commit rows written by `POST /admin/external-write` (`exthint.rs`) that ask for the derived
/// entries to be rebuilt too.
pub const ORIGIN_HINT: &str = "ext-hint";

/// The same, from a request with `rebuild: false`: subscribers re-run and nothing is rebuilt.
pub const ORIGIN_NOTIFY: &str = "ext-notify";

/// Does a commit with this origin stand for a write the engine did not see? Its table-wide
/// changes are delivered with the delay.
fn is_external(origin: &str) -> bool {
    matches!(origin, ORIGIN_EXT | ORIGIN_HINT | ORIGIN_NOTIFY)
}

/// Entries of `last` kept before the ones older than the delay are dropped.
const LAST_KEEP: usize = 1024;

/// One batch of commits as the drain sees it: (number, origin, changes).
pub type Row = (i64, String, Vec<Change>);

#[derive(Default)]
pub struct WideGate {
    delay: Duration,
    /// Scope (table name, or `*` for global) -> when its last table-wide change went through.
    last: HashMap<String, Instant>,
    /// Scope -> the newest held change. One is enough: all of a scope's table-wide changes read
    /// the same, and a subscriber needs a re-run if any is newer than its last result.
    held: HashMap<String, (i64, Change)>,
    /// Held changes whose time is up: the next drain matches them like any other change.
    due: Vec<(i64, Change)>,
}

/// What [`WideGate::split`] decided for a batch.
#[derive(Default, Debug)]
pub struct Split {
    /// Commits to match now: the changes that are not held, plus the ones that came due.
    pub now: Vec<(i64, Vec<Change>)>,
    /// Wakes to arm: the scope and how long to wait.
    pub timers: Vec<(String, Duration)>,
    /// External commits in the batch (raw writes and admin announcements).
    pub external: u64,
    /// Table-wide changes seen in the batch.
    pub wide: u64,
    /// Of those, the ones held for a later wake.
    pub delayed: u64,
}

impl WideGate {
    pub fn new(delay_secs: u64) -> Self {
        Self {
            delay: Duration::from_secs(delay_secs),
            ..Self::default()
        }
    }

    /// Splits `rows` into what to match now and what to hold, and takes the changes that came due.
    pub fn split(&mut self, now: Instant, rows: Vec<Row>) -> Split {
        let mut out = Split::default();
        for (num, origin, changes) in rows {
            if !is_external(&origin) {
                out.now.push((num, changes));
                continue;
            }
            out.external += 1;
            let mut keep = Vec::with_capacity(changes.len());
            for change in changes {
                if !anno::is_table_wide(&change) {
                    keep.push(change);
                    continue;
                }
                out.wide += 1;
                if self.delay.is_zero() {
                    keep.push(change);
                    continue;
                }
                let scope = change.table.clone();
                if let Some((held_num, _)) = self.held.get_mut(&scope) {
                    *held_num = (*held_num).max(num);
                    out.delayed += 1;
                    continue;
                }
                match self.last.get(&scope).map(|t| now.saturating_duration_since(*t)) {
                    Some(since) if since < self.delay => {
                        out.timers.push((scope.clone(), self.delay - since));
                        self.held.insert(scope, (num, change));
                        out.delayed += 1;
                    }
                    _ => {
                        self.last.insert(scope, now);
                        keep.push(change);
                    }
                }
            }
            if !keep.is_empty() {
                out.now.push((num, keep));
            }
        }
        for (num, change) in self.due.drain(..) {
            out.now.push((num, vec![change]));
        }
        if self.last.len() > LAST_KEEP {
            let delay = self.delay;
            self.last
                .retain(|_, t| now.saturating_duration_since(*t) < delay);
        }
        out
    }

    /// `scope` has a table-wide change waiting for its wake.
    pub fn is_held(&self, scope: &str) -> bool {
        self.held.contains_key(scope)
    }

    /// The wake of `scope` fired: its held change comes due at the next [`split`](Self::split),
    /// and the quiet period starts over from now.
    pub fn fire(&mut self, now: Instant, scope: &str) {
        if let Some(held) = self.held.remove(scope) {
            self.due.push(held);
            self.last.insert(scope.to_string(), now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn wide(table: &str) -> Change {
        Change {
            table: table.into(),
            id: "*".into(),
            tenant_id: "*".into(),
            before: Some(json!({"$unknown": true})),
            after: Some(json!({"$unknown": true})),
        }
    }

    fn coarse(table: &str, tenant: &str) -> Change {
        Change { tenant_id: tenant.into(), ..wide(table) }
    }

    fn row_change(table: &str) -> Change {
        Change {
            table: table.into(),
            id: "a".into(),
            tenant_id: "t".into(),
            before: None,
            after: Some(json!({"id": "a", "tenantId": "t"})),
        }
    }

    fn ext(num: i64, changes: Vec<Change>) -> Row {
        (num, ORIGIN_EXT.into(), changes)
    }

    fn nums(split: &Split) -> Vec<i64> {
        split.now.iter().map(|(n, _)| *n).collect()
    }

    #[test]
    fn hints_are_spaced_like_raw_writes() {
        let t0 = Instant::now();
        let mut gate = WideGate::new(10);
        let row = |num, origin: &str| (num, origin.to_string(), vec![wide("orders")]);
        assert_eq!(nums(&gate.split(t0, vec![row(1, ORIGIN_HINT)])), vec![1]);
        let next = gate.split(
            t0,
            vec![row(2, ORIGIN_NOTIFY), row(3, ORIGIN_EXT), row(4, ORIGIN_HINT)],
        );
        assert!(next.now.is_empty());
        assert_eq!((next.wide, next.delayed), (3, 3));
    }

    #[test]
    fn first_goes_through_and_the_rest_merge_into_one_wake() {
        let t0 = Instant::now();
        let mut gate = WideGate::new(10);
        let a = gate.split(t0, vec![ext(1, vec![wide("orders")])]);
        assert_eq!((nums(&a), a.wide, a.delayed, a.timers.len()), (vec![1], 1, 0, 0));

        let t1 = t0 + Duration::from_millis(100);
        let b = gate.split(t1, vec![ext(2, vec![wide("orders")]), ext(3, vec![wide("orders")])]);
        assert!(b.now.is_empty());
        assert_eq!((b.wide, b.delayed), (2, 2));
        assert_eq!(b.timers.len(), 1, "one timer per scope");
        assert_eq!(b.timers[0].0, "orders");
        assert_eq!(b.timers[0].1, Duration::from_millis(9_900));

        // Another one while armed: merged, no second timer.
        let c = gate.split(t1, vec![ext(4, vec![wide("orders")])]);
        assert!(c.now.is_empty() && c.timers.is_empty());
        assert_eq!(c.delayed, 1);

        // Nothing is due until the timer fires; then the newest number comes through, once.
        let t2 = t0 + Duration::from_secs(10);
        assert!(gate.split(t1, vec![]).now.is_empty());
        gate.fire(t2, "orders");
        let d = gate.split(t2, vec![]);
        assert_eq!(nums(&d), vec![4]);
        assert!(gate.split(t2, vec![]).now.is_empty());
    }

    #[test]
    fn firing_starts_a_new_quiet_period() {
        let t0 = Instant::now();
        let mut gate = WideGate::new(10);
        gate.split(t0, vec![ext(1, vec![wide("orders")])]);
        gate.split(t0, vec![ext(2, vec![wide("orders")])]);
        let fired = t0 + Duration::from_secs(10);
        gate.fire(fired, "orders");
        gate.split(fired, vec![]);
        let again = gate.split(fired + Duration::from_secs(1), vec![ext(3, vec![wide("orders")])]);
        assert!(again.now.is_empty());
        assert_eq!(again.timers[0].1, Duration::from_secs(9));
        // The wake fires and delivers it; after a quiet period the next one goes straight through.
        let woke = fired + Duration::from_secs(10);
        gate.fire(woke, "orders");
        assert_eq!(nums(&gate.split(woke, vec![])), vec![3]);
        let late = gate.split(woke + Duration::from_secs(60), vec![ext(5, vec![wide("orders")])]);
        assert_eq!(nums(&late), vec![5]);
    }

    #[test]
    fn scopes_are_independent_and_global_has_its_own() {
        let t0 = Instant::now();
        let mut gate = WideGate::new(10);
        gate.split(t0, vec![ext(1, vec![wide("orders")])]);
        let other = gate.split(t0, vec![ext(2, vec![wide("notes")])]);
        assert_eq!(nums(&other), vec![2], "another table is not held");
        let g1 = gate.split(t0, vec![ext(3, vec![wide("*")])]);
        assert_eq!(nums(&g1), vec![3], "the first global change goes through");
        let g2 = gate.split(t0, vec![ext(4, vec![wide("*")])]);
        assert!(g2.now.is_empty());
        assert_eq!(g2.timers[0].0, "*");
    }

    #[test]
    fn only_external_table_wide_changes_are_held() {
        let t0 = Instant::now();
        let mut gate = WideGate::new(10);
        gate.split(t0, vec![ext(1, vec![wide("orders")])]);
        let rows = vec![
            ext(2, vec![row_change("orders")]),
            ext(3, vec![coarse("orders", "t")]),
            (4, "ext-reconcile".to_string(), vec![wide("orders")]),
            (5, "engine".to_string(), vec![wide("orders")]),
            // A mixed commit: the table-wide part is held, the row-level part is not.
            ext(6, vec![row_change("orders"), wide("orders")]),
        ];
        let split = gate.split(t0, rows);
        assert_eq!(nums(&split), vec![2, 3, 4, 5, 6]);
        assert_eq!(split.now[4].1, vec![row_change("orders")]);
        assert_eq!((split.wide, split.delayed), (1, 1));
    }

    #[test]
    fn zero_delay_holds_nothing_but_still_counts() {
        let t0 = Instant::now();
        let mut gate = WideGate::new(0);
        let rows = vec![ext(1, vec![wide("orders")]), ext(2, vec![wide("orders")])];
        let split = gate.split(t0, rows);
        assert_eq!(nums(&split), vec![1, 2]);
        assert_eq!((split.wide, split.delayed, split.timers.len()), (2, 0, 0));
    }

    #[test]
    fn firing_an_empty_scope_is_harmless() {
        let t0 = Instant::now();
        let mut gate = WideGate::new(10);
        gate.fire(t0, "orders");
        assert!(gate.split(t0, vec![]).now.is_empty());
    }
}
