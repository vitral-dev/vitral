//! `/admin/data/*` and the `vak_` keys. The tests run in parallel: each one gives its server the admin
//! token and the writes switch (`support::settings`), and each engine has its own data browser
//! semaphores and test hooks. No test here writes the process environment. The 404 without a token
//! lives in `it_admin_off`, and the 429 of the reads in `tests/admin_data_busy.rs`.
//!
//! Each module keeps its file name: `cargo test --test it_admin_data <file>::`.

mod support;

mod admin_data;
mod admin_data_writes;
mod admin_keys;
