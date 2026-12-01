//! Scene registration at startup: it has its own budget (`REGISTER_LIMIT`), not a query's,
//! and if the watchdog cuts it off the error says why.
//!
//! A single test, run serially: `test_delay_next_register` is process-wide.

use std::path::PathBuf;
use std::time::Duration;

use vitral::harness::TestServer;
use vitral::limits::{QUERY_LIMIT, REGISTER_LIMIT};

fn scene(tag: &str, text: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("vitral-boot-register-{}-{tag}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("app.ts"), text).unwrap();
    dir
}

#[tokio::test]
async fn registration_survives_slow_host_and_cutoff_says_timed_out() {
    assert!(REGISTER_LIMIT > QUERY_LIMIT + Duration::from_secs(2));
    // The host takes longer than a query to handle the first declaration (two engines starting at
    // once on a single-threaded runtime, a loaded machine): the engine still starts. Previously the
    // `QUERY_LIMIT` watchdog cut it off and startup failed with `registration: null`.
    let dir = scene("slow", r#"query("q", { args: {}, access: "user", handler: async () => 1 });"#);
    vitral::subscribe::test_delay_next_register((QUERY_LIMIT + Duration::from_secs(1)).as_millis() as u64);
    let started = TestServer::start(&dir, false).await;
    let _ = std::fs::remove_dir_all(&dir);
    let server = started.expect("a slow host should not prevent startup");
    server.shutdown().await;

    // A scene top level that never finishes: the watchdog cuts it off and the error is `timed out`, not
    // `null` (the value of V8's termination exception).
    let dir = scene(
        "loop",
        r#"
query("q", { args: {}, access: "user", handler: async () => 1 });
for (;;) {}
"#,
    );
    let started = TestServer::start(&dir, false).await;
    let _ = std::fs::remove_dir_all(&dir);
    let err = started.err().expect("should not have started");
    assert_eq!(err, "registration: timed out");
}
