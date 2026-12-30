//! Checks, while the engine runs, that the capture of `extwrites.rs` is still in place, and puts
//! it back when it is not. Beta; only runs with `VITRAL_EXTERNAL_WRITES` on and
//! `VITRAL_EXT_WATCHDOG_SECS` above 0. See `docs/operations/external-writes.md`.
//!
//! Every interval the task reads the catalogs (a few cheap queries, on a connection of its own):
//!
//! - The four statement triggers on `documents` and the constraint trigger on `ext_mark` must
//!   exist and be `ENABLE ALWAYS`, and a fingerprint must be recorded in `schema_state`. Otherwise
//!   the problem is logged and the capture is reinstalled with the install of boot (the same
//!   advisory lock, `lock_timeout`, retries and tenant-key check), counted in
//!   `ext_watchdog_repairs`. A repair that fails (the objects belong to another role, for
//!   example) is logged and counted in `ext_watchdog_failures`; the engine keeps running and the
//!   next round tries again.
//! - The functions of the SQL hint (`vitral_ext_hint`, `vitral_ext_stage_as`) must exist with the
//!   argument list of the install and be `SECURITY DEFINER`. One that does not is logged and the
//!   capture is reinstalled the same way, but nothing is announced: no write was missed because of
//!   it. The reinstall is counted in `ext_watchdog_repairs` like any other, so it also fires the
//!   `ext_capture_broken` alert.
//! - A recorded fingerprint that is not this configuration's, with every trigger in place, is not
//!   repaired when another process installed it after this one did: that process runs another
//!   configuration (a rolling deploy, a worker with a different environment), and reinstalling
//!   would make the two undo each other every round. It is logged once and counted in
//!   `ext_watchdog_disagreements`. A fingerprint that changed without a new install (its time is
//!   not after this process's own) is repaired like a missing trigger.
//! - No role other than the engine's and the schema's owner may hold `CREATE` on the schema (the
//!   boot check). A holder is logged and counted in `ext_schema_create_exposed`. Nothing else
//!   happens: revoking is for the operator.
//! - The capture objects must be owned by a trusted role and closed to the others (the boot check,
//!   `extwrites::ownership_problems`): the functions, the staging tables, `documents` and
//!   `commits` owned by a trusted role; no `EXECUTE`, write (on a table or a column), `TRIGGER`,
//!   `REFERENCES` or sequence `UPDATE` for anyone else (a role the engine is a member of included),
//!   except `EXECUTE` on `vitral_ext_hint` for the roles the operator granted it to, never
//!   `PUBLIC`; no other trigger on those tables that runs a function of an untrusted owner; and
//!   the `SECURITY DEFINER` functions still pinned. A role that can connect and is a member of
//!   `pg_write_all_data` or `pg_maintain` is logged and counted apart, in `ext_owner_warnings`
//!   (start-up only warns about them, so they are not in the problems). A problem is logged once
//!   with the statements that fix it, and the number of them is `ext_owner_problems`. Never
//!   repaired: a reinstall cannot change an owner, and a role that is not the owner cannot replace
//!   the objects. The engine keeps running.
//! - A session that is not the engine's, or a prepared transaction, that holds the exclusive scope
//!   lock in a transaction older than `Config::wide_lock_long_secs` (30 s), or the shared one while
//!   a request for the exclusive one is waiting (every engine commit then queues behind that
//!   request), is logged once (for each transaction) and counted in the `ext_wide_lock_long_holds`
//!   gauge. Nothing is cancelled. The same round copies the database's count of table-wide flushes
//!   that slept for `VITRAL_EXT_WIDE_LOCK_MIN_MS` into the `ext_wide_throttled` gauge; the two reads
//!   are independent, so one that fails does not hide the other. At start-up the watchdog says once
//!   if the role cannot see other roles' sessions (neither a superuser nor a member of
//!   `pg_read_all_stats`), because the check would then find nothing.
//! - The sequences that hold the state of that limit must exist: one that is gone is logged and
//!   the capture is reinstalled like a missing hint function (nothing is announced).
//!
//! Writes made while a trigger was off were not recorded, so after a repair one global change is
//! announced (a `('*', '*')` `ext-hint` commit, the one a `TRUNCATE` makes): subscribers re-run and
//! the reconciler rebuilds the derived entries of every table that has them. The announcement is
//! owed from the round that finds the capture broken: if the repair fails, or the announcement
//! does, it is made at a later round, as soon as the capture is healthy. It is kept in memory, so
//! a restart between the repair and the announcement loses it.
//!
//! A check that cannot run (a statement timeout, no connection) is counted in
//! `ext_watchdog_check_errors`. It feeds `ext_watchdog_failures`, and so the alert, only when the
//! checks of [`CHECK_ERRORS_BEFORE_ALERT`] rounds in a row failed.

