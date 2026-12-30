//! End-to-end backup and restore: database (pg_dump) + files, with counts and checksums.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use vitral::backup::{self, Config, S3, Target};
use vitral::harness::{self, TestServer, WsClient};
use serde_json::json;

use super::common::wait_until;

fn tools() -> bool {
    let ok = std::process::Command::new("pg_dump").arg("--version").output().is_ok_and(|o| o.status.success());
    if !ok {
        eprintln!("no pg_dump on PATH: test skipped");
    }
    ok
}

fn tmp(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("vitral-bk-{name}-{}-{}", std::process::id(), ulid::Ulid::new()));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn config(dir: &Path) -> Config {
    Config {
        dir: dir.join("backups"),
        keep: 2,
        cron: None,
        s3: None,
        pg_dump: "pg_dump".into(),
        pg_restore: "pg_restore".into(),
        alert_file: Some(dir.join("alert/last-backup")),
    }
}

fn http_base(server: &TestServer) -> String {
    server.url.replacen("ws://", "http://", 1).trim_end_matches('/').to_string()
}

async fn upload(server: &TestServer, ws: &WsClient, id: &str, name: &str, bytes: &[u8]) -> String {
    let r = ws
        .mutate(id, "reserveAttachment", json!({ "tenantId": "a", "name": name, "contentType": "text/plain" }))
        .await
        .unwrap();
    let file_id = r["result"]["fileId"].as_str().unwrap().to_string();
    let token = r["result"]["token"].as_str().unwrap();
    let res = reqwest::Client::new()
        .post(format!("{}/files/{file_id}", http_base(server)))
        .bearer_auth(token)
        .header("content-type", "text/plain")
        .body(bytes.to_vec())
        .send()
        .await
        .unwrap();
    assert!(res.status().is_success(), "upload: {}", res.status());
    file_id
}

async fn documents(server: &TestServer) -> Vec<(String, String, String)> {
    sqlx::query_as("SELECT table_name, id, data::text FROM documents ORDER BY 1, 2")
        .fetch_all(server.pool())
        .await
        .unwrap()
}

fn blobs(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let dir = root.join("blobs");
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            out.push((e.file_name().to_string_lossy().into_owned(), std::fs::read(e.path()).unwrap()));
        }
    }
    out.sort();
    out
}

fn previous_trees(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(root.join(backup::RESTORE_DIR)) else { return out };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with("before-restore-") {
            out.push(entry.path());
        }
    }
    out.sort();
    out
}

#[cfg(target_os = "linux")]
fn euid_is_root() -> bool {
    // `Uid:` real, effective, saved, fs. chmod does not stop an effective uid of 0.
    std::fs::read_to_string("/proc/self/status").ok().and_then(|text| {
        text.lines()
            .find(|line| line.starts_with("Uid:"))
            .and_then(|line| line.split_whitespace().nth(2))
            .map(|euid| euid == "0")
    }).unwrap_or(false)
}

