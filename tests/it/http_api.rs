use std::time::Duration;

use vitral::apikeys::{self, AuthError};
use vitral::harness::{self, TestServer, WsClient};
use vitral::limits::MAX_API_BODY_BYTES;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

fn titles(result: &Value) -> Vec<String> {
    result
        .as_array()
        .unwrap_or(&Vec::new())
        .iter()
        .filter_map(|doc| doc.get("title").and_then(Value::as_str).map(str::to_string))
        .collect()
}

fn http_base(ws_url: &str) -> String {
    ws_url
        .replacen("ws://", "http://", 1)
        .trim_end_matches('/')
        .to_string()
}

fn host_port(ws_url: &str) -> String {
    ws_url
        .trim_start_matches("ws://")
        .trim_end_matches('/')
        .to_string()
}

fn sha256_hex(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn flip_token(token: &str) -> String {
    let mut chars: Vec<char> = token.chars().collect();
    let last = chars.last_mut().unwrap();
    *last = if *last == 'a' { 'b' } else { 'a' };
    chars.into_iter().collect()
}

struct ApiRes {
    status: u16,
    headers: reqwest::header::HeaderMap,
    body: Value,
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap()
}

async fn call(
    http: &reqwest::Client,
    base: &str,
    path: &str,
    key: Option<&str>,
    body: Value,
    extra: &[(&str, &str)],
) -> ApiRes {
    let mut req = http
        .post(format!("{base}{path}"))
        .header("content-type", "application/json")
        .body(body.to_string());
    if let Some(key) = key {
        req = req.header("authorization", format!("Bearer {key}"));
    }
    for (name, value) in extra {
        req = req.header(*name, *value);
    }
    let response = req.send().await.unwrap();
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let text = response.text().await.unwrap();
    let body = serde_json::from_str(&text).unwrap_or(Value::Null);
    ApiRes {
        status,
        headers,
        body,
    }
}

fn assert_no_cors(headers: &reqwest::header::HeaderMap) {
    for name in headers.keys() {
        let lower = name.as_str().to_ascii_lowercase();
        assert!(
            !lower.starts_with("access-control-allow"),
            "unexpected cors header: {name}"
        );
    }
}

fn assert_error(res: &ApiRes, status: u16, message: &str) {
    assert_eq!(res.status, status, "{}", res.body);
    assert_eq!(res.body["status"], "error", "{}", res.body);
    assert_eq!(res.body["errorMessage"], message, "{}", res.body);
    assert_eq!(res.body["logLines"], json!([]), "{}", res.body);
    assert!(res.body.get("errorData").is_none(), "{}", res.body);
    assert_no_cors(&res.headers);
}

async fn raw_exchange(addr: &str, request: &str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut buf = vec![0u8; 8192];
    let n = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut buf))
        .await
        .expect("the server did not respond without reading the body")
        .unwrap();
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

