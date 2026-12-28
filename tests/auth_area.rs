//! The `_auth` area: the scene does not declare it, `ctx.db` does not touch it, the Data Browser
//! does not list it, the SQL reader has no permission, and `vitral export` does not include the
//! engine tables. If `documents` has rows with a reserved name, the export fails and names them.
//! `pg_dump` does include them (the tables belong to the schema). See `docs/operations/auth-area.md`.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use serde_json::{Value, json};
use sqlx::postgres::PgConnectOptions;
use sqlx::{Connection as _, PgConnection, PgPool};
use vitral::access::Mode;
use vitral::auth_area;
use vitral::harness::{TestServer, WsClient};
use vitral::jobs::JobTick;
use vitral::sqlread::{self, DOOR_COMMENT_PREFIX};

const ADMIN: &str = "admin-test-token-0123456789";

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/auth_area")
}

struct SceneDir(PathBuf);

impl SceneDir {
    fn new(label: &str, source: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "vitral-auth-m1-{label}-{}-{}",
            std::process::id(),
            ulid::Ulid::new()
        ));
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("app.ts"), source).unwrap();
        Self(path)
    }
}

impl Drop for SceneDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn expect_reserved(source: &str, name: &str, mode: Mode) {
    let scene = SceneDir::new(name, source);
    let err = match TestServer::start_with(&scene.0, false, mode).await {
        Err(err) => err,
        Ok(server) => {
            server.shutdown().await;
            panic!("{mode:?} {name} loaded");
        }
    };
    let msg = auth_area::reserved_message(name);
    assert!(err.contains(&msg), "{mode:?} {name}: {err}");
}

#[tokio::test]
async fn scene_with_reserved_name_does_not_load() {
    for name in ["_auth_sessions", "auth_sessions"] {
        let source = format!("defineTable(\"{name}\", {{}});\n");
        expect_reserved(&source, name, Mode::Warn).await;
        expect_reserved(&source, name, Mode::Enforce).await;
    }
    expect_reserved(
        "index(\"auth_sessions\", \"by_user\", [\"userId\"]);\n",
        "auth_sessions",
        Mode::Enforce,
    )
    .await;
    expect_reserved("searchIndex(\"_auth_search\", \"text\");\n", "_auth_search", Mode::Enforce).await;
    expect_reserved(
        "vectorIndex(\"auth_sessions\", \"embedding\", 3);\n",
        "auth_sessions",
        Mode::Enforce,
    )
    .await;
    expect_reserved(
        "migration(\"m1\", { table: \"_auth_sessions\", batch: 10, handler: async () => null });\n",
        "_auth_sessions",
        Mode::Enforce,
    )
    .await;
    expect_reserved(
        "defineTable(\"auth_accounts\", {});\n",
        "auth_accounts",
        Mode::Enforce,
    )
    .await;
    expect_reserved("defineTable(\"auth_issuer\", {});\n", "auth_issuer", Mode::Enforce).await;
}

fn http_base(server: &TestServer) -> String {
    server.url.replacen("ws://", "http://", 1).trim_end_matches('/').to_string()
}

fn client() -> reqwest::Client {
    reqwest::Client::builder().timeout(Duration::from_secs(60)).build().unwrap()
}

async fn body_of(res: reqwest::Response) -> (u16, Value) {
    let status = res.status().as_u16();
    let text = res.text().await.unwrap();
    let value = serde_json::from_str(&text).unwrap_or(Value::String(text));
    (status, value)
}

fn code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or("")
}

fn assert_reserved_call(reply: &Value, name: &str) {
    assert_eq!(reply["type"], "error", "{name}: {reply}");
    let message = reply["message"].as_str().unwrap_or("");
    assert!(
        message.contains(&auth_area::reserved_message(name)),
        "{name}: {reply}"
    );
}

async fn connect_as(role: &str, password: &str) -> Result<PgConnection, String> {
    let url = std::env::var("DATABASE_URL").map_err(|err| err.to_string())?;
    let opts = PgConnectOptions::from_str(&url)
        .map_err(|err| err.to_string())?
        .username(role)
        .password(password);
    PgConnection::connect_with(&opts).await.map_err(|err| err.to_string())
}

async fn plant(pool: &PgPool) {
    sqlx::query(
        "INSERT INTO auth_sessions (id, user_id, expires_at) \
         VALUES ('sess-1', 'user-marker-m1', now() + interval '1 hour')",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO auth_refresh_tokens (token_hash, session_id, state) \
         VALUES ('hash-marker-m1', 'sess-1', 'issued')",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO auth_passwords (user_id, phc) VALUES ('user-marker-m1', '$argon2id$marker-m1')",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO auth_verified_emails (email, user_id) \
         VALUES ('marker-m1@example.test', 'user-marker-m1')",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO auth_challenges \
         (id, kind, email, email_code_hash, browser_secret_hash, expires_at) \
         VALUES ('ch-1', 'verify_email', 'marker-m1@example.test', 'code-hash-m1', \
                 'browser-hash-m1', now() + interval '1 hour')",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO auth_signing_keys \
         (kid, public_jwk, private_key_ciphertext, private_key_nonce) VALUES ($1, $2, $3, $4)",
    )
    .bind("kid-m1")
    .bind(sqlx::types::Json(json!({"kty": "EC"})))
    .bind([1u8, 2, 3].as_slice())
    .bind([4u8, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15].as_slice())
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO auth_rate_limits (scope, subject_kind, subject, count, window_start) \
         VALUES ('sign_in', 'ip', '127.0.0.1', 1, now())",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO auth_audit (event, user_id) VALUES ('sign_in_failure', 'user-marker-m1')")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) VALUES \
         ('auth_sessions', 'shadow-1', 't1', \
          '{\"id\":\"shadow-1\",\"tenantId\":\"t1\",\"marker\":\"shadow-doc-marker-m1\"}', 1), \
         ('_auth_sessions', 'shadow-2', 't1', \
          '{\"id\":\"shadow-2\",\"tenantId\":\"t1\",\"marker\":\"shadow-prefix-marker-m1\"}', 1)",
    )
    .execute(pool)
    .await
    .unwrap();
}

fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
    let mut zip = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    for (name, body) in entries {
        zip.start_file(*name, opts).unwrap();
        zip.write_all(body).unwrap();
    }
    zip.finish().unwrap();
}

fn zip_text(path: &Path) -> String {
    let mut zip = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
    let mut all = String::new();
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).unwrap();
        let mut buf = String::new();
        entry.read_to_string(&mut buf).unwrap();
        all.push_str(&buf);
        all.push('\n');
    }
    all
}

async fn count_docs(pool: &PgPool, table: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*)::bigint FROM documents WHERE table_name = $1")
        .bind(table)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn ctx_db_browser_sql_and_export_do_not_see_area() {
    unsafe {
        std::env::set_var("VITRAL_ADMIN_TOKEN", ADMIN);
        std::env::set_var("VITRAL_DATA_BROWSER_WRITES", "1");
    }
    let server = TestServer::start(&dir(), false).await.unwrap();
    let pool = server.pool();
    plant(pool).await;

    let c = WsClient::connect(&server.url).await.unwrap();
    let missing = c
        .subscribe("g0", "getReserved", json!({"table": "notes", "id": "not-here"}))
        .await
        .unwrap();
    assert_eq!(missing["type"], "result", "{missing}");
    assert!(missing["result"].is_null(), "{missing}");

    for (id, func, name) in [
        ("g1", "getReserved", "auth_sessions"),
        ("g2", "getReserved", "_auth_sessions"),
        ("l1", "listReserved", "auth_sessions"),
        ("s1", "searchReserved", "auth_passwords"),
        ("i1", "indexReserved", "auth_sessions"),
        ("v1", "vectorReserved", "_auth_sessions"),
    ] {
        let args = if func == "getReserved" {
            json!({"table": name, "id": "sess-1"})
        } else {
            json!({"table": name})
        };
        let reply = c.subscribe(id, func, args).await.unwrap();
        assert_reserved_call(&reply, name);
    }
    for (id, func, name) in [
        ("m1", "insertReserved", "auth_sessions"),
        ("m2", "patchReserved", "auth_sessions"),
        ("m3", "deleteReserved", "_auth_sessions"),
    ] {
        let args = if func == "insertReserved" {
            json!({"table": name})
        } else {
            json!({"table": name, "id": "sess-1"})
        };
        let reply = c.mutate(id, func, args).await.unwrap();
        assert_reserved_call(&reply, name);
    }
    assert_eq!(count_docs(pool, "auth_sessions").await, 1);
    assert_eq!(count_docs(pool, "_auth_sessions").await, 1);
    let engine_rows: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM auth_sessions WHERE id = 'sess-1'")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(engine_rows, 1);

    let added = c.mutate("n1", "addNote", json!({"text": "hello-note-m1"})).await.unwrap();
    assert_eq!(added["type"], "mutation_ok", "{added}");
    let note_id = added["result"]["id"].as_str().unwrap().to_string();

    let scheduled = c.mutate("job", "scheduleTouch", json!({})).await.unwrap();
    assert_eq!(scheduled["type"], "mutation_ok", "{scheduled}");
    assert_eq!(server.tick_job().await.unwrap(), JobTick::Failed);
    let last_error: String = sqlx::query_scalar("SELECT last_error FROM jobs WHERE name = 'touchAuth'")
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(
        last_error.contains(&auth_area::reserved_message("auth_sessions")),
        "{last_error}"
    );
    assert_eq!(count_docs(pool, "auth_sessions").await, 1);

    let base = http_base(&server);
    let http = client();
    let (status, catalog) = body_of(
        http.get(format!("{base}/admin/data/tables")).bearer_auth(ADMIN).send().await.unwrap(),
    )
    .await;
    assert_eq!(status, 200, "{catalog}");
    let names: Vec<&str> = catalog["tables"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|table| table["name"].as_str())
        .collect();
    assert!(names.contains(&"notes"), "{names:?}");
    assert!(
        names.iter().all(|name| !auth_area::is_reserved_document_table(name)),
        "{names:?}"
    );
    for table in ["auth_sessions", "_auth_sessions"] {
        let (status, row) = body_of(
            http.get(format!("{base}/admin/data/tables/{table}/rows/sess-1"))
                .bearer_auth(ADMIN)
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, 404, "{table} {row}");
        assert_eq!(code(&row), "unknown_table");
        let (status, wrote) = body_of(
            http.post(format!("{base}/admin/data/tables/{table}/writes"))
                .bearer_auth(ADMIN)
                .body(json!({ "ops": [{ "op": "delete", "id": "sess-1" }] }).to_string())
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(status, 403, "{table} {wrote}");
        assert_eq!(code(&wrote), "protected_table");
    }
    let (status, page) = body_of(
        http.post(format!("{base}/admin/data/tables/_documents/rows"))
            .bearer_auth(ADMIN)
            .body(
                json!({
                    "limit": 50,
                    "columns": ["table", "id"],
                    "sort": {"column": "id", "dir": "asc"}
                })
                .to_string(),
            )
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200, "{page}");
    let page_text = page.to_string();
    assert!(page_text.contains(&note_id), "{page}");
    assert!(!page_text.contains("shadow-1"), "{page}");
    assert!(!page_text.contains("shadow-2"), "{page}");

    let read_key = vitral::adminkeys::create(pool, "reader-m1", "data:read").await.unwrap();
    let (status, vak_catalog) = body_of(
        http.get(format!("{base}/admin/data/tables"))
            .bearer_auth(&read_key.plaintext)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 200, "{vak_catalog}");
    let vak_names = vak_catalog["tables"].to_string();
    assert!(!vak_names.contains("auth_sessions"), "{vak_catalog}");
    let (status, vak_row) = body_of(
        http.get(format!("{base}/admin/data/tables/auth_sessions/rows/sess-1"))
            .bearer_auth(&read_key.plaintext)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 404, "{vak_row}");
    assert_eq!(code(&vak_row), "unknown_table");
    let write_key = vitral::adminkeys::create(pool, "writer-m1", "data:write").await.unwrap();
    let (status, vak_write) = body_of(
        http.post(format!("{base}/admin/data/tables/_auth_sessions/writes"))
            .bearer_auth(&write_key.plaintext)
            .body(json!({ "ops": [{ "op": "insert", "document": {"tenantId": "t1", "text": "x"} }] }).to_string())
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, 403, "{vak_write}");
    assert_eq!(code(&vak_write), "protected_table");
    vitral::adminkeys::revoke(pool, &read_key.id).await.unwrap();
    vitral::adminkeys::revoke(pool, &write_key.id).await.unwrap();

    let registry = server.engine.registry_snapshot();
    let reader_name = format!("r{}", ulid::Ulid::new().to_string().to_ascii_lowercase());
    let issued = sqlread::create_reader(pool, &registry, &reader_name, None, &[], 1).await.unwrap();
    let comment: Option<String> = sqlx::query_scalar(
        "SELECT shobj_description(oid, 'pg_authid') FROM pg_roles WHERE rolname = $1",
    )
    .bind(&issued.role)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(comment.unwrap().starts_with(DOOR_COMMENT_PREFIX), "{}", issued.role);
    let read_schema = sqlread::read_schema(server.schema());
    let auth_views: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM pg_class c \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = $1 AND c.relkind = 'v' AND starts_with(c.relname, 'auth_')",
    )
    .bind(&read_schema)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(auth_views, 0);
    let notes: i64 = {
        let mut conn = connect_as(&issued.role, &issued.password).await.unwrap();
        let notes: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM notes")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        let schema = server.schema();
        for table in auth_area::TABLES {
            let sql = format!(
                "SELECT count(*) FROM {}.{}",
                sqlread::quote_ident(schema),
                sqlread::quote_ident(table)
            );
            let err = sqlx::query(&sql).execute(&mut conn).await.unwrap_err().to_string();
            assert!(err.contains("permission denied"), "{sql}: {err}");
            let allowed: bool = sqlx::query_scalar(
                "SELECT has_table_privilege($1, format('%I.%I', current_schema(), $2), 'SELECT')",
            )
            .bind(&issued.role)
            .bind(table)
            .fetch_one(pool)
            .await
            .unwrap();
            assert!(!allowed, "{} {table}", issued.role);
        }
        notes
    };
    assert!(notes >= 1, "{notes}");
    let browser = sqlread::ensure_browser(pool, &registry).await.unwrap();
    for table in auth_area::TABLES {
        let allowed: bool = sqlx::query_scalar(
            "SELECT has_table_privilege($1, format('%I.%I', current_schema(), $2), 'SELECT')",
        )
        .bind(&browser.role)
        .bind(table)
        .fetch_one(pool)
        .await
        .unwrap();
        assert!(!allowed, "{} {table}", browser.role);
    }
    sqlread::revoke_reader(pool, &issued.role).await.unwrap();

    let stranded = auth_area::stranded_document_tables(pool).await.unwrap();
    assert_eq!(stranded, vec!["_auth_sessions".to_string(), "auth_sessions".to_string()]);
    auth_area::warn_stranded_documents(pool).await.unwrap();
    let export_path = std::env::temp_dir().join(format!("vitral-auth-m1-{}.zip", server.schema()));
    let blocked = vitral::transfer::export(&server.engine, &export_path, None).await.unwrap_err();
    assert!(auth_area::is_export_blocked(&blocked), "{blocked}");
    assert!(blocked.contains("auth_sessions") && blocked.contains("_auth_sessions"), "{blocked}");
    assert!(blocked.contains("previous binary"), "{blocked}");
    assert!(blocked.contains("tables/<name>.jsonl"), "{blocked}");
    assert!(!export_path.exists(), "the zip should not have been written");
    let (status, body) = body_of(
        http.get(format!("{base}/admin/export")).bearer_auth(ADMIN).send().await.unwrap(),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    let http_err = body["error"].as_str().unwrap_or("");
    assert!(auth_area::is_export_blocked(http_err), "{body}");
    assert!(http_err.contains("_auth_sessions") && http_err.contains("auth_sessions"), "{body}");
    // Another tenant does not drag along t1's reserved rows.
    let other = std::env::temp_dir().join(format!("vitral-auth-m1-other-{}.zip", server.schema()));
    let other_summary = vitral::transfer::export(&server.engine, &other, Some("other")).await.unwrap();
    assert!(other_summary.tables.is_empty(), "{other_summary:?}");
    let _ = std::fs::remove_file(&other);
    sqlx::query("DELETE FROM documents WHERE table_name IN ('auth_sessions', '_auth_sessions')")
        .execute(pool)
        .await
        .unwrap();
    assert!(auth_area::stranded_document_tables(pool).await.unwrap().is_empty());
    let summary = vitral::transfer::export(&server.engine, &export_path, None).await.unwrap();
    assert!(summary.tables.iter().any(|(name, n)| name == "notes" && *n >= 1), "{summary:?}");
    assert!(
        summary.tables.iter().all(|(name, _)| !auth_area::is_reserved_document_table(name)),
        "{summary:?}"
    );
    let dumped = zip_text(&export_path);
    assert!(dumped.contains("hello-note-m1"), "{dumped}");
    for marker in [
        "user-marker-m1",
        "hash-marker-m1",
        "$argon2id$marker-m1",
        "code-hash-m1",
        "browser-hash-m1",
        "shadow-doc-marker-m1",
        "shadow-prefix-marker-m1",
    ] {
        assert!(!dumped.contains(marker), "{marker} leaked into the export");
    }
    let _ = std::fs::remove_file(&export_path);

    let bad = std::env::temp_dir().join(format!("vitral-auth-m1-import-{}.zip", server.schema()));
    write_zip(
        &bad,
        &[(
            "tables/auth_sessions.jsonl",
            br#"{"id":"imp-1","tenantId":"t1","marker":"import-marker-m1"}"#,
        )],
    );
    let err = vitral::transfer::import(
        &server.engine,
        &bad,
        None,
        vitral::transfer::ImportMode::Append,
        None,
    )
    .await
    .unwrap_err();
    assert!(err.contains(&auth_area::reserved_message("auth_sessions")), "{err}");
    assert!(err.contains("whole zip is rejected"), "{err}");
    let imported: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM documents WHERE id = 'imp-1'")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(imported, 0);
    let _ = std::fs::remove_file(&bad);

    let mixed = std::env::temp_dir().join(format!("vitral-auth-m1-mixed-{}.zip", server.schema()));
    write_zip(
        &mixed,
        &[
            (
                "tables/notes.jsonl",
                br#"{"id":"imp-notes","tenantId":"t1","text":"must-not-land"}"#,
            ),
            (
                "tables/auth_sessions.jsonl",
                br#"{"id":"imp-auth","tenantId":"t1","text":"reserved"}"#,
            ),
        ],
    );
    let err = vitral::transfer::import(
        &server.engine,
        &mixed,
        Some("notes"),
        vitral::transfer::ImportMode::Append,
        None,
    )
    .await
    .unwrap_err();
    assert!(err.contains("whole zip is rejected"), "{err}");
    assert!(err.contains("auth_sessions"), "{err}");
    let leaked: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM documents WHERE id IN ('imp-notes', 'imp-auth')",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(leaked, 0);
    let _ = std::fs::remove_file(&mixed);

    for table in auth_area::TABLES {
        let kind: String = sqlx::query_scalar(
            "SELECT c.relkind::text FROM pg_class c \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = current_schema() AND c.relname = $1",
        )
        .bind(table)
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(kind, "r", "{table}");
    }
    let issued_idx: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM pg_indexes \
         WHERE schemaname = current_schema() AND indexname = 'auth_refresh_tokens_issued'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(issued_idx, 1);
    let tables: Vec<String> = auth_area::TABLES.iter().map(|name| (*name).to_string()).collect();
    let forbidden = [
        "token",
        "password",
        "private_key",
        "secret",
        "code",
        "browser_secret",
        "email_code",
    ]
    .map(str::to_string);
    let leaked: Vec<String> = sqlx::query_scalar(
        "SELECT column_name FROM information_schema.columns \
         WHERE table_schema = current_schema() AND table_name = ANY($1) AND column_name = ANY($2)",
    )
    .bind(&tables)
    .bind(&forbidden)
    .fetch_all(pool)
    .await
    .unwrap();
    assert!(leaked.is_empty(), "{leaked:?}");
    let ciphertext: String = sqlx::query_scalar(
        "SELECT udt_name FROM information_schema.columns \
         WHERE table_schema = current_schema() AND table_name = 'auth_signing_keys' \
           AND column_name = 'private_key_ciphertext'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(ciphertext, "bytea");
    for (table, column) in [
        ("auth_refresh_tokens", "token_hash"),
        ("auth_passwords", "phc"),
        ("auth_challenges", "email_code_hash"),
        ("auth_challenges", "browser_secret_hash"),
    ] {
        let found: i64 = sqlx::query_scalar(
            "SELECT count(*)::bigint FROM information_schema.columns \
             WHERE table_schema = current_schema() AND table_name = $1 AND column_name = $2",
        )
        .bind(table)
        .bind(column)
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(found, 1, "{table}.{column}");
    }
    let bad_state = sqlx::query(
        "INSERT INTO auth_refresh_tokens (token_hash, session_id, state) VALUES ('h', 's', 'nope')",
    )
    .execute(pool)
    .await
    .unwrap_err()
    .to_string();
    assert!(bad_state.contains("check"), "{bad_state}");
    let bad_kind = sqlx::query(
        "INSERT INTO auth_challenges (id, kind, email, email_code_hash, browser_secret_hash, expires_at) \
         VALUES ('ch-x', 'login', 'a@b.test', 'c', 'd', now())",
    )
    .execute(pool)
    .await
    .unwrap_err()
    .to_string();
    assert!(bad_kind.contains("check"), "{bad_kind}");

    server.shutdown().await;
}

#[tokio::test]
async fn lookalike_names_load_and_read() {
    let source = r#"
defineTable("_Auth", { text: v.string() });
defineTable("author", { text: v.string() });
defineTable("auth_session", { text: v.string() });

const LOOKALIKE_REASON = "fixture: these names are not the reserved area";

mutation("putOk", {
  access: { public: LOOKALIKE_REASON },
  args: { table: v.string(), id: v.string() },
  handler: async (ctx, args) => {
    await ctx.db.insert(args.table, { id: args.id, tenantId: "t1", text: "alive" });
    return await ctx.db.get(args.table, args.id);
  },
});

query("listOk", {
  access: { public: LOOKALIKE_REASON },
  args: { table: v.string() },
  handler: async (ctx, args) => {
    return await ctx.db.query(args.table).where({ tenantId: "t1" }).list();
  },
});
"#;
    let scene = SceneDir::new("lookalikes", source);
    let server = TestServer::start(&scene.0, false).await.unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();
    for (n, (table, id)) in [("_Auth", "a1"), ("author", "a2"), ("auth_session", "a3")]
        .into_iter()
        .enumerate()
    {
        let reply = c
            .mutate(&format!("p{n}"), "putOk", json!({"table": table, "id": id}))
            .await
            .unwrap();
        assert_eq!(reply["type"], "mutation_ok", "{table} {reply}");
        assert_eq!(reply["result"]["text"], "alive", "{table} {reply}");
        assert_eq!(reply["result"]["id"], id, "{table} {reply}");
        let listed = c
            .subscribe(&format!("q{n}"), "listOk", json!({"table": table}))
            .await
            .unwrap();
        assert_eq!(listed["type"], "result", "{table} {listed}");
        let page = listed["result"].as_array().unwrap_or_else(|| panic!("{table} {listed}"));
        assert_eq!(page.len(), 1, "{table} {listed}");
        assert_eq!(page[0]["text"], "alive");
        assert_eq!(count_docs(server.pool(), table).await, 1);
    }
    let stranded = auth_area::stranded_document_tables(server.pool()).await.unwrap();
    assert!(stranded.is_empty(), "{stranded:?}");
    let path = std::env::temp_dir().join(format!("vitral-auth-m1-ok-{}.zip", server.schema()));
    let summary = vitral::transfer::export(&server.engine, &path, None).await.unwrap();
    for name in ["_Auth", "author", "auth_session"] {
        assert!(
            summary.tables.iter().any(|(got, rows)| got == name && *rows == 1),
            "{name} {summary:?}"
        );
    }
    let _ = std::fs::remove_file(&path);
    server.shutdown().await;
}

fn sqlstate(err: &sqlx::Error) -> Option<String> {
    err.as_database_error().and_then(|db| db.code().map(|code| code.to_string()))
}

async fn expect_sqlstate(pool: &PgPool, sql: &str, state: &str) {
    let err = sqlx::query(sql).execute(pool).await.unwrap_err();
    assert_eq!(sqlstate(&err).as_deref(), Some(state), "{sql}: {err}");
}

async fn assert_issuer_and_nonce(pool: &PgPool) {
    let default: Option<Option<String>> = sqlx::query_scalar(
        "SELECT column_default FROM information_schema.columns \
         WHERE table_schema = current_schema() AND table_name = 'auth_signing_keys' \
           AND column_name = 'private_key_nonce'",
    )
    .fetch_optional(pool)
    .await
    .unwrap();
    assert_eq!(default, Some(None), "private_key_nonce is missing or keeps a default");
    let kind: String = sqlx::query_scalar(
        "SELECT c.relkind::text FROM pg_class c \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = current_schema() AND c.relname = 'auth_issuer'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(kind, "r");
    let names = check_names(pool, "auth_issuer").await;
    assert!(names.iter().any(|name| name == "auth_issuer_no_pipe"), "{names:?}");
    assert!(names.iter().any(|name| name == "auth_issuer_nonempty"), "{names:?}");
}

async fn check_names(pool: &PgPool, table: &str) -> Vec<String> {
    sqlx::query_scalar::<_, String>(
        "SELECT conname FROM pg_constraint \
         WHERE conrelid = to_regclass($1) AND contype = 'c' ORDER BY conname",
    )
    .bind(table)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn index_def(pool: &PgPool, name: &str) -> String {
    sqlx::query_scalar(
        "SELECT indexdef FROM pg_indexes WHERE schemaname = current_schema() AND indexname = $1",
    )
    .bind(name)
    .fetch_one(pool)
    .await
    .unwrap()
}

fn partial_code_index(def: &str) {
    assert!(!def.contains("UNIQUE"), "{def}");
    assert!(def.to_lowercase().contains("consumed_at"), "{def}");
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn uniqueness_checks_and_apply_schema_twice() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let pool = server.pool();
    vitral::db::apply_schema(pool).await.unwrap();
    vitral::db::apply_schema(pool).await.unwrap();

    sqlx::query(
        "INSERT INTO auth_sessions (id, user_id, expires_at) VALUES ('dup-s', 'u', now())",
    )
    .execute(pool)
    .await
    .unwrap();
    expect_sqlstate(
        pool,
        "INSERT INTO auth_sessions (id, user_id, expires_at) VALUES ('dup-s', 'u2', now())",
        "23505",
    )
    .await;
    sqlx::query(
        "INSERT INTO auth_refresh_tokens (token_hash, session_id, state) \
         VALUES ('dup-h', 'dup-s', 'issued')",
    )
    .execute(pool)
    .await
    .unwrap();
    expect_sqlstate(
        pool,
        "INSERT INTO auth_refresh_tokens (token_hash, session_id, state) \
         VALUES ('dup-h', 'dup-s', 'issued')",
        "23505",
    )
    .await;
    let used: bool = sqlx::query_scalar(
        "SELECT last_used IS NOT NULL FROM auth_refresh_tokens WHERE token_hash = 'dup-h'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(used);
    sqlx::query("INSERT INTO auth_passwords (user_id, phc) VALUES ('dup-u', 'phc')")
        .execute(pool)
        .await
        .unwrap();
    expect_sqlstate(
        pool,
        "INSERT INTO auth_passwords (user_id, phc) VALUES ('dup-u', 'phc2')",
        "23505",
    )
    .await;
    sqlx::query(
        "INSERT INTO auth_verified_emails (email, user_id) VALUES ('dup@example.test', 'dup-u')",
    )
    .execute(pool)
    .await
    .unwrap();
    expect_sqlstate(
        pool,
        "INSERT INTO auth_verified_emails (email, user_id) VALUES ('dup@example.test', 'other')",
        "23505",
    )
    .await;
    expect_sqlstate(
        pool,
        "INSERT INTO auth_verified_emails (email, user_id) VALUES ('Dup@example.test', 'other')",
        "23514",
    )
    .await;
    sqlx::query(
        "INSERT INTO auth_challenges \
         (id, kind, email, email_code_hash, browser_secret_hash, expires_at) VALUES \
         ('c1', 'verify_email', 'dup@example.test', 'same', 'b1', now()), \
         ('c2', 'recovery', 'dup@example.test', 'same', 'b2', now())",
    )
    .execute(pool)
    .await
    .unwrap();
    expect_sqlstate(
        pool,
        "INSERT INTO auth_challenges \
         (id, kind, email, email_code_hash, browser_secret_hash, expires_at) \
         VALUES ('c3', 'verify_email', 'Dup@example.test', 'x', 'b3', now())",
        "23514",
    )
    .await;
    partial_code_index(&index_def(pool, "auth_challenges_code").await);
    for name in [
        "auth_sessions_expires",
        "auth_rate_limits_window",
        "auth_refresh_tokens_session_last_used",
    ] {
        let def = index_def(pool, name).await;
        assert!(def.contains(name), "{name} {def}");
    }
    for (table, constraint) in [
        ("auth_refresh_tokens", "auth_refresh_tokens_state_ok"),
        ("auth_verified_emails", "auth_verified_emails_email_lower"),
        ("auth_challenges", "auth_challenges_kind_ok"),
        ("auth_challenges", "auth_challenges_email_lower"),
        ("auth_rate_limits", "auth_rate_limits_subject_kind_ok"),
        ("auth_audit", "auth_audit_event_ok"),
    ] {
        let names = check_names(pool, table).await;
        assert!(names.iter().any(|got| got == constraint), "{table} {names:?}");
    }
    assert_issuer_and_nonce(pool).await;

    // The original shape: no last_used, with the unique index and the anonymous check.
    // And without the nonce or `auth_issuer`, which this binary has to recreate.
    sqlx::query("DELETE FROM auth_challenges").execute(pool).await.unwrap();
    sqlx::query("DROP INDEX IF EXISTS auth_refresh_tokens_session_last_used")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE auth_refresh_tokens DROP COLUMN last_used")
        .execute(pool)
        .await
        .unwrap();
    // Dropping a column drops the index that names it.
    sqlx::query("ALTER TABLE auth_sessions DROP COLUMN device, DROP COLUMN last_seen_at")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("DROP INDEX IF EXISTS auth_challenges_code").execute(pool).await.unwrap();
    sqlx::query("CREATE UNIQUE INDEX auth_challenges_code ON auth_challenges (email_code_hash)")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE auth_refresh_tokens DROP CONSTRAINT auth_refresh_tokens_state_ok")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "ALTER TABLE auth_refresh_tokens ADD CONSTRAINT auth_refresh_tokens_state_check \
         CHECK (state in ('issued', 'redeemed', 'spent', 'dropped'))",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("ALTER TABLE auth_verified_emails DROP CONSTRAINT auth_verified_emails_email_lower")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE auth_challenges DROP CONSTRAINT auth_challenges_email_lower")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE auth_signing_keys DROP COLUMN IF EXISTS private_key_nonce")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("DROP TABLE IF EXISTS auth_issuer").execute(pool).await.unwrap();
    let stale = sqlx::query("UPDATE schema_state SET hash = 'm1-old' WHERE name = 'schema'")
        .execute(pool)
        .await
        .unwrap()
        .rows_affected();
    assert_eq!(stale, 1);

    vitral::db::apply_schema(pool).await.unwrap();
    partial_code_index(&index_def(pool, "auth_challenges_code").await);
    let cols: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM information_schema.columns \
         WHERE table_schema = current_schema() AND table_name = 'auth_refresh_tokens' \
           AND column_name = 'last_used'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(cols, 1);
    // A session from before the columns stays, with both of them null.
    let blank: bool = sqlx::query_scalar(
        "SELECT device IS NULL AND last_seen_at IS NULL FROM auth_sessions WHERE id = 'dup-s'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(blank);
    let sweep = index_def(pool, "auth_sessions_device_expires").await;
    assert!(sweep.contains("(expires_at) WHERE (last_seen_at IS NOT NULL)"), "{sweep}");
    let state_names = check_names(pool, "auth_refresh_tokens").await;
    assert!(
        state_names.iter().any(|name| name == "auth_refresh_tokens_state_ok"),
        "{state_names:?}"
    );
    assert!(
        !state_names.iter().any(|name| name == "auth_refresh_tokens_state_check"),
        "{state_names:?}"
    );
    let emails = check_names(pool, "auth_verified_emails").await;
    assert!(
        emails.iter().any(|name| name == "auth_verified_emails_email_lower"),
        "{emails:?}"
    );
    let challenges = check_names(pool, "auth_challenges").await;
    assert!(
        challenges.iter().any(|name| name == "auth_challenges_email_lower"),
        "{challenges:?}"
    );
    assert_issuer_and_nonce(pool).await;
    // Another pass of the full SQL (not just the fingerprint shortcut) has to be clean.
    sqlx::query("UPDATE schema_state SET hash = 'once-more' WHERE name = 'schema'")
        .execute(pool)
        .await
        .unwrap();
    vitral::db::apply_schema(pool).await.unwrap();
    vitral::db::apply_schema(pool).await.unwrap();
    partial_code_index(&index_def(pool, "auth_challenges_code").await);
    assert_issuer_and_nonce(pool).await;

    for table in auth_area::TABLES {
        sqlx::query(&format!("DROP TABLE IF EXISTS {table}"))
            .execute(pool)
            .await
            .unwrap();
    }
    sqlx::query("UPDATE schema_state SET hash = 'pre-m1' WHERE name = 'schema'")
        .execute(pool)
        .await
        .unwrap();
    vitral::db::apply_schema(pool).await.unwrap();
    for table in auth_area::TABLES {
        let kind: String = sqlx::query_scalar(
            "SELECT c.relkind::text FROM pg_class c \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = current_schema() AND c.relname = $1",
        )
        .bind(table)
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(kind, "r", "{table}");
    }
    partial_code_index(&index_def(pool, "auth_challenges_code").await);
    assert_issuer_and_nonce(pool).await;
    vitral::db::apply_schema(pool).await.unwrap();
    let hash: String = sqlx::query_scalar("SELECT hash FROM schema_state WHERE name = 'schema'")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(hash, vitral::db::schema_hash());

    server.shutdown().await;
}

/// The checks that list the OAuth providers, with the definition from before Claude.
const PROVIDER_CHECKS: [(&str, &str, &str); 3] = [
    ("auth_accounts", "auth_accounts_provider_ok", "provider in ('google', 'github')"),
    ("auth_oauth_requests", "auth_oauth_requests_provider_ok", "provider in ('google', 'github')"),
    (
        "auth_mfa_challenges",
        "auth_mfa_challenges_factor_ok",
        "factor in ('password', 'google', 'github', 'magic', 'otp', 'passkey')",
    ),
];

/// `oid` and definition: a check that was dropped and added again has another `oid`.
async fn provider_checks(pool: &PgPool) -> Vec<(i64, String)> {
    let mut out = Vec::new();
    for (table, name, _) in PROVIDER_CHECKS {
        let row = sqlx::query_as(
            "SELECT oid::bigint, pg_get_constraintdef(oid) FROM pg_constraint \
             WHERE conname = $1 AND conrelid = to_regclass($2)",
        )
        .bind(name)
        .bind(table)
        .fetch_one(pool)
        .await
        .unwrap();
        out.push(row);
    }
    out
}

async fn apply_from_old_hash(pool: &PgPool) {
    sqlx::query("UPDATE schema_state SET hash = 'before-claude' WHERE name = 'schema'")
        .execute(pool)
        .await
        .unwrap();
    vitral::db::apply_schema(pool).await.unwrap();
}

#[tokio::test]
async fn an_existing_database_gets_the_claude_provider() {
    let server = TestServer::start(&dir(), false).await.unwrap();
    let pool = server.pool();
    let fresh: Vec<String> = provider_checks(pool).await.into_iter().map(|(_, def)| def).collect();
    for (table, name, old) in PROVIDER_CHECKS {
        sqlx::query(&format!("ALTER TABLE {table} DROP CONSTRAINT {name}, ADD CONSTRAINT {name} CHECK ({old})"))
            .execute(pool)
            .await
            .unwrap();
    }
    sqlx::query(
        "INSERT INTO auth_accounts (provider, provider_account_id, user_id) VALUES ('google', 'g-1', 'u'), ('github', '1', 'u')",
    )
    .execute(pool)
    .await
    .unwrap();
    let rows = [
        "INSERT INTO auth_accounts (provider, provider_account_id, user_id) VALUES ('claude', 'c-1', 'u')",
        "INSERT INTO auth_oauth_requests (state_hash, provider, verifier_hash, nonce_hash, expires_at) \
         VALUES ('s', 'claude', 'v', 'n', now())",
        "INSERT INTO auth_mfa_challenges (id, user_id, token_hash, factor, expires_at) \
         VALUES ('m', 'u', repeat('a', 64), 'claude', now())",
    ];
    for sql in rows {
        expect_sqlstate(pool, sql, "23514").await;
    }

    apply_from_old_hash(pool).await;
    for sql in rows {
        sqlx::query(sql).execute(pool).await.unwrap();
    }
    let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM auth_accounts WHERE provider IN ('google', 'github')")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(kept, 2);
    expect_sqlstate(
        pool,
        "INSERT INTO auth_accounts (provider, provider_account_id, user_id) VALUES ('gitlab', '1', 'u')",
        "23514",
    )
    .await;

    // An upgraded database ends up like a new one, and another pass leaves the checks alone.
    let upgraded = provider_checks(pool).await;
    assert_eq!(upgraded.iter().map(|(_, def)| def.clone()).collect::<Vec<_>>(), fresh);
    apply_from_old_hash(pool).await;
    assert_eq!(provider_checks(pool).await, upgraded);
    server.shutdown().await;
}

#[tokio::test]
async fn startup_sweep_uses_index_and_timeout_does_not_block() {
    let scene = SceneDir::new(
        "sweep",
        r#"
mutation("noop", {
  access: { public: "fixture for the reserved-name sweep" },
  args: {},
  handler: async () => null,
});
"#,
    );
    let server = TestServer::start(&scene.0, false).await.unwrap();
    let pool = server.pool();
    sqlx::query(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) \
         SELECT 'notes', 'n' || g, 't1', '{}', 1 FROM generate_series(1, 80) g",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) VALUES \
         ('author', 'a1', 't1', '{}', 1), \
         ('_Auth', 'A1', 't1', '{}', 1), \
         ('auth_account', 'c1', 't1', '{}', 1), \
         ('Auth_sessions', 'z1', 't1', '{}', 1), \
         ('auth_sessions', 's1', 't1', '{}', 1), \
         ('auth_sessions', 's2', 't1', '{}', 1), \
         ('_auth_note', 'p1', 't1', '{}', 1), \
         ('_auth_note', 'p2', 't1', '{}', 1)",
    )
    .execute(pool)
    .await
    .unwrap();

    let expected = vec!["_auth_note".to_string(), "auth_sessions".to_string()];
    assert_eq!(auth_area::stranded_document_tables(pool).await.unwrap(), expected);

    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL enable_seqscan = off").execute(&mut *tx).await.unwrap();
    sqlx::query("ANALYZE documents").execute(&mut *tx).await.unwrap();
    let plan: Vec<String> = sqlx::query_scalar(&format!(
        "EXPLAIN (ANALYZE, VERBOSE) {}",
        auth_area::STRANDED_TABLE_SCAN_SQL
    ))
    .fetch_all(&mut *tx)
    .await
    .unwrap();
    let _ = tx.rollback().await;
    let plan = plan.join("\n");
    assert!(
        plan.contains("Index Only Scan") || plan.contains("Index Scan"),
        "{plan}"
    );
    // `documents_pkey (table_name, id)` serves the predicate. If it exists, the planner
    // may pick another index that also starts with `table_name`.
    assert!(
        plan.contains("documents_pkey")
            || plan.contains("documents_tenant_id")
            || plan.contains("documents_tenant"),
        "{plan}"
    );
    assert!(plan.contains("Index Cond: (documents.table_name >"), "{plan}");
    assert!(!plan.contains("Seq Scan"), "{plan}");

    // The exclusive lock leaves the sweep waiting until statement_timeout.
    // The error propagates and the connection goes back to the pool: the next read works.
    let url = std::env::var("DATABASE_URL").unwrap();
    let opts = vitral::db::options_for(&url, server.schema()).unwrap();
    let mut conn = PgConnection::connect_with(&opts).await.unwrap();
    sqlx::query("BEGIN").execute(&mut conn).await.unwrap();
    sqlx::query("LOCK TABLE documents IN ACCESS EXCLUSIVE MODE")
        .execute(&mut conn)
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let err = auth_area::stranded_document_tables(pool).await.unwrap_err();
    let elapsed = started.elapsed();
    sqlx::query("ROLLBACK").execute(&mut conn).await.unwrap();
    assert!(err.contains("statement timeout"), "{err}");
    let secs: u64 = auth_area::STRANDED_SCAN_TIMEOUT
        .strip_suffix('s')
        .and_then(|n| n.parse().ok())
        .unwrap();
    assert!(
        elapsed >= Duration::from_secs(secs.saturating_sub(1)),
        "{elapsed:?} {err}"
    );
    assert!(elapsed < Duration::from_secs(secs + 8), "{elapsed:?} {err}");
    assert_eq!(auth_area::stranded_document_tables(pool).await.unwrap(), expected);
    server.shutdown().await;
}