#[tokio::test]
async fn backup_and_restore_round_trip() {
    if !tools() {
        return;
    }
    let server = TestServer::start(&harness::scenes_dir(), false).await.unwrap();
    let ws = WsClient::connect(&server.url).await.unwrap();
    upload(&server, &ws, "u1", "one.txt", b"content one").await;
    upload(&server, &ws, "u2", "two.txt", &vec![7u8; 300_000]).await;
    let before_docs = documents(&server).await;
    let before_blobs = blobs(&server.file_root);
    assert_eq!(before_blobs.len(), 2);

    let work = tmp("rt");
    let cfg = config(&work);
    let url = std::env::var("DATABASE_URL").unwrap();
    let target = Target::of(server.pool(), &url, &server.file_root).await.unwrap();
    assert!(target.schema.is_some(), "tests back up only their own schema");
    let m = backup::run(server.pool(), &target, &cfg).await.unwrap();
    assert_eq!(m.files.count, 2);
    assert_eq!(m.files.missing, 0);
    assert_eq!(m.contents.files_ready, 2);
    assert_eq!(m.contents.documents.get("attachments"), Some(&2));
    let alert = std::fs::read_to_string(work.join("alert/last-backup")).unwrap();
    assert!(alert.contains(&m.name), "touches the backup_stale alert file");
    let dir = cfg.dir.join(&m.name);
    backup::verify(&dir, &cfg).await.unwrap();

    // Damage: documents are lost, something new is written, and the blobs are deleted.
    upload(&server, &ws, "u3", "three.txt", b"after the backup").await;
    sqlx::query("DELETE FROM documents WHERE table_name = 'attachments' AND data->>'name' = 'one.txt'")
        .execute(server.pool())
        .await
        .unwrap();
    for (name, _) in &before_blobs {
        std::fs::remove_file(server.file_root.join("blobs").join(name)).unwrap();
    }
    assert_ne!(documents(&server).await, before_docs);

    // The engine stops before restoring (as in production).
    drop(ws);
    server.engine.request_shutdown();
    tokio::time::sleep(Duration::from_millis(300)).await;
    // Wrong target (a different database according to the manifest): nothing is touched.
    let wrong = work.join("wrong");
    std::fs::create_dir_all(&wrong).unwrap();
    for f in [backup::DB_FILE, backup::FILES_FILE] {
        std::fs::copy(dir.join(f), wrong.join(f)).unwrap();
    }
    let mut mj: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join(backup::MANIFEST_FILE)).unwrap()).unwrap();
    mj["database"] = "other_db".into();
    std::fs::write(wrong.join(backup::MANIFEST_FILE), mj.to_string()).unwrap();
    let err = backup::restore(&wrong, &target, &cfg, false).await.unwrap_err();
    assert!(err.contains("other_db"), "{err}");
    assert_ne!(documents(&server).await, before_docs, "nothing was restored");

    let r = backup::restore(&dir, &target, &cfg, false).await.unwrap();
    assert_eq!(r.files, 2);
    assert_eq!(documents(&server).await, before_docs, "documents identical, byte for byte");
    let after: Vec<_> = blobs(&server.file_root).into_iter().filter(|(n, _)| before_blobs.iter().any(|(b, _)| b == n)).collect();
    assert_eq!(after, before_blobs, "files identical");
    // FILE_ROOT is exactly the one from the backup: the blob uploaded afterwards is gone, and the
    // previous tree was kept alongside.
    assert_eq!(blobs(&server.file_root).len(), 2, "without the blob uploaded after the backup");
    let incoming = server.file_root.join("incoming");
    assert!(incoming.is_dir(), "incoming stays created");
    assert_eq!(std::fs::read_dir(&incoming).unwrap().flatten().count(), 0, "incoming stays empty");
    let kept = previous_trees(&server.file_root);
    assert_eq!(kept.len(), 1, "the previous tree is kept inside FILE_ROOT");
    assert!(
        kept[0].starts_with(server.file_root.join(backup::RESTORE_DIR)),
        "it stays in {} and not as a sibling of FILE_ROOT",
        kept[0].display(),
    );
    assert_eq!(blobs(&kept[0]).len(), 1, "the later blob is there (the others were deleted above)");
    let parent = server.file_root.parent().unwrap();
    let base = server.file_root.file_name().unwrap().to_string_lossy().into_owned();
    let siblings: Vec<_> = std::fs::read_dir(parent)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with(&format!(".{base}.")))
        .map(|e| e.path())
        .collect();
    assert!(siblings.is_empty(), "FILE_ROOT is not renamed and no sibling is created: {siblings:?}");
    for k in kept {
        let _ = std::fs::remove_dir_all(k);
    }

    // A damaged backup fails verification (and is not restored).
    let bad = work.join("bad");
    std::fs::create_dir_all(&bad).unwrap();
    for f in [backup::DB_FILE, backup::FILES_FILE, backup::MANIFEST_FILE] {
        std::fs::copy(dir.join(f), bad.join(f)).unwrap();
    }
    let mut bytes = std::fs::read(bad.join(backup::DB_FILE)).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xff;
    std::fs::write(bad.join(backup::DB_FILE), bytes).unwrap();
    let err = backup::verify(&bad, &cfg).await.unwrap_err();
    assert!(err.contains("checksum"), "{err}");
    assert!(backup::restore(&bad, &target, &cfg, false).await.is_err());

    // S3 not responding: the backup fails (the alert is not touched) but local disk is still pruned.
    let mut down = cfg.clone();
    down.keep = 1;
    down.alert_file = Some(work.join("alert/down"));
    down.dir = work.join("down");
    down.s3 = Some(backup::S3 {
        endpoint: "http://127.0.0.1:9".into(),
        bucket: "b".into(),
        region: "auto".into(),
        prefix: "vitral/".into(),
        access_key: "k".into(),
        secret_key: "s".into(),
    });
    for _ in 0..2 {
        assert!(backup::run(server.pool(), &target, &down).await.is_err());
    }
    assert_eq!(backup::list_local(&down).unwrap().len(), 1, "local pruning does not depend on S3");
    assert!(!work.join("alert/down").exists(), "without an upload the alert is not touched");

    let _ = std::fs::remove_dir_all(&work);
}