#[tokio::test]
async fn without_key_body_is_not_read_and_browser_gets_403() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let base = http_base(&server.url);
    let addr = host_port(&server.url);
    let http = client();
    let issued = apikeys::create(server.pool(), "ci").await.unwrap();

    let missing = call(
        &http,
        &base,
        "/api/query",
        None,
        json!({"path": "listTasks"}),
        &[],
    )
    .await;
    let malformed = call(
        &http,
        &base,
        "/api/mutation",
        Some("vtk_not-a-key"),
        json!({"this": "is not valid json"}),
        &[],
    )
    .await;
    let broken_json = raw_exchange(
        &addr,
        "POST /api/query HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: 1\r\nConnection: close\r\n\r\n{",
    )
    .await;
    assert!(
        broken_json.contains(" 401 "),
        "without a key the body is not parsed: {broken_json}"
    );
    assert!(broken_json.contains("invalid key"), "{broken_json}");

    let other_header = call(
        &http,
        &base,
        "/api/query",
        None,
        json!({"path": "listTasks", "args": {"tenantId": "A"}, "format": "json"}),
        &[("vitral-key", issued.plaintext.as_str())],
    )
    .await;

    let mismatched_key = flip_token(&issued.plaintext);
    let mismatched = call(
        &http,
        &base,
        "/api/query",
        Some(&mismatched_key),
        json!({"path": "listTasks", "args": {"tenantId": "A"}}),
        &[],
    )
    .await;

    apikeys::revoke(server.pool(), "ci").await.unwrap();
    let revoked = call(
        &http,
        &base,
        "/api/query",
        Some(&issued.plaintext),
        json!({"path": "listTasks", "args": {"tenantId": "A"}, "format": "json"}),
        &[],
    )
    .await;

    assert_error(&missing, 401, "invalid key");
    assert_error(&malformed, 401, "invalid key");
    assert_error(&other_header, 401, "invalid key");
    assert_error(&mismatched, 401, "invalid key");
    assert_error(&revoked, 401, "invalid key");
    assert!(!missing.body.to_string().contains(&issued.plaintext));
    assert!(!revoked.body.to_string().contains(&issued.plaintext));

    let fresh = apikeys::create(server.pool(), "ci").await.unwrap();
    let origin = call(
        &http,
        &base,
        "/api/query",
        Some(&fresh.plaintext),
        json!({"path": "listTasks", "args": {"tenantId": "A"}, "format": "json"}),
        &[("origin", "https://example.test")],
    )
    .await;
    assert_error(&origin, 403, "browser request");

    let cors_mode = call(
        &http,
        &base,
        "/api/mutation",
        Some(&fresh.plaintext),
        json!({"path": "addTask", "args": {"tenantId": "A", "title": "x"}}),
        &[("sec-fetch-mode", "cors")],
    )
    .await;
    assert_error(&cors_mode, 403, "browser request");

    let navigate = call(
        &http,
        &base,
        "/api/query",
        Some(&fresh.plaintext),
        json!({}),
        &[("sec-fetch-mode", "navigate")],
    )
    .await;
    assert_error(&navigate, 403, "browser request");

    let cross_site = call(
        &http,
        &base,
        "/api/query",
        Some(&fresh.plaintext),
        json!({}),
        &[("sec-fetch-site", "cross-site")],
    )
    .await;
    assert_error(&cross_site, 403, "browser request");

    let options = http
        .request(reqwest::Method::OPTIONS, format!("{base}/api/query"))
        .header("origin", "https://example.test")
        .header("access-control-request-method", "POST")
        .send()
        .await
        .unwrap();
    let options_status = options.status().as_u16();
    let options_headers = options.headers().clone();
    let options_body: Value = serde_json::from_str(&options.text().await.unwrap()).unwrap();
    assert_eq!(options_status, 403);
    assert_eq!(options_body["errorMessage"], "browser request");
    assert_no_cors(&options_headers);

    let huge = format!(
        "POST /api/query HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        fresh.plaintext,
        MAX_API_BODY_BYTES + 1
    );
    let too_big = raw_exchange(&addr, &huge).await;
    assert!(too_big.contains(" 413 "), "{too_big}");
    assert!(too_big.contains("the body exceeds the limit"), "{too_big}");
    assert!(
        !too_big
            .to_ascii_lowercase()
            .contains("access-control-allow")
    );
    assert!(!too_big.contains(&fresh.plaintext));

    let huge_anon = format!(
        "POST /api/query HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        MAX_API_BODY_BYTES + 1
    );
    let anon_huge = raw_exchange(&addr, &huge_anon).await;
    assert!(
        anon_huge.contains(" 401 "),
        "without a key, a large body does not reach 413: {anon_huge}"
    );

    server.shutdown().await;
}

