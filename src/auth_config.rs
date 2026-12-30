//! Process settings of auth and the admin API, read once at startup and kept on the `Engine`.
//!
//! Auth and `/admin` requests use the engine's copy, so two engines in one process (tests) can have
//! different settings. That covers the `env_vars` table too: the engine reads and writes it with this
//! `master_key`. The CLI commands that run without an engine read `VITRAL_MASTER_KEY` from the
//! environment on their own.

use crate::auth_limits::TrustedProxy;
use crate::auth_oauth::Settings;

const IMPORT_VAR: &str = "VITRAL_AUTH_IMPORT";
const DATA_BROWSER_WRITES_VAR: &str = "VITRAL_DATA_BROWSER_WRITES";

/// `Default` is everything off, as with none of the variables set. No `Debug`: it holds secrets.
#[derive(Clone)]
pub struct AuthAdminConfig {
    /// `VITRAL_ADMIN_TOKEN` as given. Under 16 characters it counts as not set (`admin.rs`).
    pub admin_token: Option<String>,
    /// `VITRAL_MASTER_KEY`. The error of a malformed key is kept: each caller decides what it means.
    pub master_key: crate::envvars::MasterKey,
    /// `VITRAL_AUTH_IMPORT`: `POST /admin/auth/import` is on.
    pub auth_import: bool,
    /// `VITRAL_DATA_BROWSER_WRITES`: `POST /admin/data/tables/{table}/writes` is on.
    pub data_browser_writes: bool,
    /// `VITRAL_BOT_PROTECTION_SECRET`, trimmed. `None` if it is missing or blank.
    pub bot_secret: Option<String>,
    /// `VITRAL_TRUSTED_PROXIES` and `VITRAL_TRUSTED_PROXY_HEADER`.
    pub trusted_proxy: TrustedProxy,
    /// `VITRAL_OAUTH_*`.
    pub oauth: Settings,
}

impl Default for AuthAdminConfig {
    fn default() -> Self {
        Self {
            admin_token: None,
            master_key: Ok(None),
            auth_import: false,
            data_browser_writes: false,
            bot_secret: None,
            trusted_proxy: TrustedProxy::none(),
            oauth: Settings::default(),
        }
    }
}

impl AuthAdminConfig {
    /// Reads the environment. It does not log: the engine writes the startup notices at boot.
    pub fn from_env() -> Self {
        Self {
            admin_token: std::env::var(crate::admin::TOKEN_VAR).ok(),
            master_key: crate::envvars::master_key(),
            auth_import: switch(IMPORT_VAR),
            data_browser_writes: switch(DATA_BROWSER_WRITES_VAR),
            bot_secret: Self::bot_secret_from(std::env::var(crate::auth_bot::SECRET_VAR).ok()),
            trusted_proxy: TrustedProxy::from_env(),
            oauth: Settings::from_env(),
        }
    }

    /// `bot_secret` for a value of `VITRAL_BOT_PROTECTION_SECRET`: trimmed, and `None` if blank.
    pub fn bot_secret_from(raw: Option<String>) -> Option<String> {
        raw.map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    }
}

/// `1`, `true`, `on` or `yes`, case-insensitive. Anything else, including unset, is off.
fn switch(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| is_on(&value))
}

fn is_on(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "on" | "yes"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switches_accept_four_words() {
        for on in ["1", "true", "on", "yes", " TRUE ", "Yes"] {
            assert!(is_on(on), "{on:?}");
        }
        for off in ["", " ", "0", "false", "off", "no", "2", "enabled"] {
            assert!(!is_on(off), "{off:?}");
        }
    }

    #[test]
    fn default_is_everything_off() {
        let config = AuthAdminConfig::default();
        assert!(config.admin_token.is_none() && config.bot_secret.is_none());
        assert_eq!(config.master_key, Ok(None));
        assert!(!config.auth_import && !config.data_browser_writes);
        assert!(!config.trusted_proxy.reads_forwarded_header());
    }
}