use std::sync::Arc;
use std::time::Duration;

use sqlx::PgPool;
use tokio::sync::watch;

use crate::anno;
use crate::clock::Clock;
use crate::exthint::{self, Failure, Request};
use crate::extwrites::{self, Config};
use crate::metrics::{self, Counter};
use crate::sequence::Kick;

/// `statement_timeout` of the connection the checks use, in milliseconds.
const QUERY_TIMEOUT_MS: u32 = 4_000;

/// Rounds in a row with a check that could not run before it counts as a failure.
const CHECK_ERRORS_BEFORE_ALERT: u32 = 3;

/// Starts the task when the feature and the checks are both on; does nothing otherwise. `clock`
/// only times the interval between rounds: install times are compared with the database's, so they
/// stay on the real time of day (`now_micros`).
pub async fn spawn(
    pool: PgPool,
    kick: Arc<Kick>,
    cfg: &Config,
    clock: Arc<dyn Clock>,
    mut cancel: watch::Receiver<bool>,
) {
    if !cfg.enabled() || cfg.watchdog_secs == 0 {
        return;
    }
    let every = Duration::from_secs(cfg.watchdog_secs);
    // A connection of its own, so a check never waits behind clients; the repair and the
    // announcement use the engine's pool (the repair opens its own connection anyway).
    let probe = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .min_connections(0)
        .acquire_timeout(Duration::from_secs(5))
        .connect_lazy_with(
            (*pool.connect_options())
                .clone()
                .options([("statement_timeout", QUERY_TIMEOUT_MS.to_string())]),
        );
    // Logged once, here: the check for a long hold of the scope lock needs to see the other roles'
    // sessions, and without that it finds none and the gauge stays at 0.
    if matches!(extwrites::sees_all_sessions(&probe).await, Ok(false)) {
        eprintln!(
            "vitral: external writes watchdog: this role is neither a superuser nor a member of \
             pg_read_all_stats, so it cannot see the other roles' sessions: a writer that holds \
             the scope lock for long will not be found, and ext_wide_lock_long_holds stays at \
             0. Run: GRANT pg_read_all_stats TO <the engine's role>"
        );
    }
    let mut dog = Watchdog {
        pool,
        probe,
        kick,
        cfg: cfg.clone(),
        owed: false,
        exposed: Vec::new(),
        long_holders: Vec::new(),
        unowned: Vec::new(),
        warned: Vec::new(),
        installed: None,
        other: None,
        streak: Streak::default(),
    };
    // Boot has just installed this configuration or found it installed: its time is what a later
    // install by another process is compared with.
    dog.installed = installed_at_start(
        &extwrites::capture_state(&dog.probe, &dog.cfg).await,
        now_micros(),
    );
    tokio::spawn(async move {
        loop {
            if *cancel.borrow() {
                break;
            }
            let stop = tokio::select! {
                changed = cancel.changed() => changed.is_err() || *cancel.borrow(),
                _ = clock.sleep(every) => false,
            };
            if stop {
                break;
            }
            // A round that is still running at shutdown is dropped: its transaction rolls back
            // with the connection.
            let stop = tokio::select! {
                _ = dog.round() => false,
                changed = cancel.changed() => changed.is_err() || *cancel.borrow(),
            };
            if stop {
                break;
            }
        }
    });
}

