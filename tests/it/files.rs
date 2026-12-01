#![allow(non_snake_case)]
use std::path::{Path, PathBuf};
use std::time::Duration;

use vitral::harness::{self, TestServer, WsClient};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

fn sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0xf) as usize] as char);
    }
    out
}

fn files_under(root: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.is_file() {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, &mut out);
    out.sort();
    out
}

fn assert_no_path_key(value: &Value) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                assert_ne!(key, "path", "{value}");
                assert_no_path_key(child);
            }
        }
        Value::Array(items) => {
            for item in items {
                assert_no_path_key(item);
            }
        }
        _ => {}
    }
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

fn endpoint(ws_url: &str) -> (String, u16) {
    let rest = ws_url.trim_start_matches("ws://").trim_end_matches('/');
    let (host, port) = rest.rsplit_once(':').expect("url without a port");
    (host.to_string(), port.parse().expect("port"))
}

async fn http(
    ws_url: &str,
    method: &str,
    path: &str,
    extra: &[(&str, &str)],
    body: &[u8],
) -> HttpResp {
    let (host, port) = endpoint(ws_url);
    let mut stream = TcpStream::connect((host.as_str(), port))
        .await
        .expect("connect http");
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (key, value) in extra {
        req.push_str(key);
        req.push_str(": ");
        req.push_str(value);
        req.push_str("\r\n");
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();
    if !body.is_empty() {
        stream.write_all(body).await.unwrap();
    }
    let mut buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(30), stream.read_to_end(&mut buf))
        .await
        .expect("http response")
        .unwrap();
    parse_http(&buf).unwrap_or_else(|err| panic!("{err}: {}", String::from_utf8_lossy(&buf)))
}

fn parse_http(buf: &[u8]) -> Result<HttpResp, String> {
    let sep = buf
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or("response without headers")?;
    let head = std::str::from_utf8(&buf[..sep]).map_err(|err| err.to_string())?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().ok_or("no status line")?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .ok_or("status")?
        .parse()
        .map_err(|err: std::num::ParseIntError| err.to_string())?;
    let mut headers = Vec::new();
    for line in lines {
        if let Some((key, value)) = line.split_once(':') {
            headers.push((key.trim().to_string(), value.trim().to_string()));
        }
    }
    let raw = &buf[sep + 4..];
    let body = if headers.iter().any(|(key, value)| {
        key.eq_ignore_ascii_case("transfer-encoding")
            && value.to_ascii_lowercase().contains("chunked")
    }) {
        decode_chunks(raw)?
    } else if let Some(len) = headers.iter().find_map(|(key, value)| {
        key.eq_ignore_ascii_case("content-length")
            .then(|| value.parse::<usize>().ok())
            .flatten()
    }) {
        if raw.len() < len {
            return Err(format!("short body: {} < {len}", raw.len()));
        }
        raw[..len].to_vec()
    } else {
        raw.to_vec()
    };
    Ok(HttpResp {
        status,
        headers,
        body,
    })
}

fn decode_chunks(mut data: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let line_end = data
            .windows(2)
            .position(|window| window == b"\r\n")
            .ok_or("unterminated chunk")?;
        let line = std::str::from_utf8(&data[..line_end]).map_err(|err| err.to_string())?;
        let size = usize::from_str_radix(line.trim().split(';').next().unwrap_or(""), 16)
            .map_err(|err| err.to_string())?;
        data = &data[line_end + 2..];
        if size == 0 {
            break;
        }
        if data.len() < size + 2 {
            return Err("short chunk".into());
        }
        out.extend_from_slice(&data[..size]);
        data = &data[size + 2..];
    }
    Ok(out)
}

async fn attachment_row(server: &TestServer, id: &str) -> (i64, Value) {
    sqlx::query_as(
        "SELECT version, data FROM documents WHERE table_name = 'attachments' AND id = $1",
    )
    .bind(id)
    .fetch_one(server.pool())
    .await
    .unwrap()
}

