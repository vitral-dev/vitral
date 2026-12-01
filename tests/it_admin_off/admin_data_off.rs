//! Without `VITRAL_ADMIN_TOKEN`, `/admin/data/*` does not exist (404). Kept outside `it_admin_data`: the
//! token is process-wide and `tests/it_admin_data/admin_data.rs` sets it.
use vitral::harness::{self, TestServer};

#[tokio::test]
async fn without_token_data_browser_does_not_exist() {
    unsafe { std::env::remove_var("VITRAL_ADMIN_TOKEN") };
    let server = TestServer::start(&harness::scenes_dir(), false).await.unwrap();
    let base = server
        .url
        .replacen("ws://", "http://", 1)
        .trim_end_matches('/')
        .to_string();
    let http = reqwest::Client::new();
    let bearer = "admin-test-token-0123456789";
    for (method, path) in [
        ("GET", "/admin/data/tables"),
        ("POST", "/admin/data/tables/deals/rows"),
        ("GET", "/admin/data/tables/deals/rows/x"),
        ("POST", "/admin/data/tables/deals/count"),
        ("POST", "/admin/data/tables/deals/writes"),
        ("GET", "/admin/data/audit"),
    ] {
        let res = match method {
            "GET" => http.get(format!("{base}{path}")).bearer_auth(bearer).send().await.unwrap(),
            _ => http
                .post(format!("{base}{path}"))
                .bearer_auth(bearer)
                .body("{}")
                .send()
                .await
                .unwrap(),
        };
        assert_eq!(res.status(), 404, "{method} {path}");
    }
    server.shutdown().await;
}
