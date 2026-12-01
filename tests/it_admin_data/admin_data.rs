//! `/admin/data/*`: catalog, pages, filters, counts, the browser role and the index plan.
//!
//! The tests in this binary share the process (token, semaphore, limit variables). They run
//! serially. The 404 without a token and the 429 live in other binaries.
use std::str::FromStr;
use std::time::Duration;

use serde_json::{Value, json};
use sqlx::postgres::PgConnectOptions;
use sqlx::PgPool;
use vitral::databrowse::{self, Dir};
use vitral::databrowse_write::HIDDEN_TABLE_PREFIX;
use vitral::harness::{TestServer, WsClient};
use vitral::sqlread::{self, quote_ident, quote_literal};
use vitral::sqldoor::{self, Deny, RoleInfo};
use crate::support::{ADMIN, init, lock};

fn dir() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sqlread")
}

fn http_base(server: &TestServer) -> String {
    server.url.replacen("ws://", "http://", 1).trim_end_matches('/').to_string()
}

fn client() -> reqwest::Client {
    reqwest::Client::builder().timeout(Duration::from_secs(60)).build().unwrap()
}

async fn body_of(res: reqwest::Response) -> (u16, Value, reqwest::header::HeaderMap) {
    let status = res.status().as_u16();
    let headers = res.headers().clone();
    let text = res.text().await.unwrap();
    let value = serde_json::from_str(&text).unwrap_or(Value::String(text));
    (status, value, headers)
}

async fn post(http: &reqwest::Client, url: &str, body: &Value) -> (u16, Value, reqwest::header::HeaderMap) {
    body_of(
        http.post(url)
            .bearer_auth(ADMIN)
            .body(body.to_string())
            .send()
            .await
            .unwrap(),
    )
    .await
}

async fn get(http: &reqwest::Client, url: &str) -> (u16, Value, reqwest::header::HeaderMap) {
    body_of(http.get(url).bearer_auth(ADMIN).send().await.unwrap()).await
}

fn code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or("")
}

fn cell<'a>(page: &'a Value, row: &'a Value, name: &str) -> &'a Value {
    let columns = page["columns"].as_array().expect("columns");
    let idx = columns.iter().position(|col| col == name).unwrap_or_else(|| panic!("missing {name} in {columns:?}"));
    &row["cells"][idx]
}

async fn walk(http: &reqwest::Client, url: &str, sort: &Value) -> Vec<String> {
    let mut cursor: Option<String> = None;
    let mut ids = Vec::new();
    for _ in 0..30 {
        let mut body = json!({ "limit": 50, "sort": sort });
        if let Some(cursor) = &cursor {
            body["cursor"] = json!(cursor);
        }
        let (status, page, _) = post(http, url, &body).await;
        assert_eq!(status, 200, "{page}");
        let rows = page["rows"].as_array().unwrap();
        assert!(rows.len() <= 50, "{}", rows.len());
        for row in rows {
            ids.push(row["id"].as_str().unwrap().to_string());
        }
        match page["nextCursor"].as_str() {
            Some(next) => cursor = Some(next.to_string()),
            None => return ids,
        }
    }
    panic!("the cursor did not finish");
}

async fn ids_sql(pool: &PgPool, order: &str) -> Vec<String> {
    sqlx::query_scalar(&format!("SELECT id FROM documents WHERE table_name = 'deals' ORDER BY {order}"))
        .fetch_all(pool)
        .await
        .unwrap()
}

struct EnvReset(&'static [&'static str]);

