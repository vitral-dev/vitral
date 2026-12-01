//! What the modules of this binary share: the admin token, set once for the whole process,
//! and the lock that serializes all of its tests (the token, the data browser semaphores and
//! the limit variables are process-wide).

pub const ADMIN: &str = "admin-test-token-0123456789";

pub fn lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

pub fn init() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        std::env::set_var("VITRAL_ADMIN_TOKEN", ADMIN);
    });
}