#[tokio::test]
async fn query_and_mutation_with_key_and_websocket_still_works() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let base = http_base(&server.url);
    let http = client();
    let issued = apikeys::create(server.pool(), "app").await.unwrap();
    assert!(issued.plaintext.starts_with(&issued.prefix));
    assert_eq!(issued.plaintext.len(), 4 + 64);
    assert!(issued.prefix.starts_with("vtk_"));

    let bad_json = call(
        &http,
        &base,
        "/api/query",
        Some(&issued.plaintext),
        Value::String("not-an-object".into()),
        &[],
    )
    .await;
    // Value::String serializes as a JSON string, which is not an object.
    assert_eq!(bad_json.status, 400, "{}", bad_json.body);

    let not_json = http
        .post(format!("{base}/api/query"))
        .header("authorization", format!("Bearer {}", issued.plaintext))
        .header("content-type", "application/json")
        .body("{")
        .send()
        .await
        .unwrap();
    let not_json_status = not_json.status().as_u16();
    let not_json_body: Value = serde_json::from_str(&not_json.text().await.unwrap()).unwrap();
    assert_eq!(not_json_status, 400);
    assert_eq!(not_json_body["errorMessage"], "invalid json");

    let missing_path = call(
        &http,
        &base,
        "/api/query",
        Some(&issued.plaintext),
        json!({"args": {}, "format": "json"}),
        &[],
    )
    .await;
    assert_error(&missing_path, 400, "path is required");

    let unknown = call(
        &http,
        &base,
        "/api/query",
        Some(&issued.plaintext),
        json!({"path": "noHay", "args": {}, "format": "json"}),
        &[],
    )
    .await;
    assert_eq!(unknown.status, 404, "{}", unknown.body);
    assert_eq!(unknown.body["status"], "error");
    assert!(
        unknown.body["errorMessage"]
            .as_str()
            .unwrap()
            .contains("noHay"),
        "{}",
        unknown.body
    );

    let wrong_kind = call(
        &http,
        &base,
        "/api/query",
        Some(&issued.plaintext),
        json!({"path": "addTask", "args": {"tenantId": "A", "title": "x"}, "format": "json"}),
        &[],
    )
    .await;
    assert_error(&wrong_kind, 400, "is not a query");

    let wrong_mutation = call(
        &http,
        &base,
        "/api/mutation",
        Some(&issued.plaintext),
        json!({"path": "listTasks", "args": {"tenantId": "A"}, "format": "json"}),
        &[],
    )
    .await;
    assert_error(&wrong_mutation, 400, "it is not a mutation");

    let bad_args = call(
        &http,
        &base,
        "/api/mutation",
        Some(&issued.plaintext),
        json!({"path": "addTask", "args": {"tenantId": "A"}, "format": "json"}),
        &[],
    )
    .await;
    assert_eq!(bad_args.status, 400, "{}", bad_args.body);
    assert_eq!(bad_args.body["status"], "error");
    assert!(
        bad_args.body["errorMessage"]
            .as_str()
            .unwrap()
            .contains("argument title is required"),
        "{}",
        bad_args.body
    );
    assert_eq!(bad_args.body["logLines"], json!([]));

    let created = call(
        &http,
        &base,
        "/api/mutation",
        Some(&issued.plaintext),
        json!({
            "path": "addTask",
            "args": {"tenantId": "A", "title": "From HTTP"},
            "format": "json"
        }),
        &[],
    )
    .await;
    assert_eq!(created.status, 200, "{}", created.body);
    assert_eq!(created.body["status"], "success", "{}", created.body);
    assert!(created.body["value"]["id"].is_string(), "{}", created.body);
    assert!(created.body["commit"].is_number(), "{}", created.body);
    assert_eq!(created.body["logLines"], json!([]));
    assert_no_cors(&created.headers);

    let listed = call(
        &http,
        &base,
        "/api/query",
        Some(&issued.plaintext),
        json!({"path": "listTasks", "args": {"tenantId": "A"}, "format": "json"}),
        &[("sec-fetch-site", "none")],
    )
    .await;
    assert_eq!(listed.status, 200, "{}", listed.body);
    assert!(titles(&listed.body["value"]).contains(&"From HTTP".to_string()));
    assert!(listed.body["commit"].is_number(), "{}", listed.body);

    let ws = WsClient::connect(&server.url).await.unwrap();
    let live = ws
        .subscribe("c1", "listTasks", json!({"tenantId": "A"}))
        .await
        .unwrap();
    assert_eq!(live["type"], "result", "{live}");
    assert!(titles(&live["result"]).contains(&"From HTTP".to_string()));

    let used: bool =
        sqlx::query_scalar("SELECT last_used_at IS NOT NULL FROM api_keys WHERE id = $1")
            .bind(&issued.id)
            .fetch_one(server.pool())
            .await
            .unwrap();
    assert!(used);

    server.shutdown().await;
}