impl Drop for EnvReset {
    fn drop(&mut self) {
        for key in self.0 {
            unsafe { std::env::remove_var(key) };
        }
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines, clippy::cognitive_complexity)]
async fn catalog_pages_filters_row_count_and_isolation() {
    let _guard = lock().lock().await;
    init();
    let server = TestServer::start(&dir(), false).await.unwrap();
    let base = http_base(&server);
    let http = client();
    let pool = server.pool();

    let (status, _, _) = body_of(
        http.get(format!("{base}/admin/data/tables")).send().await.unwrap(),
    )
    .await;
    assert_eq!(status, 401);
    let bad = http
        .get(format!("{base}/admin/data/tables"))
        .header("origin", "https://example.test")
        .bearer_auth(ADMIN)
        .send()
        .await
        .unwrap();
    let (status, body, headers) = body_of(bad).await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(code(&body), "forbidden");
    assert_eq!(headers["cache-control"], "no-store");
    assert!(headers.get("access-control-allow-origin").is_none());

    // Before the first page: the role may not be in `sql_readers` yet and it is still 400.
    let database: String = sqlx::query_scalar("SELECT current_database()::text")
        .fetch_one(pool)
        .await
        .unwrap();
    let browser_role = sqlread::browser_role_name(&database).unwrap();
    let present: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM sql_readers WHERE role_name = $1)")
        .bind(&browser_role)
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(!present, "ensure_browser should not have run in this schema yet");
    for name in ["vitral_browser", browser_role.as_str()] {
        assert!(
            matches!(
                sqlread::revoke_reader(pool, name).await,
                Err(sqlread::ReaderError::Invalid(_))
            ),
            "revoke {name}"
        );
        assert!(
            matches!(
                sqlread::set_reader_ips(pool, name, &[]).await,
                Err(sqlread::ReaderError::Invalid(_))
            ),
            "allow {name}"
        );
    }
    let deleted = http
        .delete(format!("{base}/admin/sql-readers/vitral_browser"))
        .bearer_auth(ADMIN)
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), 400);
    let allowed = http
        .put(format!("{base}/admin/sql-readers/{browser_role}/allowed-ips"))
        .bearer_auth(ADMIN)
        .body(r#"{"allowedIps":[]}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(allowed.status(), 400);

    let suffix = format!(
        "b{}_vitral_browser",
        &ulid::Ulid::new().to_string().to_ascii_lowercase()[..8]
    );
    let issued = sqlread::create_reader(pool, &server.engine.registry_snapshot(), &suffix, None, &[], 1)
        .await
        .unwrap();
    assert!(issued.role.ends_with("_vitral_browser"), "{}", issued.role);
    assert_ne!(issued.role, browser_role);
    let listed = sqlread::list_readers(pool).await.unwrap();
    assert!(listed.iter().any(|row| row.role == issued.role), "{listed:?}");
    assert!(listed.iter().all(|row| row.role != browser_role));
    assert_eq!(sqlread::revoke_reader(pool, &suffix).await.unwrap(), issued.role);

    if let Ok(collision_role) = sqlread::role_name(&database, &browser_role) {
        assert_ne!(collision_role, browser_role);
        let collision = sqlread::create_reader(
            pool,
            &server.engine.registry_snapshot(),
            &browser_role,
            None,
            &[],
            1,
        )
        .await
        .unwrap();
        assert_eq!(collision.role, collision_role);
        assert!(
            sqlread::list_readers(pool)
                .await
                .unwrap()
                .iter()
                .any(|row| row.role == collision.role)
        );
        sqlread::set_reader_ips(pool, &browser_role, &[]).await.unwrap();
        assert_eq!(sqlread::revoke_reader(pool, &browser_role).await.unwrap(), collision.role);
    }

    sqlx::query(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) \
         SELECT 'deals', 'p' || lpad(g::text, 4, '0'), 'p', \
           CASE WHEN g % 7 = 0 THEN \
             jsonb_build_object('id', 'p' || lpad(g::text, 4, '0'), 'tenantId', 'p', 'amount', g, 'won', (g % 2 = 0)) \
           ELSE \
             jsonb_build_object('id', 'p' || lpad(g::text, 4, '0'), 'tenantId', 'p', \
               'title', 't' || lpad(g::text, 4, '0'), 'amount', g, 'won', (g % 2 = 0), \
               'meta', jsonb_build_object('source', 'bulk')) \
           END, 1 \
         FROM generate_series(1, 250) g",
    )
    .execute(pool)
    .await
    .unwrap();
    for (id, tenant, title, amount, won, meta) in [
        ("alpha", "t1", "Alpha", 10, true, Some("ads")),
        ("beta", "t1", "Beta", 3, false, None),
        ("alpine", "t2", "Alpine", 30, true, Some("ads")),
    ] {
        let mut data = json!({
            "id": id,
            "tenantId": tenant,
            "title": title,
            "amount": amount,
            "won": won,
        });
        if let Some(source) = meta {
            data["meta"] = json!({ "source": source });
        }
        sqlx::query(
            "INSERT INTO documents (table_name, id, tenant_id, data, version) VALUES ('deals', $1, $2, $3, 1)",
        )
        .bind(id)
        .bind(tenant)
        .bind(sqlx::types::Json(&data))
        .execute(pool)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) \
         VALUES ('notes', 'n1', 't1', '{\"id\":\"n1\",\"tenantId\":\"t1\",\"text\":\"hello\"}', 1)",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("ANALYZE documents").execute(pool).await.unwrap();

    let (status, catalog, headers) = get(&http, &format!("{base}/admin/data/tables")).await;
    assert_eq!(status, 200, "{catalog}");
    assert_eq!(headers["cache-control"], "no-store");
    assert!(headers.get("access-control-allow-origin").is_none());
    let tables = catalog["tables"].as_array().unwrap();
    assert_eq!(tables[0]["name"], "_documents");
    assert_eq!(tables[0]["declared"], false);
    assert!(tables[0]["strict"].is_null());
    assert!(tables[0]["estimatedRows"].as_u64().unwrap() > 0, "{catalog}");
    let deals = tables.iter().find(|t| t["name"] == "deals").unwrap();
    assert_eq!(deals["declared"], true);
    assert_eq!(deals["strict"], true);
    assert!(deals["estimatedRows"].as_u64().unwrap() > 0, "{deals}");
    assert!(deals["columns"].as_array().unwrap().iter().any(|c| c["name"] == "title" && c["sqlType"] == "text"));
    assert!(deals["columns"].as_array().unwrap().iter().any(|c| c["name"] == "_doc" && c["hiddenByDefault"] == true));
    let notes = tables.iter().find(|t| t["name"] == "notes").unwrap();
    assert_eq!(notes["declared"], false);
    assert!(notes["strict"].is_null());
    assert!(notes["columns"].as_array().unwrap().iter().any(|c| c["name"] == "table"));
    assert!(catalog["serverTime"].as_str().unwrap().ends_with('Z'));
    assert_eq!(catalog["capabilities"]["writes"], false);
    assert_eq!(catalog["capabilities"]["writeOps"], json!([]));
    assert_eq!(catalog["capabilities"]["version"], true);
    assert_eq!(tables[0]["access"], "read_only");
    assert_eq!(deals["access"], "normal");
    assert_eq!(notes["access"], "normal");

    let rows_url = format!("{base}/admin/data/tables/deals/rows");
    let asc = ids_sql(pool, "id ASC").await;
    let desc = ids_sql(pool, "id DESC").await;
    assert_eq!(walk(&http, &rows_url, &json!({"column": "id", "dir": "asc"})).await, asc);
    assert_eq!(walk(&http, &rows_url, &json!({"column": "id", "dir": "desc"})).await, desc);
    let title_asc = ids_sql(
        pool,
        "CASE WHEN jsonb_typeof(data->'title') = 'string' THEN data->>'title' END ASC NULLS LAST, id ASC",
    )
    .await;
    let title_desc = ids_sql(
        pool,
        "CASE WHEN jsonb_typeof(data->'title') = 'string' THEN data->>'title' END DESC NULLS FIRST, id DESC",
    )
    .await;
    assert_ne!(title_asc, asc, "the title order does not differ from the id order");
    assert_eq!(
        walk(&http, &rows_url, &json!({"column": "title", "dir": "asc"})).await,
        title_asc
    );
    assert_eq!(
        walk(&http, &rows_url, &json!({"column": "title", "dir": "desc"})).await,
        title_desc
    );

    let (status, page, _) = post(&http, &rows_url, &json!({"limit": 50, "sort": {"column": "id", "dir": "asc"}})).await;
    assert_eq!(status, 200, "{page}");
    let boundary = page["rows"][49]["id"].as_str().unwrap();
    let cursor = page["nextCursor"].as_str().unwrap().to_string();
    // `0…` sorts before the cursor (it must not reappear). `…a` sorts right after it (it must not be skipped).
    let back = format!("0{boundary}");
    let mid = format!("{boundary}a");
    for id in [&back, &mid] {
        sqlx::query(
            "INSERT INTO documents (table_name, id, tenant_id, data, version) \
             VALUES ('deals', $1, 'p', jsonb_build_object('id', $1, 'tenantId', 'p', 'title', 'z', 'amount', 1, 'won', false), 1)",
        )
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    }
    let (status, page2, _) = post(
        &http,
        &rows_url,
        &json!({"limit": 50, "sort": {"column": "id", "dir": "asc"}, "cursor": cursor}),
    )
    .await;
    assert_eq!(status, 200, "{page2}");
    let page2_ids: Vec<_> = page2["rows"].as_array().unwrap().iter().map(|row| row["id"].as_str().unwrap()).collect();
    assert!(page2_ids.contains(&mid.as_str()), "the new id after the cursor was skipped: {page2_ids:?}");
    assert!(!page2_ids.contains(&back.as_str()), "the id before the cursor was duplicated: {page2_ids:?}");
    assert!(!page2_ids.contains(&boundary));

    let (status, found, _) = post(
        &http,
        &rows_url,
        &json!({"limit": 50, "filters": [{"column": "title", "op": "eq", "value": "Alpha"}]}),
    )
    .await;
    assert_eq!(status, 200, "{found}");
    assert_eq!(found["rows"][0]["id"], "alpha");
    assert_eq!(found["rows"].as_array().unwrap().len(), 1);

    let (status, found, _) = post(
        &http,
        &rows_url,
        &json!({"limit": 50, "filters": [{"column": "title", "op": "contains", "value": "lph"}]}),
    )
    .await;
    assert_eq!(status, 200, "{found}");
    assert_eq!(ids_of(&found), vec!["alpha".to_string()]);

    let (status, found, _) = post(
        &http,
        &rows_url,
        &json!({"limit": 50, "filters": [{"column": "title", "op": "starts_with", "value": "Alp"}]}),
    )
    .await;
    assert_eq!(status, 200, "{found}");
    let mut starts = ids_of(&found);
    starts.sort();
    assert_eq!(starts, vec!["alpha".to_string(), "alpine".to_string()]);

    let (status, found, _) = post(
        &http,
        &rows_url,
        &json!({"limit": 100, "filters": [{"column": "amount", "op": "gt", "value": 20}], "sort": {"column": "id", "dir": "asc"}}),
    )
    .await;
    assert_eq!(status, 200, "{found}");
    assert!(ids_of(&found).contains(&"alpine".to_string()));
    assert!(!ids_of(&found).contains(&"alpha".to_string()));
    assert!(found["rows"].as_array().unwrap().iter().all(|row| {
        cell(&found, row, "amount")["v"].as_str().unwrap().parse::<f64>().unwrap() > 20.0
    }));

    let (status, found, _) = post(
        &http,
        &rows_url,
        &json!({"limit": 50, "filters": [{"column": "won", "op": "is_true"}], "tenantId": "t1"}),
    )
    .await;
    assert_eq!(status, 200, "{found}");
    assert_eq!(ids_of(&found), vec!["alpha".to_string()]);
    assert_eq!(cell(&found, &found["rows"][0], "won"), &json!(true));

    let (status, found, _) = post(
        &http,
        &rows_url,
        &json!({"limit": 50, "filters": [{"column": "meta", "op": "is_null"}], "tenantId": "t1"}),
    )
    .await;
    assert_eq!(status, 200, "{found}");
    assert_eq!(ids_of(&found), vec!["beta".to_string()]);

    let (status, found, _) = post(
        &http,
        &rows_url,
        &json!({"limit": 50, "tenantId": "t2"}),
    )
    .await;
    assert_eq!(status, 200, "{found}");
    let t2 = ids_of(&found);
    assert!(t2.contains(&"alpine".to_string()));
    assert!(!t2.iter().any(|id| id == "alpha" || id == "beta"));
    assert!(found["rows"].as_array().unwrap().iter().all(|row| cell(&found, row, "tenantId").as_str() == Some("t2")));

    let (status, notes_page, _) = post(
        &http,
        &format!("{base}/admin/data/tables/notes/rows"),
        &json!({"limit": 50}),
    )
    .await;
    assert_eq!(status, 200, "{notes_page}");
    assert_eq!(notes_page["rows"][0]["id"], "n1");
    assert_eq!(cell(&notes_page, &notes_page["rows"][0], "table").as_str(), Some("notes"));

    let long = "a".repeat(20_000);
    let long_doc = json!({
        "id": "longtext",
        "tenantId": "p",
        "title": long,
        "amount": 1,
        "won": false,
    });
    sqlx::query(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) VALUES ('deals', 'longtext', 'p', $1, 1)",
    )
    .bind(sqlx::types::Json(&long_doc))
    .execute(pool)
    .await
    .unwrap();
    let (status, page, _) = post(
        &http,
        &rows_url,
        &json!({
            "limit": 50,
            "columns": ["title", "_doc"],
            "filters": [{"column": "id", "op": "eq", "value": "longtext"}],
        }),
    )
    .await;
    assert_eq!(status, 200, "{page}");
    let title = cell(&page, &page["rows"][0], "title");
    let doc = cell(&page, &page["rows"][0], "_doc");
    assert_eq!(title["t"], "trunc", "{title}");
    assert!(title["bytes"].as_u64().unwrap() > 10_240, "{title}");
    assert_eq!(title["preview"].as_str().unwrap().len(), 10_240);
    assert_eq!(title["sqlType"], "text");
    assert_eq!(doc["t"], "trunc", "{doc}");
    assert!(doc["bytes"].as_u64().unwrap() > 15_000, "the compressed jsonb must not slip through: {doc}");
    assert_eq!(doc["sqlType"], "jsonb");

    let (status, row, _) = get(&http, &format!("{base}/admin/data/tables/deals/rows/longtext")).await;
    assert_eq!(status, 200, "{row}");
    assert_eq!(row["values"]["title"].as_str().unwrap().len(), 20_000);
    assert!(row["bytes"].as_u64().unwrap() > 15_000, "{row}");
    assert_eq!(row["tenantId"], "p");
    assert_eq!(row["version"], 1);
    let (status, missing, _) = get(&http, &format!("{base}/admin/data/tables/deals/rows/missing-row")).await;
    assert_eq!(status, 404, "{missing}");
    assert_eq!(code(&missing), "row_not_found");

    let (status, exact, _) = post(
        &http,
        &format!("{base}/admin/data/tables/deals/count"),
        &json!({"mode": "exact", "filters": [{"column": "id", "op": "eq", "value": "alpha"}]}),
    )
    .await;
    assert_eq!(status, 200, "{exact}");
    assert_eq!(exact["value"], 1);
    assert_eq!(exact["exact"], true);
    assert_eq!(exact["capped"], false);
    let (status, estimate, _) = post(
        &http,
        &format!("{base}/admin/data/tables/deals/count"),
        &json!({"mode": "estimate"}),
    )
    .await;
    assert_eq!(status, 200, "{estimate}");
    assert!(estimate["value"].as_u64().unwrap() > 0, "{estimate}");
    assert_eq!(estimate["exact"], false);
    let (status, none, _) = post(
        &http,
        &format!("{base}/admin/data/tables/deals/count"),
        &json!({"mode": "estimate", "tenantId": "t1"}),
    )
    .await;
    assert_eq!(status, 200, "{none}");
    assert!(none["value"].is_null());
    assert_eq!(none["exact"], false);

    sqlx::query(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) \
         SELECT 'deals', 'z' || lpad(g::text, 3, '0'), 'p', \
           jsonb_build_object('id', 'z' || lpad(g::text, 3, '0'), 'tenantId', 'p', \
             'title', repeat('m', 9000), 'amount', 1, 'won', false), 1 \
         FROM generate_series(1, 51) g",
    )
    .execute(pool)
    .await
    .unwrap();
    let (status, too_long, _) = post(
        &http,
        &rows_url,
        &json!({"limit": 50, "sort": {"column": "title", "dir": "asc"}}),
    )
    .await;
    assert_eq!(status, 422, "{too_long}");
    assert_eq!(code(&too_long), "sort_value_too_long");

    let (status, bad, _) = post(
        &http,
        &rows_url,
        &json!({"limit": 50, "filters": [{"column": "title'; DROP TABLE documents; --", "op": "eq", "value": "x"}]}),
    )
    .await;
    assert_eq!(status, 400, "{bad}");
    assert_eq!(code(&bad), "unknown_column");
    let (status, inert, _) = post(
        &http,
        &rows_url,
        &json!({"limit": 50, "filters": [{"column": "title", "op": "eq", "value": "x' OR '1'='1"}]}),
    )
    .await;
    assert_eq!(status, 200, "{inert}");
    assert!(inert["rows"].as_array().unwrap().is_empty());
    let (status, nul, _) = post(
        &http,
        &rows_url,
        &json!({"limit": 50, "tenantId": "t1\u{0000}"}),
    )
    .await;
    assert_eq!(status, 400, "{nul}");
    assert_eq!(code(&nul), "invalid_request");
    // `%27 %20 %3D` → `deals' OR 1=1`. The name is bound or rejected; it is never SQL.
    let (status, unknown, _) = post(
        &http,
        &format!("{base}/admin/data/tables/deals%27%20OR%201%3D1/rows"),
        &json!({"limit": 50}),
    )
    .await;
    assert_eq!(status, 404, "{unknown}");
    assert_eq!(code(&unknown), "unknown_table");
    let huge = "x".repeat(70 * 1024);
    let (status, big, _) = post(&http, &rows_url, &json!({"cursor": huge})).await;
    assert_eq!(status, 400, "{big}");
    assert_eq!(code(&big), "invalid_request");

    let readers = sqlread::list_readers(pool).await.unwrap();
    assert!(readers.iter().all(|row| !row.role.contains("vitral_browser")));
    let (status, listed, _) = get(&http, &format!("{base}/admin/sql-readers")).await;
    assert_eq!(status, 200, "{listed}");
    let listed_text = listed.to_string();
    assert!(!listed_text.contains("vitral_browser"), "{listed}");
    assert!(matches!(
        sqlread::revoke_reader(pool, "vitral_browser").await,
        Err(sqlread::ReaderError::Invalid(_))
    ));
    assert!(matches!(
        sqlread::set_reader_ips(pool, "vitral_browser", &[]).await,
        Err(sqlread::ReaderError::Invalid(_))
    ));
    assert!(matches!(
        sqlread::create_reader(pool, &server.engine.registry_snapshot(), "vitral_browser", None, &[], 1).await,
        Err(sqlread::ReaderError::Invalid(_))
    ));
    let revoked = http
        .delete(format!("{base}/admin/sql-readers/vitral_browser"))
        .bearer_auth(ADMIN)
        .send()
        .await
        .unwrap();
    assert_eq!(revoked.status(), 400);

    let database: String = sqlx::query_scalar("SELECT current_database()::text").fetch_one(pool).await.unwrap();
    let role = sqlread::browser_role_name(&database).unwrap();
    let (can_login, comment): (bool, Option<String>) = sqlx::query_as(
        "SELECT rolcanlogin, shobj_description(oid, 'pg_authid') FROM pg_roles WHERE rolname = $1",
    )
    .bind(&role)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(!can_login);
    assert!(comment.is_none());
    let info = RoleInfo { comment, can_login, elevated: false };
    assert_eq!(
        sqldoor::decide(&role, &database, Some(&info), "127.0.0.1".parse().unwrap()),
        Err(Deny::NotReader)
    );

    let read = sqlread::read_schema(server.schema());
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET TRANSACTION READ ONLY").execute(&mut *tx).await.unwrap();
    sqlx::query(&format!("SET LOCAL ROLE {}", quote_ident(&role))).execute(&mut *tx).await.unwrap();
    sqlx::query(&format!("SET LOCAL search_path = {}", quote_ident(&read)))
        .execute(&mut *tx)
        .await
        .unwrap();
    let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM deals").fetch_one(&mut *tx).await.unwrap();
    assert!(seen > 0, "the role cannot read the view");
    drop(tx);

    let mut tx = pool.begin().await.unwrap();
    sqlx::query(&format!("SET LOCAL ROLE {}", quote_ident(&role))).execute(&mut *tx).await.unwrap();
    let denied = sqlx::query(&format!("SELECT id FROM {}.documents LIMIT 1", quote_ident(server.schema())))
        .fetch_one(&mut *tx)
        .await
        .unwrap_err();
    assert_eq!(denied.as_database_error().unwrap().code().as_deref(), Some("42501"), "{denied}");
    drop(tx);

    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET TRANSACTION READ ONLY").execute(&mut *tx).await.unwrap();
    sqlx::query(&format!("SET LOCAL ROLE {}", quote_ident(&role))).execute(&mut *tx).await.unwrap();
    let write = sqlx::query(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) VALUES ('deals', 'no', 'p', '{}', 1)",
    )
    .execute(&mut *tx)
    .await
    .unwrap_err();
    let write_code = write.as_database_error().and_then(|db| db.code().map(|code| code.into_owned()));
    assert!(
        matches!(write_code.as_deref(), Some("25006") | Some("42501")),
        "{write}"
    );

    {
        let _reset = EnvReset(&[
            "VITRAL_DATA_BROWSER_STATEMENT_MS",
            "VITRAL_DATA_BROWSER_TEST_SLEEP_MS",
        ]);
        unsafe {
            std::env::set_var("VITRAL_DATA_BROWSER_STATEMENT_MS", "200");
            std::env::set_var("VITRAL_DATA_BROWSER_TEST_SLEEP_MS", "2000");
        }
        let (status, timed, _) = post(&http, &rows_url, &json!({"limit": 50})).await;
        assert_eq!(status, 504, "{timed}");
        assert_eq!(code(&timed), "query_timeout");
        let (status, counted, _) = post(
            &http,
            &format!("{base}/admin/data/tables/deals/count"),
            &json!({"mode": "exact"}),
        )
        .await;
        assert_eq!(status, 200, "{counted}");
        assert!(counted["value"].is_null(), "{counted}");
        assert_eq!(counted["exact"], false);
        assert_eq!(counted["capped"], false);
    }

    // Exclusive `LOCK TABLE`: the page SELECT asks for AccessShareLock, waits and fails on
    // `lock_timeout` (55P03, 1 s), not on `statement_timeout` (5 s). Both are 504.
    {
        let mut hold = pool.begin().await.unwrap();
        sqlx::query("LOCK TABLE documents IN ACCESS EXCLUSIVE MODE")
            .execute(&mut *hold)
            .await
            .unwrap();
        let started = std::time::Instant::now();
        let (status, locked, _) = post(&http, &rows_url, &json!({"limit": 50})).await;
        let elapsed = started.elapsed();
        hold.rollback().await.unwrap();
        assert_eq!(status, 504, "{locked} after {elapsed:?}");
        assert_eq!(code(&locked), "query_timeout");
        assert!(
            elapsed >= Duration::from_millis(500) && elapsed < Duration::from_secs(4),
            "it was not the 1 s lock_timeout: {elapsed:?} {locked}"
        );
    }

    server.shutdown().await;
}