/// This process's own clock, in microseconds since the epoch.
fn now_micros() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| i64::try_from(since.as_micros()).unwrap_or(i64::MAX))
}

/// The time of this process's install, from the first read of the catalogs. When that read failed
/// the start-up time (`now`) stands in for it: a fingerprint recorded before it, a stale one
/// restored from a backup, is still told apart from an install by another process after it.
fn installed_at_start(read: &Result<extwrites::Capture, String>, now: i64) -> Option<i64> {
    match read {
        Ok(state) => state
            .recorded
            .filter(|recorded| recorded.ours)
            .map(|recorded| recorded.applied_micros),
        Err(_) => Some(now),
    }
}

/// The holds in `found` that the last round (`seen`, their keys) did not report: a hold is logged
/// once, and a later long transaction of the same backend is another hold.
fn unreported<'a>(found: &'a [extwrites::WideHolder], seen: &[String]) -> Vec<&'a extwrites::WideHolder> {
    found.iter().filter(|h| !seen.contains(&h.key())).collect()
}

/// Rounds in a row in which a check could not run.
#[derive(Default)]
struct Streak(u32);

impl Streak {
    /// Records a round. `true` when the checks have failed for [`CHECK_ERRORS_BEFORE_ALERT`]
    /// rounds in a row, this one included (and so on every further round that fails too).
    fn note(&mut self, failed: bool) -> bool {
        self.0 = if failed { self.0.saturating_add(1) } else { 0 };
        self.0 >= CHECK_ERRORS_BEFORE_ALERT
    }
}

struct Watchdog {
    pool: PgPool,
    probe: PgPool,
    kick: Arc<Kick>,
    cfg: Config,
    /// A round found the capture broken and the change was not announced yet. Set before the
    /// repair is tried, and cleared by the announcement. Kept in memory only.
    owed: bool,
    /// The holders of `CREATE` last reported, so a standing exposure is logged once.
    exposed: Vec<String>,
    /// The holds of the scope lock last reported as too long ([`extwrites::WideHolder::key`]: the
    /// backend or prepared transaction and the start of its transaction), so one is logged once.
    long_holders: Vec<String>,
    /// The ownership and privilege problems last reported, so a standing one is logged once.
    unowned: Vec<String>,
    /// The same for the roles that reach every table through a predefined role.
    warned: Vec<String>,
    /// When this configuration's fingerprint was last seen recorded (microseconds since the
    /// epoch, the database's clock): the install of this process, or of another one with the same
    /// configuration.
    installed: Option<i64>,
    /// The time of the other configuration's install last reported, so it is logged once.
    other: Option<i64>,
    streak: Streak,
}

impl Watchdog {
    async fn round(&mut self) {
        metrics::bump(Counter::ExtWatchdogChecks, 1);
        let schema_failed = self.check_schema().await;
        let capture_failed = self.check_capture().await;
        let owners_failed = self.check_owners().await;
        let wide_failed = self.check_wide_lock().await;
        if self.streak.note(schema_failed || capture_failed || owners_failed || wide_failed) {
            metrics::bump(Counter::ExtWatchdogFailures, 1);
            eprintln!(
                "vitral: external writes watchdog: the checks could not run for \
                 {CHECK_ERRORS_BEFORE_ALERT} rounds in a row; the capture is not being watched"
            );
        }
    }