#[tokio::test]
async fn an_internal_action_is_not_callable_and_runs_nothing() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let base = http_base(&server.url);
    let http = client();
    let issued = apikeys::create(server.pool(), "jobs").await.unwrap();
    let before: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM jobs")
        .fetch_one(server.pool())
        .await
        .unwrap();
    let effects: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM effects")
        .fetch_one(server.pool())
        .await
        .unwrap();

    let res = call(
        &http,
        &base,
        "/api/action",
        Some(&issued.plaintext),
        json!({
            "path": "deliverPing",
            "args": {
                "tenantId": "A",
                "pingId": "p1",
                "url": "http://127.0.0.1:9/no",
                "failFirstAttempt": false
            },
            "format": "json",
            "idempotencyKey": "p1"
        }),
        &[],
    )
    .await;
    // `deliverPing` is an `internalAction`: for a client it does not exist, as for a query. Public
    // actions are covered by `action_dispatch`.
    assert_error(&res, 404, "function not registered: deliverPing");

    let after: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM jobs")
        .fetch_one(server.pool())
        .await
        .unwrap();
    let effects_after: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM effects")
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(before, after);
    assert_eq!(effects, effects_after);
    server.shutdown().await;
}

#[tokio::test]
async fn list_has_neither_text_nor_hash() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let issued = apikeys::create(server.pool(), "visible").await.unwrap();
    let debug = format!("{issued:?}");
    assert!(debug.contains("<redacted>"));
    assert!(!debug.contains(&issued.plaintext));
    assert!(!debug.contains("key_hash"));

    let row: (String, String, String, String, String) =
        sqlx::query_as("SELECT id, project, name, prefix, key_hash FROM api_keys WHERE id = $1")
            .bind(&issued.id)
            .fetch_one(server.pool())
            .await
            .unwrap();
    let (id, project, name, prefix, hash) = row;
    assert_eq!(id, issued.id);
    assert_eq!(name, "visible");
    assert_eq!(prefix, issued.prefix);
    assert_ne!(prefix, issued.plaintext);
    assert_eq!(hash, sha256_hex(&issued.plaintext));
    assert_ne!(hash, issued.plaintext);
    assert!(!project.is_empty());
    let stored = format!("{id}{project}{name}{prefix}{hash}");
    assert!(!stored.contains(&issued.plaintext));

    let listed = apikeys::list(server.pool()).await.unwrap();
    let dump = format!("{listed:?}");
    assert!(dump.contains("visible"));
    assert!(dump.contains(&issued.prefix));
    assert!(!dump.contains(&issued.plaintext));
    assert!(!dump.contains(&hash));
    assert!(!dump.contains("key_hash"));
    assert!(listed.iter().all(|key| key.revoked_at.is_none()));

    let again = apikeys::create(server.pool(), "visible").await.unwrap_err();
    assert_eq!(again, "an active key with that name already exists");
    assert!(!again.contains(&issued.plaintext));
    assert!(!again.contains(&hash));

    let revoked = apikeys::revoke(server.pool(), "visible").await.unwrap();
    assert!(revoked.revoked_at.is_some());
    let by_id = apikeys::revoke(server.pool(), &issued.id).await.unwrap();
    assert_eq!(by_id.revoked_at, revoked.revoked_at);

    assert!(matches!(
        apikeys::authenticate(server.pool(), &issued.plaintext).await,
        Err(AuthError::Unauthorized)
    ));

    let reused = apikeys::create(server.pool(), "visible").await.unwrap();
    assert_ne!(reused.id, issued.id);
    assert!(matches!(
        apikeys::authenticate(server.pool(), &reused.plaintext).await,
        Ok(None)
    ));
    let zeros = "vtk_0000000000000000000000000000000000000000000000000000000000000000";
    assert!(matches!(
        apikeys::authenticate(server.pool(), zeros).await,
        Err(AuthError::Unauthorized)
    ));

    let after = apikeys::list(server.pool()).await.unwrap();
    let dump = format!("{after:?}");
    assert!(!dump.contains(&issued.plaintext));
    assert!(!dump.contains(&reused.plaintext));
    assert!(!dump.contains(&hash));
    let reused_hash = sha256_hex(&reused.plaintext);
    assert!(!dump.contains(&reused_hash));

    server.shutdown().await;
}

