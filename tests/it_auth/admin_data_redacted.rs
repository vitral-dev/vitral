//! Redacted view in the data browser: `_auth.users` and `_auth.sessions`.
//! Who can see it, masked cells, pagination, rejected filters and sorts, writes, reveal.
#![allow(clippy::await_holding_lock)]

use crate::support;

use serde_json::{Value, json};
use support::*;

const BULLETS: &str = "\u{2022}\u{2022}\u{2022}";

fn names(body: &Value) -> Vec<String> {
    body["tables"]
        .as_array()
        .unwrap()
        .iter()
        .map(|table| table["name"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn redacted_view() {
    let _env = env_lock().lock().await;
    let _guard = EnvGuard::take();
    // Read at startup. The writes below are refused with the switch on.
    set_var("VITRAL_DATA_BROWSER_WRITES", "1");
    let (_scene, server) = start_native().await;
    remove_var("VITRAL_DATA_BROWSER_WRITES");
    let base = http_base(&server);
    let pool = server.pool();
    let (key_id, auth_key) = admin_key(&server, "auth-console", "auth:admin").await;
    let (_, read_key) = admin_key(&server, "reader", "data:read").await;
    let vtk = vitral::apikeys::create(pool, "server").await.unwrap();
    let added = post(
        &format!("{base}/api/mutation"),
        &vtk.plaintext,
        r#"{"path":"notes:add","args":{"tenantId":"t1","title":"one"},"format":"json"}"#,
    )
    .await;
    assert_eq!(added.body["status"], "success", "{}", added.text);
    seed_password_user(&server, "usr_000", "ana@example.com").await;
    for n in 1..60 {
        sqlx::query("INSERT INTO auth_users (user_id) VALUES ($1)")
            .bind(format!("usr_{n:03}"))
            .execute(pool)
            .await
            .unwrap();
    }
    let (sid, _) = seed_session(&server, "usr_000", "refresh-redacted-0001").await;
    seed_session(&server, "usr_001", "refresh-redacted-0002").await;

    // Catalog per credential.
    let admin = get(&format!("{base}/admin/data/tables"), ADMIN).await;
    assert_eq!(admin.status, 200, "{}", admin.text);
    let admin_names = names(&admin.body);
    assert!(admin_names.contains(&"notes".to_string()));
    assert!(admin_names.ends_with(&["_auth.users".to_string(), "_auth.sessions".to_string()]));
    let auth = get(&format!("{base}/admin/data/tables"), &auth_key).await;
    assert_eq!(names(&auth.body), ["_auth.users", "_auth.sessions"]);
    let users_info = &auth.body["tables"][0];
    assert_eq!(users_info["access"], "redacted");
    assert_eq!(users_info["declared"], false);
    let read = get(&format!("{base}/admin/data/tables"), &read_key).await;
    assert!(!names(&read.body).iter().any(|name| name.starts_with("_auth")), "{}", read.text);

    // Page with the masked cell.
    let rows_url = format!("{base}/admin/data/tables/_auth.users/rows");
    let first = post(&rows_url, &auth_key, r#"{"limit":50}"#).await;
    assert_eq!(first.status, 200, "{}", first.text);
    assert_eq!(first.body["columns"][1], "email");
    let rows = first.body["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 50);
    assert_eq!(rows[0]["id"], "usr_000");
    assert_eq!(rows[0]["cells"][1], json!({"t": "masked", "kind": "email", "preview": format!("a{BULLETS}@e{BULLETS}.com")}));
    assert_eq!(rows[0]["cells"][3], "argon2id");
    assert_eq!(rows[0]["cells"][8], json!({"t": "num", "v": "1"}));
    assert_eq!(rows[1]["cells"][1], Value::Null);
    assert!(!first.text.contains("ana@example.com") && !first.text.contains("$argon2id$"));
    let cursor = first.body["nextCursor"].as_str().unwrap().to_string();
    let second = post(&rows_url, &auth_key, &json!({"limit": 50, "cursor": cursor}).to_string()).await;
    assert_eq!(second.status, 200, "{}", second.text);
    assert_eq!(second.body["rows"].as_array().unwrap().len(), 10);
    assert_eq!(second.body["rows"][0]["id"], "usr_050");
    assert_eq!(second.body["nextCursor"], Value::Null);
    let desc = post(&rows_url, &auth_key, r#"{"limit":50,"sort":{"column":"id","dir":"desc"}}"#).await;
    assert_eq!(desc.body["rows"][0]["id"], "usr_059");
    let mismatch = post(
        &rows_url,
        &auth_key,
        &json!({"limit": 50, "sort": {"column": "id", "dir": "desc"}, "cursor": cursor}).to_string(),
    )
    .await;
    assert_eq!(mismatch.status, 400);
    assert_eq!(mismatch.code(), "cursor_mismatch");
    let picked = post(&rows_url, &auth_key, r#"{"limit":50,"filters":[{"column":"id","op":"eq","value":"usr_000"}],"columns":["id","email"]}"#).await;
    assert_eq!(picked.body["columns"], json!(["id", "email"]));
    assert_eq!(picked.body["rows"].as_array().unwrap().len(), 1);
    for bad in [
        r#"{"limit":50,"filters":[{"column":"id","op":"neq","value":"usr_000"}]}"#,
        r#"{"limit":50,"filters":[{"column":"email","op":"eq","value":"ana@example.com"}]}"#,
        r#"{"limit":50,"sort":{"column":"email","dir":"asc"}}"#,
        r#"{"limit":50,"tenantId":"t1"}"#,
        r#"{"limit":7}"#,
    ] {
        let reply = post(&rows_url, &auth_key, bad).await;
        assert_eq!(reply.status, 400, "{bad}: {}", reply.text);
        assert_eq!(reply.code(), "invalid_request", "{bad}");
    }

    // Sessions, filtered by user.
    let sessions = post(
        &format!("{base}/admin/data/tables/_auth.sessions/rows"),
        &auth_key,
        r#"{"limit":50,"filters":[{"column":"userId","op":"eq","value":"usr_000"}]}"#,
    )
    .await;
    assert_eq!(sessions.status, 200, "{}", sessions.text);
    let list = sessions.body["rows"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["id"], sid.as_str());
    assert_eq!(list[0]["cells"][6], "active");
    assert!(!sessions.text.contains("refresh-redacted"));

    // Single row and count.
    let row = get(&format!("{base}/admin/data/tables/_auth.users/rows/usr_000"), &auth_key).await;
    assert_eq!(row.status, 200, "{}", row.text);
    assert_eq!(row.body["values"]["email"], format!("a{BULLETS}@e{BULLETS}.com"));
    assert_eq!(row.body["version"], 0);
    assert!(!row.text.contains("ana@example.com"));
    assert_eq!(get(&format!("{base}/admin/data/tables/_auth.users/rows/nobody"), &auth_key).await.code(), "row_not_found");
    let counted = post(&format!("{base}/admin/data/tables/_auth.users/count"), &auth_key, r#"{"mode":"exact"}"#).await;
    assert_eq!(counted.body, json!({"value": 60, "exact": true, "capped": false}));
    let counted = post(&format!("{base}/admin/data/tables/_auth.sessions/count"), ADMIN, r#"{"mode":"estimate"}"#).await;
    assert_eq!(counted.body["value"], 2);

    // Writes: 403 `protected_table`, even with the admin token.
    for token in [ADMIN, auth_key.as_str()] {
        let write = post(
            &format!("{base}/admin/data/tables/_auth.users/writes"),
            token,
            r#"{"ops":[{"op":"delete","id":"usr_000"}]}"#,
        )
        .await;
        assert_eq!(write.status, 403, "{}", write.text);
        let expected = if token == ADMIN { "protected_table" } else { "read_only_key" };
        assert_eq!(write.code(), expected);
    }

    // Reveal: audit first, and only `email` from `_auth.users`.
    let reveal_url = format!("{base}/admin/data/tables/_auth.users/reveal");
    let revealed = post(&reveal_url, &auth_key, r#"{"id":"usr_000","column":"email"}"#).await;
    assert_eq!(revealed.status, 200, "{}", revealed.text);
    assert_eq!(revealed.body, json!({"cell": "ana@example.com"}));
    let meta: sqlx::types::Json<Value> = sqlx::query_scalar(
        "SELECT meta FROM auth_audit WHERE event = 'admin_action' AND user_id = 'usr_000' ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(meta.0, json!({"actor": "vak", "key_id": key_id, "action": "reveal_email", "count": 1, "via": "data_browser"}));
    let empty = post(&reveal_url, &auth_key, r#"{"id":"usr_001","column":"email"}"#).await;
    assert_eq!(empty.body, json!({"cell": null}));
    assert_eq!(post(&reveal_url, &auth_key, r#"{"id":"nobody","column":"email"}"#).await.code(), "row_not_found");
    for bad in [
        r#"{"id":"usr_000","column":"passwordKind"}"#,
        r#"{"id":"usr_000"}"#,
        r#"{"id":"usr_000","column":"email","x":1}"#,
        "no-json",
    ] {
        let reply = post(&reveal_url, &auth_key, bad).await;
        assert_eq!(reply.status, 400, "{bad}: {}", reply.text);
    }
    let session_reveal = post(
        &format!("{base}/admin/data/tables/_auth.sessions/reveal"),
        &auth_key,
        &json!({"id": sid, "column": "email"}).to_string(),
    )
    .await;
    assert_eq!(session_reveal.status, 400);
    let doc_reveal = post(&format!("{base}/admin/data/tables/notes/reveal"), ADMIN, r#"{"id":"x","column":"title"}"#).await;
    assert_eq!(doc_reveal.status, 400);

    // Scope crossover: a `data:*` key cannot see `_auth`; `auth:admin` cannot see documents.
    for (url, body) in [
        (format!("{base}/admin/data/tables/_auth.users/rows"), Some("{}")),
        (format!("{base}/admin/data/tables/_auth.users/count"), Some(r#"{"mode":"exact"}"#)),
        (format!("{base}/admin/data/tables/_auth.users/reveal"), Some(r#"{"id":"usr_000","column":"email"}"#)),
        (format!("{base}/admin/data/tables/_auth.users/rows/usr_000"), None),
        (format!("{base}/admin/data/tables/_auth.passwords/rows"), Some("{}")),
    ] {
        let reply = match body {
            Some(body) => post(&url, &read_key, body).await,
            None => get(&url, &read_key).await,
        };
        assert_eq!(reply.status, 404, "{url}: {}", reply.text);
        assert_eq!(reply.code(), "unknown_table");
        assert!(!reply.text.contains("ana@example.com"));
    }
    let hidden = post(&format!("{base}/admin/data/tables/_auth.passwords/rows"), &auth_key, "{}").await;
    assert_eq!(hidden.code(), "unknown_table");
    let docs = post(&format!("{base}/admin/data/tables/notes/rows"), &auth_key, "{}").await;
    assert_eq!(docs.status, 404);
    assert_eq!(docs.code(), "unknown_table");
    server.shutdown().await;

    // Without native auth configured the view does not exist, not even for the admin token.
    let (_scene, off) = start(None).await;
    let base = http_base(&off);
    let (_, off_key) = admin_key(&off, "auth-console", "auth:admin").await;
    let catalog = get(&format!("{base}/admin/data/tables"), ADMIN).await;
    assert!(!names(&catalog.body).iter().any(|name| name.starts_with("_auth")));
    let auth_only = get(&format!("{base}/admin/data/tables"), &off_key).await;
    assert_eq!(auth_only.body["tables"], json!([]));
    let rows = post(&format!("{base}/admin/data/tables/_auth.users/rows"), ADMIN, "{}").await;
    assert_eq!(rows.code(), "unknown_table");
    off.shutdown().await;
}