    /// `true` if the check could not run.
    async fn check_schema(&mut self) -> bool {
        match extwrites::schema_create_holders(&self.probe).await {
            Ok(holders) => {
                metrics::set(Counter::ExtSchemaCreateExposed, holders.len() as u64);
                if holders != self.exposed {
                    if holders.is_empty() {
                        eprintln!(
                            "vitral: external writes watchdog: no other role can CREATE in the \
                             engine's schema now"
                        );
                    } else {
                        eprintln!(
                            "vitral: external writes watchdog: {} can CREATE in the engine's \
                             schema, and the capture functions run as the engine role with that \
                             schema on their search_path: such a role could plant an overload \
                             that runs as the engine. Revoke CREATE on the schema from them \
                             (the engine does not change privileges)",
                            holders.join(", ")
                        );
                    }
                    self.exposed = holders;
                }
                false
            }
            Err(err) => {
                metrics::bump(Counter::ExtWatchdogCheckErrors, 1);
                eprintln!(
                    "vitral: external writes watchdog: could not check the schema privileges: {err}"
                );
                true
            }
        }
    }

    /// `true` if the check could not run. A problem is only reported: a reinstall cannot change who
    /// owns an object, and a role that is not its owner cannot replace it.
    async fn check_owners(&mut self) -> bool {
        match extwrites::ownership(&self.probe).await {
            Ok(extwrites::Ownership { problems, warnings }) => {
                metrics::set(Counter::ExtOwnerProblems, problems.len() as u64);
                metrics::set(Counter::ExtOwnerWarnings, warnings.len() as u64);
                if warnings != self.warned {
                    if warnings.is_empty() {
                        eprintln!(
                            "vitral: external writes watchdog: no role that can connect reaches \
                             every table through pg_write_all_data or pg_maintain now"
                        );
                    } else {
                        eprintln!(
                            "vitral: external writes watchdog: warning: some roles can reach the \
                             capture's tables through a predefined role, with no grant to revoke \
                             on them. Counted in ext_owner_warnings, not in ext_owner_problems:{}",
                            extwrites::problem_list(&warnings)
                        );
                    }
                    self.warned = warnings;
                }
                if problems != self.unowned {
                    if problems.is_empty() {
                        eprintln!(
                            "vitral: external writes watchdog: the capture objects are owned and \
                             protected as the install leaves them again"
                        );
                    } else {
                        eprintln!(
                            "vitral: external writes watchdog: the capture objects are not owned \
                             or protected as the capture needs (its functions run as their \
                             owner, so no other role may own them, call them or write its \
                             tables). Not reinstalling: that cannot fix it, and the engine does \
                             not change owners or privileges. Run these statements:{}",
                            extwrites::problem_list(&problems)
                        );
                    }
                    self.unowned = problems;
                }
                false
            }
            Err(err) => {
                metrics::bump(Counter::ExtWatchdogCheckErrors, 1);
                eprintln!(
                    "vitral: external writes watchdog: could not check who owns the capture \
                     objects: {err}"
                );
                true
            }
        }
    }

    /// Reads how many table-wide flushes the limit held back and whether a writer holds the scope
    /// lock for long in a way that stops the engine. Only reports: nothing is cancelled or
    /// terminated (a writer role's `idle_in_transaction_session_timeout` and `statement_timeout`
    /// are the fix). The two reads do not depend on each other: both run, whatever the first does.
    /// `true` if either check could not run.
    async fn check_wide_lock(&mut self) -> bool {
        let counter_failed = match extwrites::wide_throttled(&self.probe).await {
            Ok(n) => {
                metrics::set(Counter::ExtWideThrottled, n);
                false
            }
            Err(err) => {
                metrics::bump(Counter::ExtWatchdogCheckErrors, 1);
                eprintln!(
                    "vitral: external writes watchdog: could not read the wide-lock counter: {err}"
                );
                true
            }
        };
        let holders_failed =
            match extwrites::wide_lock_holders(&self.probe, self.cfg.wide_lock_long_secs).await {
                Ok(holders) => {
                    metrics::set(Counter::ExtWideLockLongHolds, holders.len() as u64);
                    for holder in unreported(&holders, &self.long_holders) {
                        let fix = if holder.gid.is_some() {
                            "COMMIT PREPARED or ROLLBACK PREPARED it (pg_prepared_xacts)"
                        } else {
                            "Set idle_in_transaction_session_timeout and statement_timeout on the \
                             writer roles"
                        };
                        eprintln!(
                            "vitral: external writes watchdog: {} has held {} in a transaction of \
                             {:.0} s. Not cancelled. {fix}",
                            holder.describe(),
                            holder.held(),
                            holder.xact_secs
                        );
                    }
                    self.long_holders = holders.iter().map(|h| h.key()).collect();
                    false
                }
                Err(err) => {
                    metrics::bump(Counter::ExtWatchdogCheckErrors, 1);
                    eprintln!(
                        "vitral: external writes watchdog: could not check who holds the scope \
                         lock: {err}"
                    );
                    true
                }
            };
        counter_failed || holders_failed
    }

