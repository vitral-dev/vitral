//! Without `VITRAL_ADMIN_TOKEN`, `/admin/keys` and `/admin/export` do not exist (404), like `/admin/env`.
//! Kept out of the binaries that set the token (`tests/admin.rs` sets it): env vars are process-wide.
use serde_json::json;
use vitral::harness::{self, TestServer};

#[tokio::test]
async fn admin_routes_do_not_exist_without_token() {
    unsafe { std::env::remove_var("VITRAL_ADMIN_TOKEN") };
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let base = server
        .url
        .replacen("ws://", "http://", 1)
        .trim_end_matches('/')
        .to_string();
    let http = reqwest::Client::new();
    let bearer = "admin-test-token-0123456789";
    let list = http
        .get(format!("{base}/admin/keys"))
        .bearer_auth(bearer)
        .send()
        .await
        .unwrap();
    assert_eq!(list.status(), 404);
    let create = http
        .post(format!("{base}/admin/keys"))
        .bearer_auth(bearer)
        .body(json!({ "name": "console-initial" }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(create.status(), 404);
    let revoke = http
        .delete(format!("{base}/admin/keys/harness"))
        .bearer_auth(bearer)
        .send()
        .await
        .unwrap();
    assert_eq!(revoke.status(), 404);
    let export = http
        .get(format!("{base}/admin/export"))
        .bearer_auth(bearer)
        .send()
        .await
        .unwrap();
    assert_eq!(export.status(), 404);
    let external = http
        .post(format!("{base}/admin/external-write"))
        .bearer_auth(bearer)
        .body(json!({ "table": "orders" }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(external.status(), 404);
    // Nothing was created or revoked.
    let keys = vitral::apikeys::list(server.pool()).await.unwrap();
    assert!(
        keys.iter()
            .all(|k| k.name != "console-initial" && k.revoked_at.is_none())
    );
    server.shutdown().await;
}
