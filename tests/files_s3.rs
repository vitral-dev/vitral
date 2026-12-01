//! Files in an S3-compatible bucket (R2). Runs in its own process: the bucket configuration is
//! read from the environment once per process.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use vitral::harness::{self, TestServer, WsClient};

const BUCKET: &str = "testbucket";

#[derive(Default)]
struct Mock {
    objects: BTreeMap<String, Vec<u8>>,
    /// Requests that arrived unsigned: a PUT or DELETE without `authorization`, or an object GET
    /// without `X-Amz-Signature`.
    unsigned: u32,
    /// How many of the next PUTs and DELETEs respond with 500.
    fail_puts: u32,
    fail_deletes: u32,
}

type Shared = Arc<Mutex<Mock>>;

fn query_map(query: Option<&str>) -> BTreeMap<String, String> {
    form_urlencoded::parse(query.unwrap_or("").as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

async fn handle(State(mock): State<Shared>, req: Request) -> Response {
    let path = req.uri().path().to_string();
    let query = query_map(req.uri().query());
    let signed_header = req.headers().contains_key("authorization");
    let method = req.method().clone();
    let Some(rest) = path.strip_prefix(&format!("/{BUCKET}")) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let key = rest.trim_start_matches('/').to_string();
    let body: Bytes = axum::body::to_bytes(req.into_body(), 200 << 20).await.unwrap_or_default();
    let mut m = mock.lock().unwrap();
    match (method, key.is_empty()) {
        (Method::GET, true) => {
            if !signed_header {
                m.unsigned += 1;
            }
            let prefix = query.get("prefix").cloned().unwrap_or_default();
            let keys: String = m
                .objects
                .keys()
                .filter(|k| k.starts_with(&prefix))
                .map(|k| format!("<Contents><Key>{k}</Key></Contents>"))
                .collect();
            format!("<ListBucketResult>{keys}<IsTruncated>false</IsTruncated></ListBucketResult>")
                .into_response()
        }
        (Method::PUT, false) => {
            if !signed_header {
                m.unsigned += 1;
            }
            if m.fail_puts > 0 {
                m.fail_puts -= 1;
                return (StatusCode::INTERNAL_SERVER_ERROR, format!("<Error>bucket {BUCKET} down</Error>")).into_response();
            }
            m.objects.insert(key, body.to_vec());
            StatusCode::OK.into_response()
        }
        (Method::DELETE, false) => {
            if !signed_header {
                m.unsigned += 1;
            }
            if m.fail_deletes > 0 {
                m.fail_deletes -= 1;
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
            m.objects.remove(&key);
            StatusCode::NO_CONTENT.into_response()
        }
        (Method::GET, false) => {
            if !query.contains_key("X-Amz-Signature") {
                m.unsigned += 1;
                return StatusCode::FORBIDDEN.into_response();
            }
            let Some(bytes) = m.objects.get(&key).cloned() else {
                return StatusCode::NOT_FOUND.into_response();
            };
            let mut res = Response::new(Body::from(bytes));
            for (param, header) in [
                ("response-content-type", "content-type"),
                ("response-content-disposition", "content-disposition"),
            ] {
                if let Some(value) = query.get(param) {
                    res.headers_mut().insert(header, value.parse().unwrap());
                }
            }
            res
        }
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

async fn start_mock() -> (String, Shared) {
    let mock: Shared = Arc::default();
    let app = Router::new().fallback(handle).with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), mock)
}

struct HttpResp {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpResp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// Hand-rolled HTTP/1.1 against `host:port`, without following redirects.
async fn http(host_port: &str, method: &str, path: &str, extra: &[(&str, &str)], body: &[u8]) -> HttpResp {
    let mut stream = TcpStream::connect(host_port).await.expect("connect http");
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (key, value) in extra {
        req.push_str(&format!("{key}: {value}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();
    stream.write_all(body).await.unwrap();
    let mut buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut buf))
        .await
        .expect("http response")
        .unwrap();
    let sep = buf.windows(4).position(|w| w == b"\r\n\r\n").expect("headers");
    let head = String::from_utf8_lossy(&buf[..sep]).to_string();
    let mut lines = head.split("\r\n");
    let status = lines.next().unwrap().split_whitespace().nth(1).unwrap().parse().unwrap();
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    let raw = buf[sep + 4..].to_vec();
    let chunked = headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("transfer-encoding") && v.contains("chunked"));
    let body = if chunked { dechunk(&raw) } else { raw };
    HttpResp { status, headers, body }
}

fn dechunk(mut data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(end) = data.windows(2).position(|w| w == b"\r\n") {
        let size = usize::from_str_radix(std::str::from_utf8(&data[..end]).unwrap().trim(), 16).unwrap();
        data = &data[end + 2..];
        if size == 0 {
            break;
        }
        out.extend_from_slice(&data[..size]);
        data = &data[size + 2..];
    }
    out
}

fn host_port(ws_url: &str) -> String {
    ws_url.trim_start_matches("ws://").trim_end_matches('/').to_string()
}

async fn wait_ready(client: &WsClient, id: &str) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        for msg in client.results(id) {
            if msg["result"][0]["file"]["status"] == "ready" {
                return msg;
            }
        }
        assert!(tokio::time::Instant::now() < deadline, "never ready: {:?}", client.results(id));
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

#[tokio::test]
async fn with_bucket_bytes_live_in_r2_and_download_redirects() {
    let (endpoint, mock) = start_mock().await;
    // SAFETY: this test binary has a single test and nothing else reads the environment at the same time.
    unsafe {
        std::env::set_var("VITRAL_FILES_S3_BUCKET", BUCKET);
        std::env::set_var("VITRAL_FILES_S3_ENDPOINT", &endpoint);
        std::env::set_var("VITRAL_FILES_S3_ACCESS_KEY_ID", "AKIDEXAMPLE");
        std::env::set_var("VITRAL_FILES_S3_SECRET_ACCESS_KEY", "test-secret");
        std::env::set_var("VITRAL_FILES_S3_PREFIX", "dep1/files");
    }
    let server = TestServer::start(&harness::scenes_dir(), false).await.unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    client
        .subscribe("screen", "listAttachments", json!({"tenantId": "A"}))
        .await
        .unwrap();
    let created = client
        .mutate(
            "m1",
            "reserveAttachment",
            json!({"tenantId": "A", "name": "note.txt", "contentType": "text/plain"}),
        )
        .await
        .unwrap();
    assert_eq!(created["type"], "mutation_ok", "{created}");
    let file_id = created["result"]["fileId"].as_str().unwrap().to_string();
    let token = created["result"]["token"].as_str().unwrap().to_string();

    let engine = host_port(&server.url);
    let up = http(
        &engine,
        "POST",
        &format!("/files/{file_id}"),
        &[("Authorization", &format!("Bearer {token}"))],
        b"hello from r2",
    )
    .await;
    assert_eq!(up.status, 201, "{}", String::from_utf8_lossy(&up.body));
    let ready = wait_ready(&client, "screen").await;
    assert_eq!(ready["result"][0]["file"]["byteSize"], 13);

    // The bytes are in the bucket, under the deployment prefix and the id, and not on disk.
    let keys: Vec<String> = mock.lock().unwrap().objects.keys().cloned().collect();
    assert_eq!(keys.len(), 1, "{keys:?}");
    assert!(keys[0].starts_with(&format!("dep1/files/{file_id}/")), "{keys:?}");
    assert!(!server.file_root.join("blobs").join(&file_id).exists());
    let path: String = sqlx::query_scalar("SELECT path FROM files WHERE id = $1")
        .bind(&file_id)
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(path, format!("s3:{}", keys[0]));

    // The engine's signed URL redirects to a presigned bucket URL with content type and disposition.
    let signed = vitral::files::signed_url(server.pool(), &file_id, 600).await.unwrap();
    let got = http(&engine, "GET", &signed, &[], b"").await;
    assert_eq!(got.status, 302, "{}", String::from_utf8_lossy(&got.body));
    assert_eq!(got.header("cache-control"), Some("no-store"));
    let location = got.header("location").unwrap().to_string();
    assert!(location.starts_with(&format!("{endpoint}/{BUCKET}/dep1/files/{file_id}/")), "{location}");
    assert!(location.contains("X-Amz-Signature="), "{location}");
    assert!(location.contains("response-content-type=text%2Fplain"), "{location}");
    let remote_path = location.trim_start_matches(&endpoint);
    let bytes = http(endpoint.trim_start_matches("http://"), "GET", remote_path, &[], b"").await;
    assert_eq!(bytes.status, 200);
    assert_eq!(bytes.body, b"hello from r2");
    assert_eq!(bytes.header("content-type"), Some("text/plain"));

    // Without the engine's signature it is still a 404, and the bucket is not contacted.
    let bare = http(&engine, "GET", &format!("/files/{file_id}"), &[], b"").await;
    assert_eq!(bare.status, 404);

    // Deletion: if the bucket fails, the row stays for the next sweep; after that both the row
    // and the object are gone.
    sqlx::query("UPDATE files SET status = 'deleted' WHERE id = $1")
        .bind(&file_id)
        .execute(server.pool())
        .await
        .unwrap();
    mock.lock().unwrap().fail_deletes = 1;
    vitral::files::sweep(server.pool(), &server.file_root).await.unwrap();
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM files WHERE id = $1")
        .bind(&file_id)
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(left, 1, "the row stays if the bucket did not delete");
    assert_eq!(mock.lock().unwrap().objects.len(), 1);
    vitral::files::sweep(server.pool(), &server.file_root).await.unwrap();
    assert!(mock.lock().unwrap().objects.is_empty());
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM files WHERE id = $1")
        .bind(&file_id)
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(left, 0);

    // A failed PUT responds 500 without bucket details, and the file stays pending.
    let again = client
        .mutate(
            "m2",
            "reserveAttachment",
            json!({"tenantId": "A", "name": "other.txt", "contentType": "text/plain"}),
        )
        .await
        .unwrap();
    let file2 = again["result"]["fileId"].as_str().unwrap().to_string();
    let token2 = again["result"]["token"].as_str().unwrap().to_string();
    mock.lock().unwrap().fail_puts = 1;
    let failed = http(
        &engine,
        "POST",
        &format!("/files/{file2}"),
        &[("Authorization", &format!("Bearer {token2}"))],
        b"never arrives",
    )
    .await;
    assert_eq!(failed.status, 500);
    let text = String::from_utf8_lossy(&failed.body).to_string();
    assert_eq!(text, "internal error");
    assert!(!text.contains(BUCKET) && !text.contains("127.0.0.1"), "{text}");
    let status: String = sqlx::query_scalar("SELECT status FROM files WHERE id = $1")
        .bind(&file2)
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(status, "pending");
    let retry = http(
        &engine,
        "POST",
        &format!("/files/{file2}"),
        &[("Authorization", &format!("Bearer {token2}"))],
        b"now it works",
    )
    .await;
    assert_eq!(retry.status, 201, "{}", String::from_utf8_lossy(&retry.body));

    // An expired pending reservation: the sweep moves it to `deleted`, deletes whatever is under its
    // prefix (an attempt that crashed before being recorded) and removes it. A later upload is refused.
    let third = client
        .mutate(
            "m3",
            "reserveAttachment",
            json!({"tenantId": "A", "name": "old.txt", "contentType": "text/plain"}),
        )
        .await
        .unwrap();
    let file3 = third["result"]["fileId"].as_str().unwrap().to_string();
    let token3 = third["result"]["token"].as_str().unwrap().to_string();
    mock.lock()
        .unwrap()
        .objects
        .insert(format!("dep1/files/{file3}/orphan"), b"x".to_vec());
    sqlx::query("UPDATE files SET created_at = now() - interval '2 hours' WHERE id = $1")
        .bind(&file3)
        .execute(server.pool())
        .await
        .unwrap();
    vitral::files::sweep(server.pool(), &server.file_root).await.unwrap();
    let gone: i64 = sqlx::query_scalar("SELECT count(*) FROM files WHERE id = $1")
        .bind(&file3)
        .fetch_one(server.pool())
        .await
        .unwrap();
    assert_eq!(gone, 0);
    assert!(
        !mock.lock().unwrap().objects.keys().any(|k| k.contains(&file3)),
        "the orphaned attempt was not deleted"
    );
    let late = http(
        &engine,
        "POST",
        &format!("/files/{file3}"),
        &[("Authorization", &format!("Bearer {token3}"))],
        b"too late",
    )
    .await;
    assert_eq!(late.status, 404);
    // The earlier ready file is still in the bucket.
    assert!(mock.lock().unwrap().objects.keys().any(|k| k.contains(&file2)));
    assert_eq!(mock.lock().unwrap().unsigned, 0);
    server.shutdown().await;
}
