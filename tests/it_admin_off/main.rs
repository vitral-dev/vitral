//! Without an admin token: `/admin` and `/admin/data/*` do not exist. Both tests start their server with
//! settings that have none (`AuthAdminConfig::default`), so they read and write nothing process-wide.
//!
//! Each module keeps its file name: `cargo test --test it_admin_off <file>::`.

mod admin_data_off;
mod admin_off;
