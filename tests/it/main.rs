//! Integration tests that share one process: one binary instead of one per file, so `cargo test`
//! links the engine and V8 once. Each module is the file that used to be its own binary and keeps
//! its name: `cargo test --test it <file>::` runs only that file.
//!
//! Only tests live here that don't write a process env value another test reads, and don't change
//! global state another test asserts. Each test starts its engine in its own schema and uses its
//! own role, reader and folder names. Advisory locks span the whole database: no test here holds
//! the scope lock by hand while waiting on another commit (those, `tests/tenant_locks.rs` and
//! `tests/tenant_scope_all.rs`, still run on their own). `/metrics` counters are compared with
//! `>=` or `>`: nobody here resets them (`bench_fanout` does, and it is ignored: it runs alone,
//! with its own filter).
//!
//! One module sets a variable once and never clears it: `access_drift` (`VITRAL_MASTER_KEY`).
//! No other module in this binary uses native auth, `vitral env` or `process.env`, so they don't
//! change what the others see.
//!
//! Whatever needs its own process stays outside: the standalone files in `tests/` and the
//! `it_auth`, `it_admin_data` and `it_admin_off` groups.

#[path = "../common/mod.rs"]
mod common;
mod support;

mod access;
mod access_check;
mod action_dispatch;
mod access_drift;
mod access_lint;
mod access_repo;
mod auth;
mod auth_limits;
mod backfill;
mod backup;
mod bench_commits;
mod bench_fanout;
mod board;
mod catalog;
mod commit_direct;
mod commit_order;
mod concurrency;
mod crypto;
mod effects;
mod external_writes;
mod external_writes_delay;
mod external_writes_edges;
mod external_writes_owner;
mod external_writes_reconcile;
mod external_writes_sql_hint;
mod files;
mod http_api;
mod http_routes;
mod idempotency;
mod import_batch;
mod index_build;
mod indexes;
mod jobs;
mod lists;
mod members;
mod ops;
mod personal_app;
mod scene_access;
mod schema;
mod schema_locks;
mod search;
mod security;
mod sql_door;
mod sql_read;
mod stale_commit;
mod vectors;
mod vectors_halfvec;
mod warm_scene;
