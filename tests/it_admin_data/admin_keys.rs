//! `vak_` keys (`admin_keys`): CLI (`adminkeys::{create,list,revoke}`), `/admin/admin-keys`
//! and the `/admin/data/*` extractor. A `vak_` key does not open the rest of `/admin` or the HTTP API.
//! A `vtk_` key does not open `/admin/data`.
use std::time::Duration;

use axum::http::{HeaderMap, header};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use vitral::adminkeys::{self, Scope};
use vitral::auth_config::AuthAdminConfig;
use vitral::databrowse::{self, CallerFail, DataCallerKind};
use vitral::harness::TestServer;
use vitral::sqlread::{self, quote_ident};
use crate::support::{ADMIN, init, lock};

fn dir() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sqlread")
}

fn http_base(server: &TestServer) -> String {
    server
        .url
        .replacen("ws://", "http://", 1)
        .trim_end_matches('/')
        .to_string()
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .unwrap()
}

fn sha256_hex(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn auth_headers(token: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        format!("Bearer {token}").parse().unwrap(),
    );
    headers
}

async fn json_of(res: reqwest::Response) -> (u16, Value) {
    let status = res.status().as_u16();
    let text = res.text().await.unwrap();
    let value = serde_json::from_str(&text).unwrap_or(Value::String(text));
    (status, value)
}