    /// `true` if the check could not run.
    async fn check_capture(&mut self) -> bool {
        let state = match extwrites::capture_state(&self.probe, &self.cfg).await {
            Ok(state) => state,
            Err(err) => {
                metrics::bump(Counter::ExtWatchdogCheckErrors, 1);
                eprintln!("vitral: external writes watchdog: could not check the capture: {err}");
                return true;
            }
        };
        let mut problems = state.problems;
        let missing = state.missing_functions;
        match state.recorded {
            Some(recorded) if recorded.ours => {
                self.installed = Some(recorded.applied_micros);
                self.other = None;
            }
            // Every trigger is in place, so nothing was missed: only another process's install of
            // another configuration. Putting this one back would be undone by that process. A
            // missing hint function is not left alone, but it does not hide a fingerprint that
            // changed without a new install: that one is still a problem (the schema may have been
            // restored from an older dump), and the repair below then announces it.
            Some(recorded) if problems.is_empty() => {
                if self.installed.is_none_or(|ours| recorded.applied_micros > ours) {
                    if missing.is_empty() && self.other != Some(recorded.applied_micros) {
                        self.other = Some(recorded.applied_micros);
                        metrics::bump(Counter::ExtWatchdogDisagreements, 1);
                        eprintln!(
                            "vitral: external writes watchdog: another process installed a \
                             different capture configuration (the fingerprint recorded in \
                             schema_state is not this process's). Every process on this schema \
                             must run with the same VITRAL_EXTERNAL_WRITES and VITRAL_EXT_* \
                             settings and the same version. Not reinstalling: the triggers are \
                             in place"
                        );
                    }
                } else {
                    problems.push(
                        "the recorded install fingerprint changed without a new install"
                            .to_string(),
                    );
                }
            }
            _ => {}
        }
        if !problems.is_empty() || !missing.is_empty() {
            if problems.is_empty() {
                // The capture itself went on: nothing was missed, so nothing is announced.
                eprintln!(
                    "vitral: external writes watchdog: {}. Reinstalling the capture",
                    missing.join("; ")
                );
            } else {
                // Owed from here on, whatever the repair does: it may fail after its install
                // committed (the check that follows needs a connection), and the next round then
                // finds a healthy capture with nothing left to tell it that writes were missed.
                self.owed = true;
                eprintln!(
                    "vitral: external writes watchdog: the capture is broken ({}); writes made \
                     meanwhile were not recorded. Reinstalling it",
                    problems.join("; ")
                );
            }
            match extwrites::repair(&self.pool, &self.cfg).await {
                Ok(ran) => {
                    // Not counted when another process put it back first: nothing was changed
                    // here. The announcement is still made.
                    if ran {
                        metrics::bump(Counter::ExtWatchdogRepairs, 1);
                    }
                    self.other = None;
                    eprintln!("vitral: external writes watchdog: the capture is installed again");
                }
                Err(err) => {
                    metrics::bump(Counter::ExtWatchdogFailures, 1);
                    eprintln!(
                        "vitral: external writes watchdog: could not reinstall the capture \
                         (it will be tried again; the change is announced once the capture is \
                         healthy): {err}"
                    );
                    return false;
                }
            }
        }
        if self.owed {
            match self.announce().await {
                Ok(()) => {
                    self.owed = false;
                    eprintln!(
                        "vitral: external writes watchdog: announced a change to every table; \
                         subscribers re-run and derived data is rebuilt"
                    );
                }
                Err(err) => {
                    metrics::bump(Counter::ExtWatchdogFailures, 1);
                    eprintln!(
                        "vitral: external writes watchdog: could not announce the change after \
                         the repair (it will be tried again): {err}"
                    );
                }
            }
        }
        false
    }

