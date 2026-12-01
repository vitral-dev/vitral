//! `process.env` in scenes: container (`VITRAL_ENV_*`) and encrypted table, without a restart.
use std::path::PathBuf;
use std::time::Duration;

use vitral::harness::{TestServer, WsClient};
use serde_json::{Value, json};

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/env")
}

const ADMIN: &str = "admin-test-token-0123456789";

/// Once, before any engine starts: process variables are shared by the whole binary.
fn init() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        std::env::set_var("VITRAL_ENV_FROM_CONTAINER", "container-1");
        std::env::set_var("VITRAL_ENV_SHADOWED", "from-container");
        std::env::set_var("VITRAL_MASTER_KEY", "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff");
        std::env::set_var("VITRAL_ADMIN_TOKEN", ADMIN);
    });
}

async fn query(server: &TestServer, name: &str) -> Value {
    let ws = WsClient::connect(&server.url).await.unwrap();
    let out = ws.subscribe("q", "read", json!({ "name": name })).await.unwrap();
    out["result"].clone()
}

fn http_base(server: &TestServer) -> String {
    server.url.replacen("ws://", "http://", 1).trim_end_matches('/').to_string()
}

#[tokio::test]
async fn container_reaches_queries_mutations_actions_and_http() {
    init();
    let server = TestServer::start(&dir(), false).await.unwrap();
    let r = query(&server, "FROM_CONTAINER").await;
    assert_eq!(r, json!({ "value": "container-1", "atLoad": "container-1" }));
    // Only VITRAL_ENV_* values: neither DATABASE_URL nor the master key.
    assert_eq!(query(&server, "DATABASE_URL").await["value"], Value::Null);
    assert_eq!(query(&server, "VITRAL_MASTER_KEY").await["value"], Value::Null);
    assert_eq!(query(&server, "MASTER_KEY").await["value"], Value::Null);

    let ws = WsClient::connect(&server.url).await.unwrap();
    let m = ws.mutate("m", "save", json!({ "name": "FROM_CONTAINER" })).await.unwrap();
    assert_eq!(m["result"]["value"], "container-1", "{m}");

    ws.mutate("m2", "later", json!({ "name": "FROM_CONTAINER" })).await.unwrap();
    for _ in 0..20 {
        server.tick_job().await.unwrap();
    }
    let seen = ws.subscribe("s", "seen", json!({ "kind": "action" })).await.unwrap();
    assert_eq!(seen["result"][0]["value"], "container-1", "{seen}");

    let body: Value = reqwest::get(format!("{}/http/env", http_base(&server))).await.unwrap().text().await.unwrap().parse::<Value>().unwrap();
    assert_eq!(body["value"], "container-1");

    let frozen = ws.subscribe("f", "frozen", json!({})).await.unwrap();
    assert_eq!(frozen["result"], json!({ "added": null, "isGlobal": "undefined" }));
    server.shutdown().await;
}

