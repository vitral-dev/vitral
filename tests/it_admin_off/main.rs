//! Without `VITRAL_ADMIN_TOKEN`: `/admin` and `/admin/data/*` do not exist. Both tests remove the
//! token from the process and nothing sets it, which is why they live together, apart from the tests that do set it.
//!
//! Each module keeps its file name: `cargo test --test it_admin_off <file>::`.

mod admin_data_off;
mod admin_off;
