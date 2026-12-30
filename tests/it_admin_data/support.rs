//! What the modules of this binary share: the admin token and the settings a test starts its server with.

use vitral::auth_config::AuthAdminConfig;

pub const ADMIN: &str = "admin-test-token-0123456789";

/// The admin token, and nothing else.
pub fn settings() -> AuthAdminConfig {
    AuthAdminConfig {
        admin_token: Some(ADMIN.into()),
        ..Default::default()
    }
}

/// [`settings`] with the data browser writes on.
pub fn write_settings() -> AuthAdminConfig {
    AuthAdminConfig {
        data_browser_writes: true,
        ..settings()
    }
}