#[tokio::test]
async fn undeclared_table_fails_on_lock_timeout() {
    let _guard = lock().lock().await;
    init();
    let server = TestServer::start(&dir(), false).await.unwrap();
    let base = http_base(&server);
    let http = client();
    let pool = server.pool();

    // `ensure_browser` creates the keys view over `documents` without `lock_timeout`.
    // The first request caches it; the lock below only covers the `EXISTS`.
    let (status, catalog, _) = get(&http, &format!("{base}/admin/data/tables")).await;
    assert_eq!(status, 200, "{catalog}");

    // Exclusive `LOCK TABLE`: the `EXISTS` for a table without `defineTable` asks for AccessShareLock,
    // waits and fails on `lock_timeout` (55P03, 1 s), not on `statement_timeout` (5 s).
    let mut hold = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE documents IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *hold)
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let (status, locked, _) = post(
        &http,
        &format!("{base}/admin/data/tables/notes/rows"),
        &json!({"limit": 50}),
    )
    .await;
    let elapsed = started.elapsed();
    hold.rollback().await.unwrap();
    assert_eq!(status, 504, "{locked} after {elapsed:?}");
    assert_eq!(code(&locked), "query_timeout");
    assert!(
        elapsed >= Duration::from_millis(500) && elapsed < Duration::from_secs(4),
        "it was not the 1 s lock_timeout: {elapsed:?} {locked}"
    );

    server.shutdown().await;
}