#[tokio::test]
async fn sql_argument_is_400_and_database_failure_is_internal_error() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let base = http_base(&server.url);
    let http = client();
    let issued = apikeys::create(server.pool(), "sql").await.unwrap();

    let unexpected = call(
        &http,
        &base,
        "/api/query",
        Some(&issued.plaintext),
        json!({
            "path": "listTasks",
            "args": {"tenantId": "A", "sql": "select 1"},
            "format": "json"
        }),
        &[],
    )
    .await;
    assert_error(&unexpected, 400, "unexpected argument: sql");

    sqlx::query("DROP TABLE documents")
        .execute(server.pool())
        .await
        .unwrap();
    let bad_key = call(
        &http,
        &base,
        "/api/query",
        Some("vtk_not-a-key"),
        json!({"path": "listTasks", "args": {"tenantId": "A"}, "format": "json"}),
        &[],
    )
    .await;
    assert_error(&bad_key, 401, "invalid key");

    let broken = call(
        &http,
        &base,
        "/api/query",
        Some(&issued.plaintext),
        json!({"path": "listTasks", "args": {"tenantId": "A"}, "format": "json"}),
        &[],
    )
    .await;
    assert_error(&broken, 500, "internal error");
    let body = broken.body.to_string().to_ascii_lowercase();
    assert!(!body.contains("relation"), "{body}");
    assert!(!body.contains("postgres"), "{body}");
    assert!(!body.contains("sql"), "{body}");

    server.shutdown().await;
}

#[tokio::test]
async fn same_http_key_repeats_commit() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let base = http_base(&server.url);
    let http = client();
    let issued = apikeys::create(server.pool(), "idem").await.unwrap();
    let body = json!({
        "path": "addTask",
        "args": {"tenantId": "idem", "title": "one"},
        "format": "json",
        "idempotencyKey": "k-http"
    });
    let first = call(&http, &base, "/api/mutation", Some(&issued.plaintext), body.clone(), &[]).await;
    let second = call(&http, &base, "/api/mutation", Some(&issued.plaintext), body, &[]).await;
    assert_eq!(first.status, 200, "{}", first.body);
    assert_eq!(first.body["status"], "success", "{}", first.body);
    assert!(first.body.get("replayed").is_none(), "{}", first.body);
    assert_eq!(second.status, 200, "{}", second.body);
    assert_eq!(second.body["replayed"], json!(true), "{}", second.body);
    assert_eq!(second.body["logLines"], json!([]), "{}", second.body);
    assert_eq!(second.body["commit"], first.body["commit"]);
    assert_eq!(second.body["value"], first.body["value"]);
    let docs: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM documents WHERE table_name = 'tasks' AND tenant_id = 'idem'",
    )
    .fetch_one(server.pool())
    .await
    .unwrap();
    assert_eq!(docs, 1);
    server.shutdown().await;
}
