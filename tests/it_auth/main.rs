//! Native auth, `/admin/auth/*`, import, the redacted view and orgs: the tests that write
//! `VITRAL_MASTER_KEY`, `VITRAL_ADMIN_TOKEN`, `VITRAL_AUTH_IMPORT`, the trusted proxies, the
//! OAuth variables, the bot check secret and the alert settings. Those variables are process-wide, so every test in this binary takes the
//! same lock (`support::env_lock`) and runs serially, just as they did when each file was its
//! own binary and cargo ran them one at a time. Each test sets what it needs after taking it.
//!
//! Each module keeps its file name: `cargo test --test it_auth <file>::`.

mod support;

mod admin_data_redacted;
mod auth_account;
mod auth_admin;
mod auth_admin_secrets;
mod auth_alerts;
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
