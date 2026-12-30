//! Native auth, `/admin/auth/*`, import, the redacted view and orgs. The tests run in parallel: each
//! one builds the settings of its server (`support::settings` and its variants: master key, admin token,
//! import and writes switches, trusted proxies, OAuth, bot check secret), and none writes the process
//! environment. The two that measure something process-wide run alone: `tests/auth_alerts.rs` (the count
//! of failed sign-ins) and `tests/auth_hash_slots.rs` (the password hashes in flight).
//!
//! Each module keeps its file name: `cargo test --test it_auth <file>::`.

mod support;

mod admin_data_redacted;
mod auth_account;
mod auth_admin;
mod auth_admin_secrets;
mod auth_bot;
mod auth_device;
mod auth_email;
mod auth_import;
mod auth_incident;
mod auth_native;
mod auth_notice;
mod auth_oauth;
mod auth_oauth_claude;
mod auth_passkey;
mod auth_password;
mod auth_sessions;
mod auth_totp;
mod orgs;
