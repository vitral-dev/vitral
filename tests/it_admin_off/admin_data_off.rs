//! Without `VITRAL_ADMIN_TOKEN`, `/admin/data/*` does not exist (404).
use vitral::auth_config::AuthAdminConfig;
use vitral::harness::{self, TestServer};

#[tokio::test]
async fn without_token_data_browser_does_not_exist() {
    let server =
        TestServer::start_with_config(&harness::scenes_dir(), false, AuthAdminConfig::default())
            .await
            .unwrap();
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