fn ids_of(page: &Value) -> Vec<String> {
    page["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn default_page_plan_uses_index() {
    let _guard = lock().lock().await;
    init();
    let server = TestServer::start(&dir(), false).await.unwrap();
    let base = http_base(&server);
    let http = client();
    let pool = server.pool();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET LOCAL statement_timeout = '180s'").execute(&mut *tx).await.unwrap();
    sqlx::query(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) \
         SELECT 'bulk', 'r' || lpad(g::text, 6, '0'), 't', \
           jsonb_build_object('id', 'r' || lpad(g::text, 6, '0'), 'tenantId', 't'), 1 \
         FROM generate_series(1, 100001) g",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();
    sqlx::query("ANALYZE documents").execute(pool).await.unwrap();

    let (status, page, _) = post(
        &http,
        &format!("{base}/admin/data/tables/bulk/rows"),
        &json!({"limit": 100}),
    )
    .await;
    assert_eq!(status, 200, "{page}");
    assert_eq!(page["rows"].as_array().unwrap().len(), 100);
    assert!(page["nextCursor"].is_string(), "{page}");

    let (status, count, _) = post(
        &http,
        &format!("{base}/admin/data/tables/bulk/count"),
        &json!({"mode": "exact"}),
    )
    .await;
    assert_eq!(status, 200, "{count}");
    assert_eq!(count["value"], 100_000);
    assert_eq!(count["exact"], true);
    assert_eq!(count["capped"], true);
    let (status, estimate, _) = post(
        &http,
        &format!("{base}/admin/data/tables/bulk/count"),
        &json!({"mode": "estimate"}),
    )
    .await;
    assert_eq!(status, 200, "{estimate}");
    assert!(estimate["value"].as_u64().unwrap() > 10_000, "{estimate}");
    assert_eq!(estimate["exact"], false);
    assert_eq!(estimate["capped"], false);

    let database: String = sqlx::query_scalar("SELECT current_database()::text").fetch_one(pool).await.unwrap();
    let role = sqlread::browser_role_name(&database).unwrap();
    let query = databrowse::id_keyset_sql(server.schema(), "bulk", None, None, Dir::Asc, 100).unwrap();
    assert!(!query.sql.to_lowercase().contains("documents"), "{}", query.sql);
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SET TRANSACTION READ ONLY").execute(&mut *tx).await.unwrap();
    sqlx::query(&format!("SET LOCAL ROLE {}", quote_ident(&role))).execute(&mut *tx).await.unwrap();
    let plan = explain_text(&mut tx, &query).await;
    assert!(
        plan.contains("Index Scan") || plan.contains("Index Only Scan"),
        "the id page does not use the index:\n{plan}"
    );
    assert!(
        plan.contains("documents_pkey") || plan.contains("documents_tenant_id"),
        "the index is not the documents index:\n{plan}"
    );
    assert!(!plan.contains("Seq Scan"), "the id page does a Seq Scan:\n{plan}");

    // The page's second query: `id = ANY($1)` over the view with `security_barrier`.
    // `=` and `= ANY` on `text` are leakproof, so Postgres pushes them inside the view.
    // The `documents` key is `(table_name, id)` and `ANALYZE` already ran: the plan uses
    // `documents_pkey`.
    let read = sqlread::read_schema(server.schema());
    let (views, _) = sqlread::plan_views(server.schema(), &read, &std::collections::BTreeMap::new());
    let documents = views.iter().find(|view| view.name == sqlread::ALL_VIEW).expect("_documents");
    let view = databrowse::view_meta_undeclared("bulk", &read, documents, "bulk");
    let ids = ids_of(&page);
    let fetch = databrowse::build_ids_fetch(&view, &databrowse::RowsRequest::default(), &ids).unwrap();
    assert!(fetch.sql.contains("= ANY("), "{}", fetch.sql);
    assert!(fetch.sql.contains("_documents"), "{}", fetch.sql);
    assert!(!fetch.sql.contains(sqlread::BROWSER_KEYS_VIEW), "{}", fetch.sql);
    let cell_plan = explain_text(&mut tx, &fetch).await;
    assert!(
        cell_plan.contains("Index Scan")
            || cell_plan.contains("Index Only Scan")
            || cell_plan.contains("Bitmap Index Scan"),
        "the cell read does not use an index:\n{cell_plan}"
    );
    assert!(
        cell_plan.contains("documents_pkey"),
        "the cell read does not use documents_pkey:\n{cell_plan}"
    );
    server.shutdown().await;
}

async fn explain_text(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, query: &databrowse::BuiltQuery) -> String {
    let sql = format!("EXPLAIN (FORMAT TEXT) {}", query.sql);
    let mut explain = sqlx::query(&sql);
    for param in &query.params {
        explain = match param {
            databrowse::Param::Text(value) => explain.bind(value),
            databrowse::Param::Numeric(value) => explain.bind(value),
            databrowse::Param::Bool(value) => explain.bind(*value),
            databrowse::Param::TextArray(value) => explain.bind(value),
            databrowse::Param::NumericArray(value) => explain.bind(value),
        };
    }
    let lines: Vec<String> = explain
        .fetch_all(&mut **tx)
        .await
        .unwrap()
        .into_iter()
        .map(|row| sqlx::Row::try_get(&row, 0).unwrap())
        .collect();
    lines.join("\n")
}

#[tokio::test]
async fn browser_role_works_for_non_superuser_createrole_engine() {
    let _guard = lock().lock().await;
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL is required");
    let admin = vitral::db::admin_pool(&url).await.expect("DATABASE_URL is not a superuser");
    let suffix = ulid::Ulid::new().to_string().to_ascii_lowercase();
    let dbname = format!("b{}", &suffix[..20]);
    let engine_name = format!("e{}", &suffix[..20]);
    let password = format!("pw{}", &suffix[..20]);
    let outcome = createrole_engine(&admin, &url, &dbname, &engine_name, &password).await;
    cleanup_engine_role(&admin, &dbname, &engine_name).await;
    outcome.unwrap();
}

async fn cleanup_engine_role(admin: &PgPool, dbname: &str, engine_name: &str) {
    let browser = format!("{dbname}_vitral_browser");
    let _ = sqlx::query(&format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", quote_ident(dbname)))
        .execute(admin)
        .await;
    let _ = sqlx::query(&format!("DROP ROLE IF EXISTS {}", quote_ident(&browser)))
        .execute(admin)
        .await;
    let _ = sqlx::query(&format!("DROP ROLE IF EXISTS {}", quote_ident(engine_name)))
        .execute(admin)
        .await;
}

async fn createrole_engine(admin: &PgPool, url: &str, dbname: &str, engine_name: &str, password: &str) -> Result<(), String> {
    cleanup_engine_role(admin, dbname, engine_name).await;
    sqlx::query(&format!(
        "CREATE ROLE {} LOGIN CREATEROLE NOINHERIT NOSUPERUSER NOCREATEDB NOREPLICATION NOBYPASSRLS PASSWORD {}",
        quote_ident(engine_name),
        quote_literal(password),
    ))
    .execute(admin)
    .await
    .map_err(|err| err.to_string())?;
    let group: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'vitral_engine')")
        .fetch_one(admin)
        .await
        .map_err(|err| err.to_string())?;
    if group {
        sqlx::query(&format!(
            "GRANT vitral_engine TO {} WITH INHERIT TRUE, SET FALSE",
            quote_ident(engine_name)
        ))
        .execute(admin)
        .await
        .map_err(|err| err.to_string())?;
    }
    sqlx::query(&format!(
        "CREATE DATABASE {} OWNER {}",
        quote_ident(dbname),
        quote_ident(engine_name)
    ))
    .execute(admin)
    .await
    .map_err(|err| err.to_string())?;

    let opts = PgConnectOptions::from_str(url)
        .map_err(|err| err.to_string())?
        .username(engine_name)
        .password(password)
        .database(dbname);
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect_with(opts)
        .await
        .map_err(|err| err.to_string())?;
    vitral::db::apply_schema(&pool).await?;
    let (is_super, create_role, inherit): (bool, bool, bool) = sqlx::query_as(
        "SELECT rolsuper, rolcreaterole, rolinherit FROM pg_roles WHERE rolname = current_user",
    )
    .fetch_one(&pool)
    .await
    .map_err(|err| err.to_string())?;
    if is_super || !create_role || inherit {
        return Err(format!("the role does not match the non-superuser CREATEROLE role: super={is_super} createrole={create_role} inherit={inherit}"));
    }
    sqlx::query(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) \
         VALUES ('appnotes', 'n1', 't', '{\"id\":\"n1\",\"tenantId\":\"t\",\"text\":\"hello\"}', 1)",
    )
    .execute(&pool)
    .await
    .map_err(|err| err.to_string())?;

    let registry = vitral::registry::Registry::default();
    let browser = sqlread::ensure_browser(&pool, &registry).await?;
    // Second time: the role already exists. `ALTER ROLE … NOLOGIN` and the grants, without being superuser.
    let again = sqlread::ensure_browser(&pool, &registry).await?;
    if again != browser {
        return Err(format!("ensure_browser was not idempotent: {browser:?} vs {again:?}"));
    }
    let can_set: bool = sqlx::query_scalar("SELECT pg_has_role(current_user, $1, 'SET')")
        .bind(&browser.role)
        .fetch_one(&pool)
        .await
        .map_err(|err| err.to_string())?;
    if !can_set {
        return Err("GRANT ... SET TRUE did not allow SET ROLE for the CREATEROLE engine".into());
    }
    let page = databrowse::query_rows(
        &pool,
        &registry,
        "appnotes",
        &databrowse::RowsRequest::default(),
    )
    .await
    .map_err(|err| format!("{err:?}"))?;
    if page.rows.len() != 1 || page.rows[0].id != "n1" {
        return Err(format!("the page did not come back through SET ROLE: {page:?}"));
    }

    let mut tx = pool.begin().await.map_err(|err| err.to_string())?;
    sqlx::query(&format!("SET LOCAL ROLE {}", quote_ident(&browser.role)))
        .execute(&mut *tx)
        .await
        .map_err(|err| format!("SET LOCAL ROLE failed: {err}"))?;
    let denied = sqlx::query("SELECT id FROM documents LIMIT 1").fetch_one(&mut *tx).await;
    let Err(err) = denied else {
        return Err("the browser role could read documents".into());
    };
    let code = err.as_database_error().and_then(|db| db.code().map(|c| c.to_string()));
    if code.as_deref() != Some("42501") {
        return Err(format!("expected 42501 and got {code:?}: {err}"));
    }
    drop(tx);
    pool.close().await;
    Ok(())
}