    /// One global change, as a `TRUNCATE` writes it, with a rebuild of the derived entries. It
    /// covers a table that only a pattern matches, even one with no rows left.
    async fn announce(&self) -> Result<(), String> {
        let request = Request {
            table: anno::GLOBAL.to_string(),
            tenant: anno::ALL_TENANTS.to_string(),
            ids: Vec::new(),
            rebuild: true,
        };
        exthint::announce(&self.pool, &self.kick, &request)
            .await
            .map(|_| ())
            .map_err(|failure| match failure {
                Failure::Busy => "busy".to_string(),
                Failure::Internal(err) => err,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extwrites::{Capture, Recorded};

    fn read(ours: bool) -> Result<Capture, String> {
        Ok(Capture {
            problems: Vec::new(),
            missing_functions: Vec::new(),
            recorded: Some(Recorded { ours, applied_micros: 1_000 }),
        })
    }

    #[test]
    fn the_time_of_the_install_comes_from_the_first_read_or_else_from_start_up() {
        assert_eq!(installed_at_start(&read(true), 5_000), Some(1_000));
        assert_eq!(
            installed_at_start(&read(false), 5_000),
            None,
            "a fingerprint that is not ours is not our install"
        );
        assert_eq!(
            installed_at_start(&Err("statement timeout".to_string()), 5_000),
            Some(5_000),
            "a failed read does not leave every later fingerprint looking like another process's"
        );
    }

    fn hold(pid: i32, started_micros: i64) -> extwrites::WideHolder {
        extwrites::WideHolder {
            pid: Some(pid),
            gid: None,
            application_name: "psql".into(),
            role: "loader".into(),
            xact_secs: 40.0,
            started_micros,
            shared: false,
        }
    }

    #[test]
    fn a_hold_is_logged_once_and_a_new_transaction_of_the_same_backend_is_logged_again() {
        let first = [hold(7, 1_000)];
        assert_eq!(unreported(&first, &[]).len(), 1);
        let seen: Vec<String> = first.iter().map(|h| h.key()).collect();
        assert!(unreported(&first, &seen).is_empty(), "the same hold, the next round");
        // The backend finished that transaction and began another that is long too before the
        // next round: the same pid, a later start.
        let second = [hold(7, 9_000)];
        assert_eq!(unreported(&second, &seen).len(), 1);
        // Another backend, next to the first.
        let both = [hold(7, 1_000), hold(8, 2_000)];
        let new = unreported(&both, &seen);
        assert_eq!(new.len(), 1);
        assert_eq!(new[0].pid, Some(8));
    }

    #[test]
    fn the_checks_fail_only_after_three_rounds_in_a_row() {
        let mut streak = Streak::default();
        assert!(!streak.note(true));
        assert!(!streak.note(true));
        assert!(streak.note(true), "the third in a row");
        assert!(streak.note(true), "and every one after it");
        assert!(!streak.note(false), "a round that works starts the count again");
        assert!(!streak.note(true));
        assert!(!streak.note(true));
        assert!(!streak.note(false), "two, then a good one: never three in a row");
    }
}
