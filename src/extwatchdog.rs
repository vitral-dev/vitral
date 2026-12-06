//! Checks, while the engine runs, that the capture of `extwrites.rs` is still in place, and puts
//! it back when it is not. Experimental; only runs with `VITRAL_EXTERNAL_WRITES` on and
//! `VITRAL_EXT_WATCHDOG_SECS` above 0. See `docs/operations/external-writes.md`.
//!
//! Every interval the task reads the catalogs (a few cheap queries, on a connection of its own):
//!
//! - The four statement triggers on `documents` and the constraint trigger on `ext_mark` must
//!   exist and be `ENABLE ALWAYS`, and the fingerprint recorded in `schema_state` must be the one
//!   this configuration installs. Otherwise the problem is logged and the capture is reinstalled
//!   with the install of boot (the same advisory lock, `lock_timeout`, retries and tenant-key
//!   check), counted in `ext_watchdog_repairs`. A repair that fails (the objects belong to another
//!   role, for example) is logged and counted in `ext_watchdog_failures`; the engine keeps running
//!   and the next round tries again.
//! - No role other than the engine's and the schema's owner may hold `CREATE` on the schema (the
//!   boot check). A holder is logged and counted in `ext_schema_create_exposed`. Nothing else
//!   happens: revoking is for the operator.
//!
//! Writes made while a trigger was off were not recorded, so after a repair every captured table
//! is announced as changed (a table-wide `ext-hint` commit, as `POST /admin/external-write` writes
//! it): subscribers re-run and the reconciler rebuilds the derived entries. If the announcement
//! fails it is tried again at the next round.

use std::sync::Arc;
use std::time::Duration;

use sqlx::PgPool;
use tokio::sync::watch;

use crate::anno;
use crate::exthint::{self, Failure, Request};
use crate::extwrites::{self, Config};
use crate::metrics::{self, Counter};
use crate::sequence::Kick;

/// `statement_timeout` of the connection the checks use, in milliseconds.
const QUERY_TIMEOUT_MS: u32 = 4_000;

/// Starts the task when the feature and the checks are both on; does nothing otherwise.
pub fn spawn(pool: PgPool, kick: Arc<Kick>, cfg: &Config, mut cancel: watch::Receiver<bool>) {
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
    let mut dog = Watchdog {
        pool,
        probe,
        kick,
        cfg: cfg.clone(),
        owed: false,
        exposed: Vec::new(),
    };
    tokio::spawn(async move {
        loop {
            if *cancel.borrow() {
                break;
            }
            let stop = tokio::select! {
                changed = cancel.changed() => changed.is_err() || *cancel.borrow(),
                _ = tokio::time::sleep(every) => false,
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

struct Watchdog {
    pool: PgPool,
    probe: PgPool,
    kick: Arc<Kick>,
    cfg: Config,
    /// A repair was made and the tables were not announced yet.
    owed: bool,
    /// The holders of `CREATE` last reported, so a standing exposure is logged once.
    exposed: Vec<String>,
}

impl Watchdog {
    async fn round(&mut self) {
        metrics::bump(Counter::ExtWatchdogChecks, 1);
        self.check_schema().await;
        self.check_capture().await;
    }

    async fn check_schema(&mut self) {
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
            }
            Err(err) => {
                metrics::bump(Counter::ExtWatchdogFailures, 1);
                eprintln!(
                    "vitral: external writes watchdog: could not check the schema privileges: {err}"
                );
            }
        }
    }

    async fn check_capture(&mut self) {
        let problems = match extwrites::capture_problems(&self.probe, &self.cfg).await {
            Ok(problems) => problems,
            Err(err) => {
                metrics::bump(Counter::ExtWatchdogFailures, 1);
                eprintln!("vitral: external writes watchdog: could not check the capture: {err}");
                return;
            }
        };
        if !problems.is_empty() {
            eprintln!(
                "vitral: external writes watchdog: the capture is broken ({}); writes made \
                 meanwhile were not recorded. Reinstalling it",
                problems.join("; ")
            );
            match extwrites::repair(&self.pool, &self.cfg).await {
                Ok(()) => {
                    metrics::bump(Counter::ExtWatchdogRepairs, 1);
                    self.owed = true;
                    eprintln!("vitral: external writes watchdog: the capture is installed again");
                }
                Err(err) => {
                    metrics::bump(Counter::ExtWatchdogFailures, 1);
                    eprintln!(
                        "vitral: external writes watchdog: could not reinstall the capture \
                         (it will be tried again): {err}"
                    );
                    return;
                }
            }
        }
        if self.owed {
            match self.announce().await {
                Ok(tables) => {
                    self.owed = false;
                    eprintln!(
                        "vitral: external writes watchdog: announced a change to {tables} \
                         table(s); subscribers re-run and derived data is rebuilt"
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
    }

    /// One table-wide change per captured table, with a rebuild of its derived entries. Returns
    /// how many tables.
    async fn announce(&self) -> Result<usize, String> {
        let tables = extwrites::captured_tables(&self.pool, &self.cfg).await?;
        for table in &tables {
            let request = Request {
                table: table.clone(),
                tenant: anno::ALL_TENANTS.to_string(),
                ids: Vec::new(),
                rebuild: true,
            };
            exthint::announce(&self.pool, &self.kick, &request)
                .await
                .map_err(|failure| match failure {
                    Failure::Busy => format!("table {table}: busy"),
                    Failure::Internal(err) => format!("table {table}: {err}"),
                })?;
        }
        Ok(tables.len())
    }
}
