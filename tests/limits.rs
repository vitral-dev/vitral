//! Per-connection WebSocket caps. The environment variables apply to this whole binary.

use std::path::PathBuf;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use vitral::apikeys;
use vitral::harness::{TestServer, WsClient};
use serde_json::json;
use tokio_tungstenite::tungstenite::Message;

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sec")
}

fn set_caps() {
    // SAFETY: every test in this binary sets them to the same values.
    unsafe {
        std::env::set_var("VITRAL_WS_MAX_SUBSCRIPTIONS", "3");
        std::env::set_var("VITRAL_WS_MAX_INFLIGHT", "2");
        std::env::set_var("VITRAL_WS_MAX_QUEUE", "4");
        std::env::set_var("VITRAL_IMPORT_MAX_BYTES", "65536");
        std::env::set_var("VITRAL_IMPORT_MAX_ENTRIES", "5");
    }
}

#[tokio::test]
async fn cap_on_subscriptions_per_connection() {
    set_caps();
    let server = TestServer::start(&dir(), false).await.unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();
    for i in 0..3 {
        let r = c.subscribe(&format!("s{i}"), "ok", json!({})).await.unwrap();
        assert_eq!(r["type"], "result", "{r}");
    }
    // Reusing an id does not take up a slot.
    for _ in 0..3 {
        let r = c.subscribe("s1", "ok", json!({})).await.unwrap();
        assert_eq!(r["type"], "result", "{r}");
    }
    let r = c.subscribe("s3", "ok", json!({})).await.unwrap();
    assert_eq!(r["message"], "too many subscriptions", "{r}");
    // Releasing one lets another in.
    c.send(&json!({"type": "unsubscribe", "id": "s0"})).await.unwrap();
    let r = c.subscribe("s4", "ok", json!({})).await.unwrap();
    assert_eq!(r["type"], "result", "{r}");
    server.shutdown().await;
}

#[tokio::test]
async fn cap_on_mutations_in_progress() {
    set_caps();
    let server = TestServer::start(&dir(), false).await.unwrap();
    let c = WsClient::connect(&server.url).await.unwrap();
    for i in 0..3 {
        c.send(&json!({"type": "mutation", "id": format!("m{i}"), "fn": "slowMut", "args": {}}))
            .await
            .unwrap();
    }
    let busy = c
        .wait_match(|m| m["message"] == "too many mutations in progress", Duration::from_secs(30))
        .await
        .unwrap();
    assert_eq!(busy["id"], "m2", "{busy}");
    server.shutdown().await;
}

#[tokio::test]
async fn cap_on_authenticate_per_minute() {
    set_caps();
    let server = TestServer::start(&dir(), false).await.unwrap();
    let c = WsClient::connect_anonymous(&server.url).await.unwrap();
    let mut refused = None;
    for i in 0..12 {
        if let Err(message) = c.authenticate(Some("vtk_bad")).await
            && message == "too many authenticate"
        {
            refused = Some(i);
            break;
        }
    }
    assert_eq!(refused, Some(10));
    server.shutdown().await;
}