/// `version` goes up with a real mutation and the browser role still has no `SELECT` on `documents`.
/// Runs in CI (Postgres 17 + pgvector). No worker is needed: the mutation is synchronous.
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn version_rises_with_mutation_and_role_cannot_read_documents() {
    let _guard = lock().lock().await;
    init();
    let server = TestServer::start(&dir(), false).await.unwrap();
    let base = http_base(&server);
    let http = client();
    let pool = server.pool();

    let ws = WsClient::connect(&server.url).await.unwrap();
    let created = ws
        .mutate(
            "a",
            "addDeal",
            json!({
                "tenantId": "acme",
                "doc": {
                    "title": "before",
                    "amount": 1,
                    "won": false,
                    "stage": "open",
                    "meta": { "source": "w2" }
                }
            }),
        )
        .await
        .unwrap();
    assert_eq!(created["type"], "mutation_ok", "{created}");
    let id = created["result"]["id"].as_str().unwrap();

    let (status, row, _) = get(&http, &format!("{base}/admin/data/tables/deals/rows/{id}")).await;
    assert_eq!(status, 200, "{row}");
    assert_eq!(row["version"], 1);
    assert_eq!(row["values"]["title"], "before");

    let patched = ws
        .mutate("b", "patchDeal", json!({ "id": id, "title": "after" }))
        .await
        .unwrap();
    assert_eq!(patched["type"], "mutation_ok", "{patched}");

    let (status, row, _) = get(&http, &format!("{base}/admin/data/tables/deals/rows/{id}")).await;
    assert_eq!(status, 200, "{row}");
    assert_eq!(row["version"], 2);
    assert_eq!(row["values"]["title"], "after");
    let stored: i64 = sqlx::query_scalar("SELECT version FROM documents WHERE table_name = 'deals' AND id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(stored, 2);

    sqlx::query(
        "INSERT INTO documents (table_name, id, tenant_id, data, version) VALUES \
         ('_authSessions', 's1', 'acme', '{\"id\":\"s1\",\"tenantId\":\"acme\"}', 1), \
         ('members', 'm1', 'acme', '{\"id\":\"m1\",\"tenantId\":\"acme\",\"userId\":\"u\"}', 4), \
         ('notes', 'n1', 'acme', '{\"id\":\"n1\",\"tenantId\":\"acme\",\"text\":\"hello\"}', 1)",
    )
    .execute(pool)
    .await
    .unwrap();

    let (status, catalog, _) = get(&http, &format!("{base}/admin/data/tables")).await;
    assert_eq!(status, 200, "{catalog}");
    assert_eq!(catalog["capabilities"]["writes"], false);
    assert_eq!(catalog["capabilities"]["writeOps"], json!([]));
    assert_eq!(catalog["capabilities"]["version"], true);
    let tables = catalog["tables"].as_array().unwrap();
    assert!(tables.iter().all(|table| !table["name"].as_str().unwrap().starts_with(HIDDEN_TABLE_PREFIX)));
    for name in ["deals", "notes"] {
        let table = tables.iter().find(|table| table["name"] == name).unwrap();
        assert_eq!(table["access"], "normal", "{name}");
    }
    let documents = tables.iter().find(|table| table["name"] == "_documents").unwrap();
    assert_eq!(documents["access"], "read_only");
    let skipped = catalog["skipped"].as_array().unwrap();
    assert!(skipped.iter().all(|note| {
        let text = note.as_str().unwrap();
        let head = text.split_once(": ").map(|(head, _)| head).unwrap_or(text);
        !head.starts_with(HIDDEN_TABLE_PREFIX)
    }));
    let members = tables.iter().find(|table| table["name"] == "members").unwrap();
    assert_eq!(members["access"], "read_only");
    assert_eq!(members["declared"], false);

    let (status, member_row, _) = get(&http, &format!("{base}/admin/data/tables/members/rows/m1")).await;
    assert_eq!(status, 200, "{member_row}");
    assert_eq!(member_row["version"], 4);

    let (status, hidden_row, _) = get(&http, &format!("{base}/admin/data/tables/_authSessions/rows/s1")).await;
    assert_eq!(status, 404, "{hidden_row}");
    assert_eq!(code(&hidden_row), "unknown_table");
    let (status, hidden_page, _) = post(
        &http,
        &format!("{base}/admin/data/tables/_authSessions/rows"),
        &json!({ "limit": 50 }),
    )
    .await;
    assert_eq!(status, 404, "{hidden_page}");
    assert_eq!(code(&hidden_page), "unknown_table");
    let (status, hidden_count, _) = post(
        &http,
        &format!("{base}/admin/data/tables/_authSessions/count"),
        &json!({ "mode": "exact" }),
    )
    .await;
    assert_eq!(status, 404, "{hidden_count}");
    assert_eq!(code(&hidden_count), "unknown_table");

    let docs_url = format!("{base}/admin/data/tables/_documents/rows");
    let mut cursor: Option<String> = None;
    let mut seen: Vec<(String, String)> = Vec::new();
    for _ in 0..8 {
        let mut body = json!({
            "limit": 500,
            "columns": ["table", "id"],
            "sort": {"column": "id", "dir": "asc"}
        });
        if let Some(next) = &cursor {
            body["cursor"] = json!(next);
        }
        let (status, page, _) = post(&http, &docs_url, &body).await;
        assert_eq!(status, 200, "{page}");
        for row in page["rows"].as_array().unwrap() {
            let table = cell(&page, row, "table").as_str().unwrap().to_string();
            let row_id = cell(&page, row, "id").as_str().unwrap().to_string();
            assert!(!table.starts_with(HIDDEN_TABLE_PREFIX), "{table} {row_id}");
            seen.push((table, row_id));
        }
        match page["nextCursor"].as_str() {
            Some(next) => cursor = Some(next.to_string()),
            None => {
                cursor = None;
                break;
            }
        }
    }
    assert!(cursor.is_none(), "the _documents cursor did not finish");
    assert!(seen.iter().any(|(table, row_id)| table == "deals" && row_id == id), "{seen:?}");
    assert!(seen.iter().any(|(table, row_id)| table == "notes" && row_id == "n1"), "{seen:?}");
    assert!(seen.iter().any(|(table, row_id)| table == "members" && row_id == "m1"), "{seen:?}");
    assert!(!seen.iter().any(|(table, _)| table == "_authSessions"), "{seen:?}");

    let (status, filtered, _) = post(
        &http,
        &docs_url,
        &json!({
            "limit": 500,
            "columns": ["table", "id"],
            "filters": [{ "column": "table", "op": "eq", "value": "_authSessions" }]
        }),
    )
    .await;
    assert_eq!(status, 200, "{filtered}");
    assert!(filtered["rows"].as_array().unwrap().is_empty(), "{filtered}");

    let hidden_rows: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM documents WHERE starts_with(table_name, $1)",
    )
    .bind(HIDDEN_TABLE_PREFIX)
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(hidden_rows >= 1, "{hidden_rows}");
    let visible_rows: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM documents WHERE NOT starts_with(table_name, $1)",
    )
    .bind(HIDDEN_TABLE_PREFIX)
    .fetch_one(pool)
    .await
    .unwrap();
    let (status, count, _) = post(
        &http,
        &format!("{base}/admin/data/tables/_documents/count"),
        &json!({ "mode": "exact" }),
    )
    .await;
    assert_eq!(status, 200, "{count}");
    assert_eq!(count["exact"], true);
    assert_eq!(count["value"].as_i64(), Some(visible_rows), "{count}");

    let (status, filtered_count, _) = post(
        &http,
        &format!("{base}/admin/data/tables/_documents/count"),
        &json!({
            "mode": "exact",
            "filters": [{ "column": "table", "op": "eq", "value": "_authSessions" }]
        }),
    )
    .await;
    assert_eq!(status, 200, "{filtered_count}");
    assert_eq!(filtered_count["exact"], true);
    assert_eq!(filtered_count["value"].as_i64(), Some(0), "{filtered_count}");

    let (status, hidden_get, _) = get(&http, &format!("{base}/admin/data/tables/_documents/rows/s1")).await;
    assert_eq!(status, 404, "{hidden_get}");
    assert_eq!(code(&hidden_get), "row_not_found");
    let (status, note_get, _) = get(&http, &format!("{base}/admin/data/tables/_documents/rows/n1")).await;
    assert_eq!(status, 200, "{note_get}");
    assert_eq!(note_get["id"], "n1");

    let schema = server.schema();
    let documents = format!("{}.{}", quote_ident(schema), quote_ident("documents"));
    let keys = format!(
        "{}.{}",
        quote_ident(schema),
        quote_ident(sqlread::BROWSER_KEYS_VIEW)
    );
    let database: String = sqlx::query_scalar("SELECT current_database()::text")
        .fetch_one(pool)
        .await
        .unwrap();
    let role = sqlread::browser_role_name(&database).unwrap();
    let can_docs: bool = sqlx::query_scalar("SELECT has_table_privilege($1, $2, 'SELECT')")
        .bind(&role)
        .bind(&documents)
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(!can_docs, "the role must not be able to read documents");
    let can_keys: bool = sqlx::query_scalar("SELECT has_table_privilege($1, $2, 'SELECT')")
        .bind(&role)
        .bind(&keys)
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(can_keys);
    let can_version: bool = sqlx::query_scalar("SELECT has_column_privilege($1, $2, 'version', 'SELECT')")
        .bind(&role)
        .bind(&keys)
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(can_version);
    let can_data: bool = sqlx::query_scalar("SELECT has_column_privilege($1, $2, 'data', 'SELECT')")
        .bind(&role)
        .bind(&documents)
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(!can_data);

    let columns: Vec<String> = sqlx::query_scalar(
        "SELECT column_name FROM information_schema.columns \
         WHERE table_schema = $2 AND table_name = $1 \
         ORDER BY ordinal_position",
    )
    .bind(sqlread::BROWSER_KEYS_VIEW)
    .bind(schema)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(columns, vec!["table_name", "id", "tenant_id", "version"]);

    let mut tx = pool.begin().await.unwrap();
    sqlx::query(&format!("SET LOCAL ROLE {}", quote_ident(&role)))
        .execute(&mut *tx)
        .await
        .unwrap();
    let seen: i64 = sqlx::query_scalar(&format!(
        "SELECT version FROM {keys} WHERE table_name = 'deals' AND id = $1"
    ))
    .bind(id)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert_eq!(seen, 2);
    let denied = sqlx::query(&format!("SELECT data FROM {documents} LIMIT 1"))
        .fetch_one(&mut *tx)
        .await
        .unwrap_err();
    assert_eq!(
        denied.as_database_error().unwrap().code().as_deref(),
        Some("42501"),
        "{denied}"
    );
}
