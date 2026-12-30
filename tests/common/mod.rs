//! Helpers shared by the test binaries (`mod common;`, or by path from `tests/it/main.rs`).
use std::future::Future;
use std::time::Duration;

const POLL: Duration = Duration::from_millis(20);
const TIMEOUT: Duration = Duration::from_secs(30);

/// Polls `check` until it holds. Panics with `what` if it does not within a timeout meant for a
/// slow machine: a passing test never waits that long.
pub async fn wait_until<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    while !check().await {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting: {what}"
        );
        tokio::time::sleep(POLL).await;
    }
}
