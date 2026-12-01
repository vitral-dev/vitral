//! `/admin/data/*` and the `vak_` keys: they share the admin token, the data browser semaphores
//! and their limit variables, all of which are process-wide. Every test takes `support::lock` and
//! runs serially. The 404 without a token lives in `it_admin_off`, and the 429 in `tests/admin_data_busy.rs`.
//!
//! Each module keeps its file name: `cargo test --test it_admin_data <file>::`.

mod support;

mod admin_data;
mod admin_data_writes;
mod admin_keys;