#[tokio::test]
async fn client_that_does_not_read_is_disconnected() {
    set_caps();
    let server = TestServer::start(&dir(), false).await.unwrap();
    let key = apikeys::create(server.pool(), "slow").await.unwrap();
    let (mut socket, _) = tokio_tungstenite::connect_async(&server.url).await.unwrap();
    socket
        .send(Message::text(json!({"type": "authenticate", "id": "a", "token": key.plaintext}).to_string()))
        .await
        .unwrap();
    // 3 subscriptions of 1 MiB, replaced over and over without reading anything.
    // `WS_SEND_TIMEOUT` is a constant (it does not come from an environment variable). The
    // writer only checks the queue when it takes a message: without reads, the 1 MiB
    // `send` stalls and after 10 s it cuts off without a 1008. We wait until the observed
    // depth exceeds `max_queue + 1` (what the `if` will see after the next `recv`) and
    // only then start reading, within that deadline.
    let max_queue = vitral::limits::env_usize("VITRAL_WS_MAX_QUEUE", vitral::limits::WS_MAX_QUEUE);
    for i in 0..60 {
        let id = format!("b{}", i % 3);
        socket.send(Message::text(json!({"type": "unsubscribe", "id": id}).to_string())).await.unwrap();
        socket
            .send(Message::text(json!({"type": "subscribe", "id": id, "fn": "big", "args": {"n": i}}).to_string()))
            .await
            .unwrap();
    }
    let depth_over = max_queue as u64 + 1;
    // Margin under the stalled `send`: the stall starts when the window fills up,
    // close to these sends. Two consecutive readings rule out a one-instruction
    // spike between `recv` and the decrement.
    let deadline = tokio::time::Instant::now()
        + vitral::limits::WS_SEND_TIMEOUT.saturating_sub(Duration::from_secs(2));
    let mut armed = false;
    loop {
        let depth = server.engine.ws_out_queued();
        if depth > depth_over {
            if armed {
                break;
            }
            armed = true;
        } else {
            armed = false;
            assert!(
                tokio::time::Instant::now() < deadline,
                "the outbound queue did not exceed {depth_over} (it is at {depth})"
            );
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let closes = server.engine.ws_queue_closes();
    let drain_deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let mut got = 0;
    let mut closed = false;
    while tokio::time::Instant::now() < drain_deadline {
        let left = drain_deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(left, socket.next()).await {
            Ok(Some(Ok(Message::Close(frame)))) => {
                closed = frame.is_some_and(|f| u16::from(f.code) == 1008);
                break;
            }
            Ok(Some(Ok(_))) => got += 1,
            _ => break,
        }
    }
    assert!(closed, "did not close for a full queue (received {got})");
    assert!(got < 61, "received {got}");
    assert!(
        server.engine.ws_queue_closes() > closes,
        "did not count the full-queue cutoff"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn last_used_at_is_not_written_on_every_use() {
    set_caps();
    let server = TestServer::start(&dir(), false).await.unwrap();
    let key = apikeys::create(server.pool(), "touch").await.unwrap();
    apikeys::authenticate(server.pool(), &key.plaintext).await.unwrap();
    let stamp = || async {
        sqlx::query_scalar::<_, chrono::DateTime<chrono::Utc>>("SELECT last_used_at FROM api_keys WHERE id = $1")
            .bind(&key.id)
            .fetch_one(server.pool())
            .await
            .unwrap()
    };
    let first = stamp().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    for _ in 0..5 {
        apikeys::authenticate(server.pool(), &key.plaintext).await.unwrap();
    }
    assert_eq!(stamp().await, first);
    // Once revoked, it fails even though it does not touch the row.
    apikeys::revoke(server.pool(), "touch").await.unwrap();
    assert!(apikeys::authenticate(server.pool(), &key.plaintext).await.is_err());
    server.shutdown().await;
}

fn write_zip(path: &std::path::Path, entries: &[(&str, Vec<u8>)]) {
    use std::io::Write;
    let mut zip = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    for (name, body) in entries {
        zip.start_file(*name, opts).unwrap();
        zip.write_all(body).unwrap();
    }
    zip.finish().unwrap();
}

#[tokio::test]
async fn import_stops_zip_bomb() {
    set_caps();
    let server = TestServer::start(&dir(), false).await.unwrap();
    let tmp = std::env::temp_dir().join(format!("zip-bomb-{}.zip", std::process::id()));
    // 1 MiB on a single line: it compresses to almost nothing and goes over the 64 KiB cap.
    write_zip(&tmp, &[("tables/notes.jsonl", vec![b' '; 1 << 20])]);
    let err = vitral::transfer::import(&server.engine, &tmp, None, vitral::transfer::ImportMode::Append, None)
        .await
        .unwrap_err();
    assert!(err.contains("exceeds"), "{err}");
    let many: Vec<(String, Vec<u8>)> = (0..6).map(|i| (format!("tables/t{i}.jsonl"), Vec::new())).collect();
    let many: Vec<(&str, Vec<u8>)> = many.iter().map(|(n, b)| (n.as_str(), b.clone())).collect();
    write_zip(&tmp, &many);
    let err = vitral::transfer::import(&server.engine, &tmp, None, vitral::transfer::ImportMode::Append, None)
        .await
        .unwrap_err();
    assert!(err.contains("entries"), "{err}");
    let _ = std::fs::remove_file(&tmp);
    server.shutdown().await;
}

#[tokio::test]
async fn health_responds() {
    set_caps();
    let server = TestServer::start(&dir(), false).await.unwrap();
    let url = server.url.replacen("ws://", "http://", 1).trim_end_matches('/').to_string();
    let r = reqwest::get(format!("{url}/health")).await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.text().await.unwrap(), "ok");
    server.shutdown().await;
}

/// The binary exits cleanly on SIGTERM (what an orchestrator sends).
#[cfg(unix)]
#[tokio::test]
async fn sigterm_stops_server() {
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let files = std::env::temp_dir().join(format!("rf-sigterm-{port}"));
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_vitral"))
        .env("PORT", port.to_string())
        .env("SCENES_DIR", dir())
        .env("FILE_ROOT", &files)
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let health = format!("http://127.0.0.1:{port}/health");
    let mut up = false;
    for _ in 0..200 {
        if reqwest::get(&health).await.is_ok_and(|r| r.status() == 200) {
            up = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(up, "did not start");
    let pid = child.id().unwrap().to_string();
    std::process::Command::new("kill").args(["-TERM", &pid]).status().unwrap();
    let status = tokio::time::timeout(Duration::from_secs(15), child.wait()).await.expect("did not close").unwrap();
    assert!(status.success(), "{status}");
    let _ = std::fs::remove_dir_all(&files);
}
