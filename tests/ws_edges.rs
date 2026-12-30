//! WebSocket edges before credentials: the message size cap and the deadline for the
//! first `authenticate`. The environment variables apply to this whole binary.

use std::path::PathBuf;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use vitral::apikeys;
use vitral::harness::{TestServer, WsClient};

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sec")
}

fn set_timeout() {
    // SAFETY: every test in this binary sets it to the same value.
    unsafe {
        std::env::set_var("VITRAL_WS_AUTH_TIMEOUT_SECS", "1");
    }
}

type Socket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Reads until the server closes. Returns the close frame, if it sent one.
async fn until_closed(socket: &mut Socket, within: Duration) -> Option<(u16, String)> {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        let next = tokio::time::timeout_at(deadline, socket.next())
            .await
            .expect("the server did not close the socket");
        match next {
            Some(Ok(Message::Close(frame))) => {
                return frame.map(|frame| (u16::from(frame.code), frame.reason.to_string()));
            }
            Some(Ok(_)) => continue,
            Some(Err(_)) | None => return None,
        }
    }
}

/// Returns once an authentication deadline that started after this call has run out: the server
/// closes a socket that never authenticates. A deadline that was already running is over too.
async fn deadline_runs_out(url: &str) {
    let (mut socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
    let frame = until_closed(&mut socket, Duration::from_secs(10)).await;
    assert_eq!(frame, Some((1008, "not authenticated".to_string())));
}

/// The next text message, as JSON.
async fn next_json(socket: &mut Socket) -> Value {
    loop {
        let next = tokio::time::timeout(Duration::from_secs(30), socket.next())
            .await
            .expect("no reply")
            .expect("socket closed")
            .expect("socket error");
        if let Message::Text(text) = next {
            return serde_json::from_str(text.as_str()).unwrap();
        }
    }
}

#[tokio::test]
async fn socket_without_authenticate_closes_with_1008() {
    set_timeout();
    let server = TestServer::start(&dir(), false).await.unwrap();
    let (mut socket, _) = tokio_tungstenite::connect_async(&server.url).await.unwrap();
    let frame = until_closed(&mut socket, Duration::from_secs(10)).await;
    assert_eq!(frame, Some((1008, "not authenticated".to_string())));
    server.shutdown().await;
}

#[tokio::test]
async fn rejected_authenticate_does_not_stop_deadline() {
    set_timeout();
    let server = TestServer::start(&dir(), false).await.unwrap();
    let (mut socket, _) = tokio_tungstenite::connect_async(&server.url).await.unwrap();
    socket
        .send(Message::text(json!({"type": "authenticate", "id": "a", "token": "vtk_bad"}).to_string()))
        .await
        .unwrap();
    let reply = next_json(&mut socket).await;
    assert_eq!(reply["message"], "invalid key", "{reply}");
    let frame = until_closed(&mut socket, Duration::from_secs(10)).await;
    assert_eq!(frame, Some((1008, "not authenticated".to_string())));
    server.shutdown().await;
}

#[tokio::test]
async fn authenticated_socket_stays_open_after_deadline() {
    set_timeout();
    let server = TestServer::start(&dir(), false).await.unwrap();
    let client = WsClient::connect(&server.url).await.unwrap();
    deadline_runs_out(&server.url).await;
    // `sync` is not a known type: a reply still arrives if the socket is alive.
    let reply = client.sync().await.unwrap();
    assert_eq!(reply["type"], "error", "{reply}");
    // Signing out does not re-arm the deadline.
    client.authenticate(None).await.unwrap();
    deadline_runs_out(&server.url).await;
    let reply = client.sync().await.unwrap();
    assert_eq!(reply["type"], "error", "{reply}");
    server.shutdown().await;
}

#[tokio::test]
async fn message_over_1_mib_cuts_socket() {
    set_timeout();
    let server = TestServer::start(&dir(), false).await.unwrap();
    let key = apikeys::create(server.pool(), "big").await.unwrap();
    let (mut socket, _) = tokio_tungstenite::connect_async(&server.url).await.unwrap();
    socket
        .send(Message::text(json!({"type": "authenticate", "id": "a", "token": key.plaintext}).to_string()))
        .await
        .unwrap();
    let ack = next_json(&mut socket).await;
    assert_eq!(ack["type"], "authenticated", "{ack}");
    // Below the cap, the message is read and answered.
    let under = "x".repeat(vitral::limits::MAX_API_BODY_BYTES as usize - 16);
    socket.send(Message::text(under)).await.unwrap();
    let reply = next_json(&mut socket).await;
    assert_eq!(reply["message"], "invalid json", "{reply}");
    // Above it, the socket is cut without reading it.
    let over = "x".repeat(vitral::limits::MAX_API_BODY_BYTES as usize + 1);
    let _ = socket.send(Message::text(over)).await;
    let frame = until_closed(&mut socket, Duration::from_secs(10)).await;
    assert_ne!(frame.as_ref().map(|(_, reason)| reason.as_str()), Some("not authenticated"));
    server.shutdown().await;
}