async fn wait_status(client: &WsClient, id: &str, status: &str) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        for msg in client.results(id) {
            if msg["result"]
                .as_array()
                .and_then(|rows| rows.first())
                .and_then(|row| row["file"]["status"].as_str())
                == Some(status)
            {
                return msg;
            }
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("no {status}: {:?}", client.results(id));
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

async fn reserve(client: &WsClient, tenant: &str, name: &str) -> (String, String, String) {
    let created = client
        .mutate(
            "m1",
            "reserveAttachment",
            json!({
                "tenantId": tenant,
                "name": name,
                "contentType": "text/plain",
            }),
        )
        .await
        .unwrap();
    assert_eq!(created["type"], "mutation_ok", "{created}");
    let id = created["result"]["id"].as_str().unwrap().to_string();
    let file_id = created["result"]["fileId"].as_str().unwrap().to_string();
    let token = created["result"]["token"].as_str().unwrap().to_string();
    (id, file_id, token)
}

fn auth(token: &str) -> String {
    format!("Bearer {token}")
}

#[tokio::test]
async fn reserve_and_upload_wakes_screen() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    vitral::files::sweep(server.pool(), &server.file_root)
        .await
        .unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let first = client
        .subscribe("screen", "listAttachments", json!({"tenantId": "A"}))
        .await
        .unwrap();
    assert_eq!(first["type"], "result");
    assert!(first["result"].as_array().unwrap().is_empty());
    let (id, file_id, token) = reserve(&client, "A", "note.txt").await;
    let pending = wait_status(&client, "screen", "pending").await;
    let file = &pending["result"][0]["file"];
    assert_eq!(file["status"], "pending");
    assert!(file["byteSize"].is_null(), "{file}");
    assert!(file["sha256"].is_null(), "{file}");
    assert_eq!(file["contentType"], "text/plain");
    assert_eq!(pending["result"][0]["id"], id);
    let before = harness::as_i64(&pending["commit"]);
    let stored = attachment_row(&server, &id).await;
    let early = http(
        &server.url,
        "GET",
        &vitral::files::signed_url(server.pool(), &file_id, 600).await.unwrap(),
        &[],
        b"",
    )
    .await;
    assert_eq!(
        early.status,
        404,
        "{}",
        String::from_utf8_lossy(&early.body)
    );
    let body = b"text";
    let uploaded = http(
        &server.url,
        "POST",
        &format!("/files/{file_id}"),
        &[("Authorization", &auth(&token))],
        body,
    )
    .await;
    assert_eq!(
        uploaded.status,
        201,
        "{}",
        String::from_utf8_lossy(&uploaded.body)
    );
    let ready = wait_status(&client, "screen", "ready").await;
    assert!(harness::as_i64(&ready["commit"]) > before);
    let file = &ready["result"][0]["file"];
    assert_eq!(file["status"], "ready");
    assert_eq!(harness::as_i64(&file["byteSize"]), body.len() as i64);
    assert_eq!(file["sha256"], sha256_hex(body));
    assert_eq!(ready["result"][0]["id"], id);
    assert_eq!(ready["result"][0]["name"], "note.txt");
    assert_eq!(ready["result"][0]["fileId"], file_id);
    assert_eq!(attachment_row(&server, &id).await, stored);
    let got = http(
        &server.url,
        "GET",
        &vitral::files::signed_url(server.pool(), &file_id, 600).await.unwrap(),
        &[],
        b"",
    )
    .await;
    assert_eq!(got.status, 200, "{}", String::from_utf8_lossy(&got.body));
    assert_eq!(got.body, body);
    assert_eq!(got.header("content-type"), Some("text/plain"));
    vitral::files::sweep(server.pool(), &server.file_root)
        .await
        .unwrap();
    let still = http(
        &server.url,
        "GET",
        &vitral::files::signed_url(server.pool(), &file_id, 600).await.unwrap(),
        &[],
        b"",
    )
    .await;
    assert_eq!(still.status, 200);
    assert_eq!(still.body, body);
    server.shutdown().await;
}