/// Fake S3: keeps objects in memory and requires a SigV4 signature on every request.
async fn fake_s3() -> (String, Arc<Mutex<HashMap<String, Vec<u8>>>>) {
    use axum::extract::{Request, State};
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    type Store = Arc<Mutex<HashMap<String, Vec<u8>>>>;
    async fn handle(State(store): State<Store>, req: Request) -> axum::response::Response {
        let auth = req.headers().get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        if !auth.starts_with("AWS4-HMAC-SHA256 Credential=AK/") || req.headers().get("x-amz-content-sha256").is_none() {
            return StatusCode::FORBIDDEN.into_response();
        }
        let path = req.uri().path().to_string();
        let query = req.uri().query().unwrap_or("").to_string();
        let method = req.method().clone();
        let body = axum::body::to_bytes(req.into_body(), 1 << 30).await.unwrap();
        let mut s = store.lock().unwrap();
        match method.as_str() {
            "PUT" => {
                s.insert(path, body.to_vec());
                StatusCode::OK.into_response()
            }
            "DELETE" => {
                s.remove(&path);
                StatusCode::NO_CONTENT.into_response()
            }
            "GET" if query.contains("list-type=2") => {
                let prefix = "/bkt/";
                let mut xml = String::from("<ListBucketResult>");
                let mut keys: Vec<&String> = s.keys().collect();
                keys.sort();
                for k in keys {
                    xml.push_str(&format!("<Contents><Key>{}</Key></Contents>", &k[prefix.len()..]));
                }
                xml.push_str("<IsTruncated>false</IsTruncated></ListBucketResult>");
                xml.into_response()
            }
            "GET" => match s.get(&path) {
                Some(b) => b.clone().into_response(),
                None => StatusCode::NOT_FOUND.into_response(),
            },
            _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
        }
    }
    let store: Store = Default::default();
    let app = axum::Router::new().fallback(handle).with_state(store.clone());
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = tcp.local_addr().unwrap().port();
    tokio::spawn(async move {
        axum::serve(tcp, app).await.unwrap();
    });
    (format!("http://127.0.0.1:{port}"), store)
}

#[tokio::test]
async fn uploads_to_s3_prunes_and_restores_from_s3() {
    if !tools() {
        return;
    }
    let server = TestServer::start(&harness::scenes_dir(), false).await.unwrap();
    let ws = WsClient::connect(&server.url).await.unwrap();
    upload(&server, &ws, "u1", "one.txt", b"s3 one").await;
    let (endpoint, store) = fake_s3().await;
    let work = tmp("s3");
    let mut cfg = config(&work);
    cfg.s3 = Some(S3 {
        endpoint,
        bucket: "bkt".into(),
        region: "auto".into(),
        prefix: "deploy-1/".into(),
        access_key: "AK".into(),
        secret_key: "SK".into(),
    });
    let url = std::env::var("DATABASE_URL").unwrap();
    let target = Target::of(server.pool(), &url, &server.file_root).await.unwrap();
    let mut names = Vec::new();
    for _ in 0..3 {
        // Names carry the second: a second backup in the same one would only add a suffix to the
        // first name, and the check below looks for that name.
        if let Some(last) = names.last() {
            let format = "vitral-%Y%m%dT%H%M%SZ";
            wait_until("the last backup's second is over", || async {
                chrono::Utc::now().format(format).to_string() != *last
            })
            .await;
        }
        names.push(backup::run(server.pool(), &target, &cfg).await.unwrap().name);
    }
    // keep = 2, locally and in S3.
    assert_eq!(backup::list_local(&cfg).unwrap().len(), 2);
    let remote = backup::s3_names(cfg.s3.as_ref().unwrap()).await.unwrap();
    assert_eq!(remote, vec![names[2].clone(), names[1].clone()]);
    assert!(!store.lock().unwrap().keys().any(|k| k.contains(&names[0])), "the oldest was deleted from S3");

    // Download from S3 into another directory and verify it just like a local one.
    let mut fresh = cfg.clone();
    fresh.dir = work.join("downloaded");
    std::fs::create_dir_all(&fresh.dir).unwrap();
    let dir = backup::download(cfg.s3.as_ref().unwrap(), &names[2], &fresh).await.unwrap();
    let m = backup::verify(&dir, &fresh).await.unwrap();
    assert_eq!(m.name, names[2]);
    drop(ws);
    server.engine.request_shutdown();
    tokio::time::sleep(Duration::from_millis(300)).await;
    backup::restore(&dir, &target, &fresh, false).await.unwrap();
    let _ = std::fs::remove_dir_all(&work);
}