#[tokio::test]
async fn encrypted_table_applies_without_restart_and_wins_over_container() {
    init();
    let server = TestServer::start(&dir(), false).await.unwrap();
    let ws = WsClient::connect(&server.url).await.unwrap();
    let first = ws.subscribe("live", "read", json!({ "name": "API_KEY" })).await.unwrap();
    assert_eq!(first["result"]["value"], Value::Null);

    vitral::envvars::set(server.pool(), "API_KEY", "sk_test_abcdef123").await.unwrap();
    // The live subscription gets the new value without a document commit (NOTIFY vitral_env).
    let got = ws
        .wait_match(|m| m["id"] == "live" && m["result"]["value"] == "sk_test_abcdef123", Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(got["type"], "result");

    // Encrypted at rest: the plaintext does not appear in the row.
    let raw: Vec<u8> = sqlx::query_scalar("SELECT value FROM env_vars WHERE name = 'API_KEY'")
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert!(!raw.windows(7).any(|w| w == b"sk_test"));
    // What goes to the engine log (function errors, job `last_error`) does not include the value.
    assert_eq!(
        vitral::envvars::logged("Error: failed with sk_test_abcdef123 inside"),
        "Error: failed with [redacted] inside"
    );

    // The table wins; removing it brings back the container value.
    assert_eq!(query(&server, "SHADOWED").await["value"], "from-container");
    vitral::envvars::set(server.pool(), "SHADOWED", "from-table").await.unwrap();
    server.engine.reload_env().await.unwrap();
    assert_eq!(query(&server, "SHADOWED").await["value"], "from-table");
    let list = vitral::envvars::list(server.pool()).await.unwrap();
    let shadowed = list.iter().find(|e| e.name == "SHADOWED").unwrap();
    assert_eq!(shadowed.source, "table (overrides container)");
    assert!(vitral::envvars::unset(server.pool(), "SHADOWED").await.unwrap());
    server.engine.reload_env().await.unwrap();
    assert_eq!(query(&server, "SHADOWED").await["value"], "from-container");

    // No changes, no reload.
    assert!(!server.engine.reload_env().await.unwrap());

    // Same name and size validation as the documented limits.
    assert!(vitral::envvars::set(server.pool(), "1BAD", "x").await.is_err());
    assert!(vitral::envvars::set(server.pool(), "BIG", &"x".repeat(8 * 1024 + 1)).await.is_err());

    // `vitral export` does not include variables.
    let zip = std::env::temp_dir().join(format!("vitral-env-export-{}.zip", std::process::id()));
    vitral::transfer::export(&server.engine, &zip, None).await.unwrap();
    let bytes = std::fs::read(&zip).unwrap();
    let _ = std::fs::remove_file(&zip);
    assert!(!bytes.windows(7).any(|w| w == b"sk_test"));
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
    for i in 0..archive.len() {
        let mut f = archive.by_index(i).unwrap();
        let name = f.name().to_string();
        assert!(!name.contains("env_vars") && !name.contains("env_version"), "{name}");
        let mut raw = Vec::new();
        std::io::Read::read_to_end(&mut f, &mut raw).unwrap();
        // Decompressed: neither the plaintext nor the bytes (an encrypted table copied as binary).
        assert!(!raw.windows(7).any(|w| w == b"sk_test"), "{name}");
        assert!(!raw.windows(8).any(|w| w == b"env_vars"), "{name}");
    }
    server.shutdown().await;
}

#[tokio::test]
async fn other_key_does_not_boot_and_admin_api_requires_its_token() {
    init();
    let server = TestServer::start(&dir(), false).await.unwrap();
    vitral::envvars::set(server.pool(), "TOKEN_X", "secret-value-9").await.unwrap();
    let base = http_base(&server);
    let http = reqwest::Client::new();
    let no = http.get(format!("{base}/admin/env")).send().await.unwrap();
    assert_eq!(no.status(), 401);
    let bad = http.get(format!("{base}/admin/env")).bearer_auth("x".repeat(ADMIN.len())).send().await.unwrap();
    assert_eq!(bad.status(), 401);
    let listed: Value = http.get(format!("{base}/admin/env")).bearer_auth(ADMIN).send().await.unwrap().text().await.unwrap().parse::<Value>().unwrap();
    let text = listed.to_string();
    assert!(text.contains("TOKEN_X") && !text.contains("secret-value-9"), "the list does not include values: {text}");
    let put = http
        .put(format!("{base}/admin/env/VIA_API"))
        .bearer_auth(ADMIN)
        .body(json!({ "value": "from-api-77" }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(put.status(), 204);
    assert_eq!(query(&server, "VIA_API").await["value"], "from-api-77", "applied by the time it responds");
    let one: Value = http.get(format!("{base}/admin/env/VIA_API")).bearer_auth(ADMIN).send().await.unwrap().text().await.unwrap().parse::<Value>().unwrap();
    assert_eq!(one["value"], "from-api-77");
    let del = http.delete(format!("{base}/admin/env/VIA_API")).bearer_auth(ADMIN).send().await.unwrap();
    assert_eq!(del.status(), 204);
    assert_eq!(query(&server, "VIA_API").await["value"], Value::Null);

    // With a different master key: decryption fails with a clear error (startup does not continue without the variables).
    let rows: Vec<(String, Vec<u8>, Vec<u8>)> = sqlx::query_as("SELECT name, nonce, value FROM env_vars")
        .fetch_all(server.pool())
        .await
        .unwrap();
    let other = vitral::envvars::parse_key(&vitral::envvars::new_key_hex()).unwrap();
    let (name, nonce, ct) = &rows[0];
    let err = vitral::envvars::decrypt(&other, name, nonce, ct).unwrap_err();
    assert!(err.contains("VITRAL_MASTER_KEY"), "{err}");
    // The startup load (`Engine::boot` propagates it with `?`): with a different key or no key, it errors.
    let err = vitral::envvars::load_table_with(server.pool(), Some(other)).await.unwrap_err();
    assert!(err.contains("VITRAL_MASTER_KEY"), "{err}");
    let err = vitral::envvars::load_table_with(server.pool(), None).await.unwrap_err();
    assert!(err.contains("VITRAL_MASTER_KEY"), "{err}");
    // Writing with a different key is not allowed: the table would become unreadable at startup.
    let err = vitral::envvars::set_with(server.pool(), &other, "OTHER_KEY", "x").await.unwrap_err();
    assert!(err.contains("VITRAL_MASTER_KEY"), "{err}");
    vitral::envvars::load_table(server.pool()).await.unwrap();
    server.shutdown().await;
}