#[tokio::test]
async fn file_of_B_is_not_served_to_A() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let (_id, file_id, token) = reserve(&client, "B", "secret.txt").await;
    let body = b"only B";
    let uploaded = http(
        &server.url,
        "POST",
        &format!("/files/{file_id}"),
        &[("Authorization", &auth(&token))],
        body,
    )
    .await;
    assert_eq!(
        uploaded.status,
        201,
        "{}",
        String::from_utf8_lossy(&uploaded.body)
    );
    // No signature, another file's signature, tampered, or expired: 404 as if it did not exist.
    let good = vitral::files::signed_url(server.pool(), &file_id, 600).await.unwrap();
    let other = vitral::files::signed_url(server.pool(), "otherid1", 600).await.unwrap();
    let other_sig = other.split("sig=").nth(1).unwrap();
    let (head, _) = good.split_once("sig=").unwrap();
    let tampered = good.replace("exp=", "exp=1");
    for bad in [
        format!("/files/{file_id}"),
        format!("/files/{file_id}?tenantId=B"),
        format!("{head}sig={other_sig}"),
        tampered,
        format!("/files/{file_id}?exp=1&sig={}", "0".repeat(64)),
    ] {
        let denied = http(&server.url, "GET", &bad, &[], b"").await;
        assert_eq!(denied.status, 404, "{bad}: {}", String::from_utf8_lossy(&denied.body));
    }
    let allowed = http(
        &server.url,
        "GET",
        &vitral::files::signed_url(server.pool(), &file_id, 600).await.unwrap(),
        &[],
        b"",
    )
    .await;
    assert_eq!(
        allowed.status,
        200,
        "{}",
        String::from_utf8_lossy(&allowed.body)
    );
    assert_eq!(allowed.body, body);
    assert_eq!(allowed.header("content-type"), Some("text/plain"));
    server.shutdown().await;
}

#[tokio::test]
async fn same_token_does_not_duplicate_blob() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let (_id, file_id, token) = reserve(&client, "A", "one.txt").await;
    let body = b"first body";
    let first = http(
        &server.url,
        "POST",
        &format!("/files/{file_id}"),
        &[("Authorization", &auth(&token))],
        body,
    )
    .await;
    assert_eq!(
        first.status,
        201,
        "{}",
        String::from_utf8_lossy(&first.body)
    );
    let second = http(
        &server.url,
        "POST",
        &format!("/files/{file_id}"),
        &[("Authorization", &auth(&token))],
        b"a different body",
    )
    .await;
    assert_eq!(
        second.status,
        409,
        "{}",
        String::from_utf8_lossy(&second.body)
    );
    let found = files_under(&server.file_root);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(std::fs::read(&found[0]).unwrap(), body);
    server.shutdown().await;
}

#[tokio::test]
async fn upload_500_does_not_show_detail() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    let (_id, file_id, token) = reserve(&client, "A", "broken.txt").await;
    // A file where the `incoming` directory should be: the disk fails when creating the temp file.
    let incoming = server.file_root.join("incoming");
    let _ = std::fs::remove_dir_all(&incoming);
    std::fs::write(&incoming, b"not a directory").unwrap();
    let res = http(
        &server.url,
        "POST",
        &format!("/files/{file_id}"),
        &[("Authorization", &auth(&token))],
        b"body",
    )
    .await;
    let body = String::from_utf8_lossy(&res.body).to_string();
    assert_eq!(res.status, 500, "{body}");
    assert_eq!(body, "internal error");
    assert!(!body.contains(server.file_root.to_string_lossy().as_ref()), "{body}");
    let _ = std::fs::remove_file(&incoming);
    server.shutdown().await;
}