async fn call(
    http: &reqwest::Client,
    method: &str,
    url: &str,
    token: &str,
    body: Option<&str>,
) -> (u16, Value) {
    let mut req = http
        .request(method.parse().unwrap(), url)
        .bearer_auth(token);
    if let Some(body) = body {
        req = req
            .header("content-type", "application/json")
            .body(body.to_string());
    }
    json_of(req.send().await.unwrap()).await
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn create_list_revoke_secret_shown_once_and_name_validated() {
    let _guard = lock().lock().await;
    init();
    let server = TestServer::start(&dir(), false).await.unwrap();
    let base = http_base(&server);
    let http = client();
    let pool = server.pool();

    let (status, bad) = call(
        &http,
        "GET",
        &format!("{base}/admin/admin-keys"),
        "not-the-token",
        None,
    )
    .await;
    assert_eq!(status, 401, "{bad}");

    let (status, created) = call(
        &http,
        "POST",
        &format!("{base}/admin/admin-keys"),
        ADMIN,
        Some(r#"{"name":"browser-read","scope":"data:read"}"#),
    )
    .await;
    assert_eq!(status, 201, "{created}");
    let key = created["key"].as_str().unwrap().to_string();
    assert!(key.starts_with("vak_") && key.len() == 4 + 64, "{created}");
    assert_eq!(created["prefix"].as_str().unwrap(), &key[..12]);
    assert_eq!(created["scopes"], json!(["data:read"]));
    assert_eq!(created["name"], "browser-read");
    let id = created["id"].as_str().unwrap().to_string();

    let row: (String, String, Vec<String>) =
        sqlx::query_as("SELECT key_hash, prefix, scopes::text[] FROM admin_keys WHERE id = $1")
            .bind(&id)
            .fetch_one(pool)
            .await
            .unwrap();
    let (hash, prefix, scopes) = row;
    assert_eq!(hash, sha256_hex(&key));
    assert_ne!(hash, key);
    assert!(!hash.contains(&key));
    assert_eq!(prefix, key[..12]);
    assert_eq!(scopes, vec!["data:read".to_string()]);
    let stored = format!("{hash}{prefix}");
    assert!(!stored.contains(&key), "the plaintext is not in the row");
    let in_api: i64 = sqlx::query_scalar("SELECT count(*) FROM api_keys WHERE key_hash = $1")
        .bind(&hash)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(in_api, 0, "a vak_ key is not an api_keys row");

    let (status, listed) = call(
        &http,
        "GET",
        &format!("{base}/admin/admin-keys"),
        ADMIN,
        None,
    )
    .await;
    assert_eq!(status, 200, "{listed}");
    let text = listed.to_string();
    assert!(!text.contains(&key), "the list does not carry the secret: {text}");
    assert!(!text.contains(&hash), "the list does not carry the hash: {text}");
    let item = listed["adminKeys"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id)
        .unwrap();
    assert_eq!(item["name"], "browser-read");
    assert_eq!(item["scopes"], json!(["data:read"]));
    assert_eq!(item["revokedAt"], Value::Null);
    assert!(
        item.get("key").is_none() && item.get("key_hash").is_none(),
        "{item}"
    );

    let caller = databrowse::resolve_caller(&server.engine, &auth_headers(&key))
        .await
        .unwrap();
    assert_eq!(caller.kind(), DataCallerKind::AdminKey);
    assert_eq!(caller.key_id(), Some(id.as_str()));
    assert_eq!(caller.key_name(), Some("browser-read"));
    assert_eq!(caller.scopes(), &[Scope::DataRead]);
    assert!(caller.allows_read());
    let mut with_actor = auth_headers(&key);
    with_actor.insert("x-vitral-actor", "mallory".parse().unwrap());
    let caller = databrowse::resolve_caller(&server.engine, &with_actor).await.unwrap();
    assert_eq!(caller.key_name(), Some("browser-read"));
    assert_eq!(caller.key_id(), Some(id.as_str()));
    let admin = databrowse::resolve_caller(&server.engine, &auth_headers(ADMIN))
        .await
        .unwrap();
    assert_eq!(admin.kind(), DataCallerKind::AdminToken);
    assert_eq!(admin.key_id(), None);
    assert_eq!(admin.key_name(), None);
    assert_eq!(admin.scopes(), &[Scope::DataRead, Scope::DataWrite, Scope::AuthAdmin]);

    // The function the CLI uses: another scope, the list does not hold the plaintext, revoke and reuse the name.
    let issued = adminkeys::create(pool, "browser-write", "data:write")
        .await
        .unwrap();
    assert!(issued.plaintext.starts_with("vak_") && issued.plaintext.len() == 68);
    assert!(!format!("{issued:?}").contains(&issued.plaintext));
    let rows = adminkeys::list(pool).await.unwrap();
    let dump = format!("{rows:?}");
    assert!(dump.contains("browser-write"));
    assert!(!dump.contains(&issued.plaintext));
    assert!(!dump.contains(&sha256_hex(&issued.plaintext)));
    let revoked = adminkeys::revoke(pool, "browser-write").await.unwrap();
    assert!(revoked.revoked_at.is_some());
    assert!(matches!(
        adminkeys::authenticate(pool, &issued.plaintext).await,
        Err(adminkeys::AuthError::Unauthorized)
    ));
    let again = adminkeys::create(pool, "browser-write", "data:write")
        .await
        .unwrap();
    assert_ne!(again.id, revoked.id);
    assert!(matches!(
        adminkeys::authenticate(pool, &again.plaintext).await,
        Ok(row) if row.scopes == vec![Scope::DataWrite] && row.name == "browser-write"
    ));

    let (status, dup) = call(
        &http,
        "POST",
        &format!("{base}/admin/admin-keys"),
        ADMIN,
        Some(r#"{"name":"browser-read","scope":"data:read"}"#),
    )
    .await;
    assert_eq!(status, 409, "{dup}");
    assert_eq!(dup["error"], adminkeys::ERR_NAME_TAKEN);

    for body in [
        json!({"name": "has space", "scope": "data:read"}),
        json!({"name": "", "scope": "data:read"}),
        json!({"name": "a".repeat(65), "scope": "data:read"}),
        json!({"name": "café", "scope": "data:read"}),
        json!({"name": "a/b", "scope": "data:read"}),
        json!({"name": "ok", "scope": "read"}),
        json!({"name": "ok", "scope": "write"}),
        json!({"name": "ok", "scope": "data:admin"}),
        json!({"name": "ok", "scope": "DATA:READ"}),
        json!({"name": "ok", "scope": ""}),
        json!({"name": 7, "scope": "data:read"}),
        json!({"name": "ok", "scope": 1}),
        json!({"name": "ok"}),
        json!({}),
    ] {
        let (status, res) = call(
            &http,
            "POST",
            &format!("{base}/admin/admin-keys"),
            ADMIN,
            Some(&body.to_string()),
        )
        .await;
        assert_eq!(status, 400, "{body} → {res}");
    }
    assert_eq!(
        adminkeys::create(pool, "has space", "data:read")
            .await
            .unwrap_err(),
        adminkeys::ERR_INVALID_NAME
    );
    assert_eq!(
        adminkeys::create(pool, "ok", "data:admin")
            .await
            .unwrap_err(),
        adminkeys::ERR_INVALID_SCOPE
    );
    assert_eq!(
        adminkeys::create(pool, "", "data:write").await.unwrap_err(),
        adminkeys::ERR_INVALID_NAME
    );

    sqlx::query(
        "INSERT INTO admin_keys (id, name, scopes, prefix, key_hash) VALUES \
         ('id-one', 'other', ARRAY['data:read']::text[], 'vak_aaaaaaaa', $1), \
         ('id-two', 'id-one', ARRAY['data:write']::text[], 'vak_bbbbbbbb', $2)",
    )
    .bind("a".repeat(64))
    .bind("b".repeat(64))
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(
        adminkeys::revoke(pool, "id-one").await.unwrap_err(),
        adminkeys::ERR_AMBIGUOUS
    );
    let (status, ambiguous) = call(
        &http,
        "DELETE",
        &format!("{base}/admin/admin-keys/id-one"),
        ADMIN,
        None,
    )
    .await;
    assert_eq!(status, 409, "{ambiguous}");
    assert_eq!(ambiguous["error"], adminkeys::ERR_AMBIGUOUS);

    let (status, revoked) = call(
        &http,
        "DELETE",
        &format!("{base}/admin/admin-keys/browser-read"),
        ADMIN,
        None,
    )
    .await;
    assert_eq!(status, 200, "{revoked}");
    assert_eq!(revoked["id"], id.as_str());
    let revoked_at = revoked["revokedAt"].as_str().unwrap().to_string();
    assert!(!revoked.to_string().contains(&key));
    assert!(matches!(
        databrowse::resolve_caller(&server.engine, &auth_headers(&key)).await,
        Err(CallerFail::Unauthorized)
    ));
    let (status, missing) = call(
        &http,
        "DELETE",
        &format!("{base}/admin/admin-keys/browser-read"),
        ADMIN,
        None,
    )
    .await;
    assert_eq!(status, 404, "{missing}");
    let (status, by_id) = call(
        &http,
        "DELETE",
        &format!("{base}/admin/admin-keys/{id}"),
        ADMIN,
        None,
    )
    .await;
    assert_eq!(status, 200, "{by_id}");
    assert_eq!(by_id["revokedAt"], revoked_at.as_str());

    server.shutdown().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn vak_reads_but_cannot_administer_vtk_cannot_read_and_revoke_is_immediate() {
    let _guard = lock().lock().await;
    init();
    let server = TestServer::start(&dir(), false).await.unwrap();
    let base = http_base(&server);
    let http = client();
    let pool = server.pool();

    let read = adminkeys::create(pool, "reader", "data:read")
        .await
        .unwrap();
    let write = adminkeys::create(pool, "editor", "data:write")
        .await
        .unwrap();
    let vtk = vitral::apikeys::create(pool, "server").await.unwrap();
    let vtk_hash: String = sqlx::query_scalar("SELECT key_hash FROM api_keys WHERE id = $1")
        .bind(&vtk.id)
        .fetch_one(pool)
        .await
        .unwrap();
    let in_admin: i64 = sqlx::query_scalar("SELECT count(*) FROM admin_keys WHERE key_hash = $1")
        .bind(&vtk_hash)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(in_admin, 0, "a vtk_ key is not an admin_keys row");

    let added = http
        .post(format!("{base}/api/mutation"))
        .bearer_auth(&vtk.plaintext)
        .body(
            json!({
                "path": "addDeal",
                "args": {
                    "tenantId": "t1",
                    "doc": {
                        "title": "One",
                        "amount": 10,
                        "won": false,
                        "stage": "open",
                        "meta": { "source": "test" }
                    }
                },
                "format": "json"
            })
            .to_string(),
        )
        .send()
        .await
        .unwrap();
    let (status, added) = json_of(added).await;
    assert_eq!(status, 200, "{added}");
    assert_eq!(added["status"], "success", "{added}");
    let deal_id = added["value"]["id"].as_str().unwrap().to_string();

    for token in [&read.plaintext, &write.plaintext] {
        let (status, tables) = call(
            &http,
            "GET",
            &format!("{base}/admin/data/tables"),
            token,
            None,
        )
        .await;
        assert_eq!(status, 200, "{tables}");
        let names = tables["tables"].as_array().unwrap();
        assert!(names.iter().any(|row| row["name"] == "deals"), "{tables}");

        let (status, page) = call(
            &http,
            "POST",
            &format!("{base}/admin/data/tables/deals/rows"),
            token,
            Some("{}"),
        )
        .await;
        assert_eq!(status, 200, "{page}");
        assert!(
            page["rows"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["id"] == deal_id),
            "{page}"
        );

        let (status, row) = call(
            &http,
            "GET",
            &format!("{base}/admin/data/tables/deals/rows/{deal_id}"),
            token,
            None,
        )
        .await;
        assert_eq!(status, 200, "{row}");
        assert_eq!(row["id"], deal_id.as_str());

        let (status, count) = call(
            &http,
            "POST",
            &format!("{base}/admin/data/tables/deals/count"),
            token,
            Some(r#"{"mode":"estimate"}"#),
        )
        .await;
        assert_eq!(status, 200, "{count}");
        assert!(count.get("value").is_some(), "{count}");
    }

    let browser = http
        .get(format!("{base}/admin/data/tables"))
        .bearer_auth(&read.plaintext)
        .header("origin", "https://example.test")
        .send()
        .await
        .unwrap();
    let (status, body) = json_of(browser).await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"], "forbidden");
    let browser_bad = http
        .get(format!("{base}/admin/data/tables"))
        .header("origin", "https://example.test")
        .bearer_auth("vak_not-a-key")
        .send()
        .await
        .unwrap();
    let (status, body) = json_of(browser_bad).await;
    assert_eq!(status, 401, "{body}");
    assert_eq!(body["error"]["code"], "unauthorized");

    let admin_urls = [
        format!("{base}/admin/env"),
        format!("{base}/admin/keys"),
        format!("{base}/admin/admin-keys"),
        format!("{base}/admin/sql-readers"),
        format!("{base}/admin/logs"),
        format!("{base}/admin/export"),
    ];
    for token in [&read.plaintext, &write.plaintext] {
        for url in &admin_urls {
            let (status, body) = call(&http, "GET", url, token, None).await;
            assert_eq!(status, 401, "{url} {body}");
        }
        let (status, body) = call(
            &http,
            "POST",
            &format!("{base}/admin/admin-keys"),
            token,
            Some(r#"{"name":"intruder","scope":"data:read"}"#),
        )
        .await;
        assert_eq!(status, 401, "{body}");
        let (status, body) = call(
            &http,
            "DELETE",
            &format!("{base}/admin/admin-keys/reader"),
            token,
            None,
        )
        .await;
        assert_eq!(status, 401, "{body}");
        let (status, body) = call(
            &http,
            "POST",
            &format!("{base}/api/query"),
            token,
            Some(r#"{"path":"countDeals","args":{"tenantId":"t1"},"format":"json"}"#),
        )
        .await;
        assert_eq!(status, 401, "{body}");
        let (status, body) = call(
            &http,
            "POST",
            &format!("{base}/api/mutation"),
            token,
            Some(r#"{"path":"addDeal","args":{"tenantId":"t1","doc":{}},"format":"json"}"#),
        )
        .await;
        assert_eq!(status, 401, "{body}");
    }
    let intruder: i64 = sqlx::query_scalar("SELECT count(*) FROM admin_keys WHERE name = 'intruder'")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(intruder, 0);

    for url in [
        format!("{base}/admin/data/tables"),
        format!("{base}/admin/data/tables/deals/rows/{deal_id}"),
    ] {
        let (status, body) = call(&http, "GET", &url, &vtk.plaintext, None).await;
        assert_eq!(status, 401, "{url} {body}");
        assert_eq!(body["error"]["code"], "unauthorized");
    }
    for (url, body_text) in [
        (format!("{base}/admin/data/tables/deals/rows"), "{}"),
        (
            format!("{base}/admin/data/tables/deals/count"),
            r#"{"mode":"exact"}"#,
        ),
    ] {
        let (status, body) = call(&http, "POST", &url, &vtk.plaintext, Some(body_text)).await;
        assert_eq!(status, 401, "{url} {body}");
        assert_eq!(body["error"]["code"], "unauthorized");
    }

    let database: String = sqlx::query_scalar("SELECT current_database()::text")
        .fetch_one(pool)
        .await
        .unwrap();
    let role = sqlread::browser_role_name(&database).unwrap();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query(&format!("SET LOCAL ROLE {}", quote_ident(&role)))
        .execute(&mut *tx)
        .await
        .unwrap();
    let err = sqlx::query("SELECT count(*) FROM admin_keys")
        .execute(&mut *tx)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("permission denied"), "{err}");
    tx.rollback().await.unwrap();

    adminkeys::revoke(pool, &read.id).await.unwrap();
    let (status, body) = call(
        &http,
        "GET",
        &format!("{base}/admin/data/tables"),
        &read.plaintext,
        None,
    )
    .await;
    assert_eq!(status, 401, "{body}");
    assert_eq!(body["error"]["code"], "unauthorized");
    let (status, tables) = call(
        &http,
        "GET",
        &format!("{base}/admin/data/tables"),
        &write.plaintext,
        None,
    )
    .await;
    assert_eq!(status, 200, "{tables}");
    let (status, tables) = call(
        &http,
        "GET",
        &format!("{base}/admin/data/tables"),
        ADMIN,
        None,
    )
    .await;
    assert_eq!(status, 200, "{tables}");

    server.shutdown().await;
}

/// `auth:admin` is created by the CLI and by the route, the old check is widened at startup,
/// and the key neither reads documents nor writes.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn auth_admin_is_minted_and_opens_neither_documents_nor_writes() {
    let _guard = lock().lock().await;
    // Explicit settings: neither the token nor the writes switch comes from the environment.
    let config = AuthAdminConfig {
        admin_token: Some(ADMIN.into()),
        data_browser_writes: true,
        ..Default::default()
    };
    let server = TestServer::start_with_config(&dir(), false, config).await.unwrap();
    let base = http_base(&server);
    let http = client();
    let pool = server.pool();

    // A deployment with the old check (only the two data scopes).
    sqlx::query("ALTER TABLE admin_keys DROP CONSTRAINT admin_keys_scopes_ok")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "ALTER TABLE admin_keys ADD CONSTRAINT admin_keys_scopes_ok \
         CHECK (cardinality(scopes) = 1 AND scopes[1] IN ('data:read', 'data:write'))",
    )
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(
        adminkeys::create(pool, "before", "auth:admin").await.unwrap_err(),
        "could not create the key",
        "the old check does not allow auth:admin"
    );
    // The new binary carries a different schema fingerprint: startup runs schema.sql again.
    sqlx::query("UPDATE schema_state SET hash = 'm9' WHERE name = 'schema'")
        .execute(pool)
        .await
        .unwrap();
    vitral::db::apply_schema(pool).await.unwrap();
    let def: String = sqlx::query_scalar(
        "SELECT pg_get_constraintdef(oid) FROM pg_constraint \
         WHERE conname = 'admin_keys_scopes_ok' AND conrelid = 'admin_keys'::regclass",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(def.contains("auth:admin"), "{def}");
    // Applying again (old fingerprint once more) changes nothing.
    sqlx::query("UPDATE schema_state SET hash = 'm9' WHERE name = 'schema'")
        .execute(pool)
        .await
        .unwrap();
    vitral::db::apply_schema(pool).await.unwrap();
    let again: String = sqlx::query_scalar(
        "SELECT pg_get_constraintdef(oid) FROM pg_constraint \
         WHERE conname = 'admin_keys_scopes_ok' AND conrelid = 'admin_keys'::regclass",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(again, def);

    // The CLI function.
    let cli = adminkeys::create(pool, "console-auth", "auth:admin").await.unwrap();
    assert_eq!(cli.scopes, vec!["auth:admin".to_string()]);
    assert!(matches!(
        adminkeys::authenticate(pool, &cli.plaintext).await,
        Ok(row) if row.scopes == vec![Scope::AuthAdmin]
    ));
    assert_eq!(
        adminkeys::create(pool, "upper", "AUTH:ADMIN").await.unwrap_err(),
        adminkeys::ERR_INVALID_SCOPE
    );
    // A row with two scopes fails the check.
    let two = sqlx::query(
        "INSERT INTO admin_keys (id, name, scopes, prefix, key_hash) \
         VALUES ('two', 'two', ARRAY['data:read','auth:admin']::text[], 'vak_cccccccc', $1)",
    )
    .bind("c".repeat(64))
    .execute(pool)
    .await;
    assert!(two.is_err());

    // The route, only with the admin token.
    let (status, created) = call(
        &http,
        "POST",
        &format!("{base}/admin/admin-keys"),
        ADMIN,
        Some(r#"{"name":"auth-http","scope":"auth:admin"}"#),
    )
    .await;
    assert_eq!(status, 201, "{created}");
    assert_eq!(created["scopes"], json!(["auth:admin"]));
    let key = created["key"].as_str().unwrap().to_string();
    let (status, body) = call(
        &http,
        "POST",
        &format!("{base}/admin/admin-keys"),
        &key,
        Some(r#"{"name":"auth-other","scope":"auth:admin"}"#),
    )
    .await;
    assert_eq!(status, 401, "a vak_ key cannot mint keys: {body}");

    let caller = databrowse::resolve_caller(&server.engine, &auth_headers(&key)).await.unwrap();
    assert!(!caller.allows_read() && !caller.allows_write() && caller.allows_auth_admin());

    // Documents: they do not exist for this key. Without native auth it does not see the redacted view either.
    let (status, tables) = call(&http, "GET", &format!("{base}/admin/data/tables"), &key, None).await;
    assert_eq!(status, 200, "{tables}");
    assert_eq!(tables["tables"], json!([]), "{tables}");
    let (status, body) = call(&http, "POST", &format!("{base}/admin/data/tables/deals/rows"), &key, Some("{}")).await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["error"]["code"], "unknown_table");
    let (status, body) = call(&http, "GET", &format!("{base}/admin/data/tables/deals/rows/x"), &key, None).await;
    assert_eq!(status, 404, "{body}");
    let (status, body) =
        call(&http, "POST", &format!("{base}/admin/data/tables/deals/count"), &key, Some(r#"{"mode":"exact"}"#)).await;
    assert_eq!(status, 404, "{body}");
    let (status, body) = call(&http, "GET", &format!("{base}/admin/data/audit"), &key, None).await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"], "forbidden");

    // Writes: with the switch on, `auth:admin` is a read-only key.
    let (status, body) = call(
        &http,
        "POST",
        &format!("{base}/admin/data/tables/deals/writes"),
        &key,
        Some(r#"{"ops":[{"op":"insert","document":{"tenantId":"t1","title":"x"}}]}"#),
    )
    .await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(body["error"]["code"], "read_only_key");

    // The rest of `/admin` stays closed to the key.
    for url in [format!("{base}/admin/env"), format!("{base}/admin/keys"), format!("{base}/admin/admin-keys")] {
        let (status, body) = call(&http, "GET", &url, &key, None).await;
        assert_eq!(status, 401, "{url} {body}");
    }
    let (status, body) = call(
        &http,
        "POST",
        &format!("{base}/api/query"),
        &key,
        Some(r#"{"path":"countDeals","args":{"tenantId":"t1"},"format":"json"}"#),
    )
    .await;
    assert_eq!(status, 401, "{body}");

    server.shutdown().await;
}