/// A `FILE_ROOT` that cannot be renamed (its parent is not writable), like a mount point.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn restores_even_if_file_root_cannot_be_renamed() {
    if !tools() {
        return;
    }
    if euid_is_root() {
        eprintln!("test skipped: running as root and chmod does not restrict");
        return;
    }
    let server = TestServer::start(&harness::scenes_dir(), false).await.unwrap();
    let ws = WsClient::connect(&server.url).await.unwrap();
    upload(&server, &ws, "u1", "one.txt", b"in the backup").await;
    let before_docs = documents(&server).await;
    let before_blobs = blobs(&server.file_root);
    assert_eq!(before_blobs.len(), 1);

    let work = tmp("mount-bk");
    let cfg = config(&work);
    let url = std::env::var("DATABASE_URL").unwrap();
    let mut target = Target::of(server.pool(), &url, &server.file_root).await.unwrap();
    let dir = cfg.dir.join(backup::run(server.pool(), &target, &cfg).await.unwrap().name);

    drop(ws);
    server.engine.request_shutdown();
    tokio::time::sleep(Duration::from_millis(300)).await;

    let parent = tmp("mount-parent");
    let root = parent.join("files");
    std::fs::create_dir_all(root.join("blobs")).unwrap();
    std::fs::write(root.join("blobs/sentinel"), b"not-in-the-backup").unwrap();
    std::fs::write(root.join("note"), b"note").unwrap();
    std::fs::create_dir_all(root.join("incoming")).unwrap();
    std::fs::write(root.join("incoming/half.part"), b"half").unwrap();
    target.file_root = root.clone();

    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    struct Reset {
        path: PathBuf,
        mode: u32,
    }
    impl Drop for Reset {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(self.mode));
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
    let ino = std::fs::metadata(&root).unwrap().ino();
    let mode = std::fs::metadata(&parent).unwrap().permissions().mode();
    let _reset = Reset { path: parent.clone(), mode };
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o555)).unwrap();
    let denied = std::fs::rename(&root, parent.join("moved")).unwrap_err();
    assert_eq!(denied.kind(), std::io::ErrorKind::PermissionDenied, "the parent does not allow renaming FILE_ROOT: {denied}");

    let restored = backup::restore(&dir, &target, &cfg, false).await.unwrap();
    assert_eq!(restored.files, 1);
    assert_eq!(documents(&server).await, before_docs, "the database is the one from the backup");
    assert_eq!(blobs(&root), before_blobs, "FILE_ROOT keeps the files from the backup");
    assert_eq!(std::fs::metadata(&root).unwrap().ino(), ino, "FILE_ROOT was not renamed");
    let incoming = root.join("incoming");
    assert!(incoming.is_dir());
    assert_eq!(std::fs::read_dir(&incoming).unwrap().flatten().count(), 0, "incoming stays empty");
    let kept = previous_trees(&root);
    assert_eq!(kept.len(), 1, "the previous tree stays inside FILE_ROOT");
    assert_eq!(std::fs::read(kept[0].join("blobs/sentinel")).unwrap(), b"not-in-the-backup");
    assert_eq!(std::fs::read(kept[0].join("note")).unwrap(), b"note");
    assert_eq!(std::fs::read(kept[0].join("incoming/half.part")).unwrap(), b"half");
    let names: Vec<_> = std::fs::read_dir(&parent).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(names, vec![std::ffi::OsString::from("files")], "no sibling was created: {names:?}");

    let _ = std::fs::remove_dir_all(&work);
}