#[tokio::test]
async fn scene_does_not_see_path() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    client
        .subscribe("screen", "listAttachments", json!({"tenantId": "A"}))
        .await
        .unwrap();
    let (_id, file_id, token) = reserve(&client, "A", "photo.txt").await;
    let body = b"bytes";
    let uploaded = http(
        &server.url,
        "POST",
        &format!("/files/{file_id}"),
        &[("Authorization", &auth(&token))],
        body,
    )
    .await;
    assert_eq!(
        uploaded.status,
        201,
        "{}",
        String::from_utf8_lossy(&uploaded.body)
    );
    let ready = wait_status(&client, "screen", "ready").await;
    let path: Option<String> = sqlx::query_scalar("SELECT path FROM files WHERE id = $1")
        .bind(&file_id)
        .fetch_one(server.pool())
        .await
        .unwrap();
    let path = path.expect("the file has a path in the table");
    assert!(!path.is_empty());
    let dumped = serde_json::to_string(&ready).unwrap();
    assert!(!dumped.contains(&path), "{dumped}");
    assert!(
        !dumped.contains(&server.file_root.display().to_string()),
        "{dumped}"
    );
    assert_no_path_key(&ready["result"]);
    let file = ready["result"][0]["file"].as_object().expect("file");
    let mut keys: Vec<&str> = file.keys().map(String::as_str).collect();
    keys.sort();
    assert_eq!(
        keys,
        vec!["byteSize", "contentType", "fileId", "sha256", "status"]
    );
    assert_eq!(ready["result"][0]["file"]["sha256"], sha256_hex(body));
    server.shutdown().await;
}

async fn insert_ready(server: &TestServer, id: &str, byte_size: i64) {
    let rel = format!("blobs/{id}");
    sqlx::query(
        "INSERT INTO files (id, tenant_id, status, content_type, byte_size, sha256, path) \
         VALUES ($1, 'A', 'ready', 'text/plain', $2, 'ab', $3)",
    )
    .bind(id)
    .bind(byte_size)
    .bind(&rel)
    .execute(server.pool())
    .await
    .unwrap();
}

#[tokio::test]
async fn download_does_not_read_file_over_limit() {
    let server = TestServer::start(&harness::scenes_dir(), false)
        .await
        .unwrap();
    let blobs = server.file_root.join("blobs");
    std::fs::create_dir_all(&blobs).unwrap();

    let small_id = "smallok1";
    std::fs::write(blobs.join(small_id), b"text").unwrap();
    insert_ready(&server, small_id, 4).await;
    let got = http(
        &server.url,
        "GET",
        &vitral::files::signed_url(server.pool(), small_id, 600).await.unwrap(),
        &[],
        b"",
    )
    .await;
    assert_eq!(got.status, 200, "{}", String::from_utf8_lossy(&got.body));
    assert_eq!(got.body, b"text");

    let huge_id = "hugefile1";
    let huge = std::fs::File::create(blobs.join(huge_id)).unwrap();
    huge.set_len(vitral::limits::MAX_FILE_BYTES + 1).unwrap();
    insert_ready(&server, huge_id, 1).await;
    let denied = http(
        &server.url,
        "GET",
        &vitral::files::signed_url(server.pool(), huge_id, 600).await.unwrap(),
        &[],
        b"",
    )
    .await;
    assert_eq!(
        denied.status,
        413,
        "{}",
        String::from_utf8_lossy(&denied.body)
    );
    assert!(
        String::from_utf8_lossy(&denied.body).contains("exceeds the size limit"),
        "{}",
        String::from_utf8_lossy(&denied.body)
    );

    let row_id = "rowbig01";
    std::fs::write(blobs.join(row_id), b"text").unwrap();
    let over = i64::try_from(vitral::limits::MAX_FILE_BYTES).unwrap() + 1;
    insert_ready(&server, row_id, over).await;
    let by_row = http(
        &server.url,
        "GET",
        &vitral::files::signed_url(server.pool(), row_id, 600).await.unwrap(),
        &[],
        b"",
    )
    .await;
    assert_eq!(
        by_row.status,
        413,
        "{}",
        String::from_utf8_lossy(&by_row.body)
    );
    assert!(
        String::from_utf8_lossy(&by_row.body).contains("exceeds the size limit"),
        "{}",
        String::from_utf8_lossy(&by_row.body)
    );
    server.shutdown().await;
}
