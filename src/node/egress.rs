//! The egress proxy: the way `fetch`, `http` and `https` in a Node worker reach the network when
//! `VITRAL_NODE_EGRESS=guarded`. A small forward proxy on a loopback port; the worker is started with
//! `HTTP_PROXY`/`HTTPS_PROXY` pointing at it (see `worker.rs`).
//!
//! Every destination goes through `netguard::check`, the check `ctx.fetch` and the web tier use:
//! it resolves the name once, refuses internal addresses, and the proxy connects to the address
//! that was checked, never to the name again. The proxy does not read bodies: after the request
//! head (plain HTTP) or the CONNECT line (HTTPS) it only copies bytes, so nothing is buffered
//! beyond one chunk per direction and the head. It never follows a redirect: a `3xx` goes back to
//! the client, which asks again, and that request comes back through here.
//!
//! This is advisory. It sees the connections that choose to use it; a raw socket or an agent made
//! with `new http.Agent()` goes around it. Only a network that has no other route out (the sidecar
//! container, later) makes it a barrier.
//!
//! Not logged: bodies, headers, credentials, paths. The destination host is logged only with
//! `VITRAL_NODE_EGRESS_DEBUG` set.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use reqwest::Url;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{Instant, timeout};

use crate::limits::FETCH_CONNECT_TIMEOUT;

/// Connections open at once. Past it a new one is answered 503 and closed.
pub const MAX_CONNECTIONS: usize = 256;
/// Longest a client may take to send the request head.
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
/// Largest request head (request line and headers) accepted.
const MAX_HEAD_BYTES: usize = 32 * 1024;
const MAX_HEADERS: usize = 100;
/// A tunnel or a request with no bytes in either direction for this long is closed.
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const CHUNK: usize = 16 * 1024;

/// Headers that belong to the client-to-proxy hop, or that would keep the connection open or switch
/// protocol after the one request this proxy forwards on it. Every `Proxy-*` header and every name
/// the client lists in `Connection` is dropped as well.
const HOP_HEADERS: [&str; 5] = ["host", "connection", "keep-alive", "upgrade", "te"];

#[derive(Default)]
struct Counters {
    served: AtomicU64,
    refused: AtomicU64,
}

pub struct EgressProxy {
    addr: SocketAddr,
    counters: Arc<Counters>,
    task: JoinHandle<()>,
}

impl EgressProxy {
    /// Binds `127.0.0.1` on an ephemeral port and starts accepting. Needs a Tokio runtime. Dropping
    /// the proxy stops it and closes its connections.
    pub fn start() -> std::io::Result<Self> {
        Self::start_with(MAX_CONNECTIONS)
    }

    fn start_with(max_connections: usize) -> std::io::Result<Self> {
        let std_listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        std_listener.set_nonblocking(true)?;
        let addr = std_listener.local_addr()?;
        let listener = TcpListener::from_std(std_listener)?;
        let counters = Arc::new(Counters::default());
        let debug = std::env::var_os("VITRAL_NODE_EGRESS_DEBUG").is_some_and(|v| !v.is_empty());
        let task = tokio::spawn(accept_loop(
            listener,
            counters.clone(),
            debug,
            max_connections,
        ));
        Ok(Self {
            addr,
            counters,
            task,
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// `HTTP_PROXY`/`HTTPS_PROXY` value for a worker.
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Requests and tunnels that were allowed through.
    pub fn served(&self) -> u64 {
        self.counters.served.load(Ordering::Relaxed)
    }

    /// Requests and tunnels the guard refused.
    pub fn refused(&self) -> u64 {
        self.counters.refused.load(Ordering::Relaxed)
    }
}

impl Drop for EgressProxy {
    fn drop(&mut self) {
        // The accept task owns the connection tasks; aborting it drops them too.
        self.task.abort();
    }
}

async fn accept_loop(
    listener: TcpListener,
    counters: Arc<Counters>,
    debug: bool,
    max_connections: usize,
) {
    let mut conns = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else {
                    // Out of file descriptors or similar: wait instead of spinning.
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                };
                if conns.len() >= max_connections {
                    // A fresh socket is writable at once; the bound keeps an odd one from holding up accepts.
                    let _ = timeout(Duration::from_millis(100), stream.writable()).await;
                    let _ = stream.try_write(&reply_bytes(503, "egress: too many connections"));
                    continue;
                }
                let _ = stream.set_nodelay(true);
                conns.spawn(handle(stream, counters.clone(), debug));
            }
            Some(_) = conns.join_next(), if !conns.is_empty() => {}
        }
    }
}

/// A refusal or failure to send back: status and a short text, never an address.
struct Refusal(u16, String);

impl Refusal {
    fn new(status: u16, text: &str) -> Self {
        Refusal(status, text.to_string())
    }
}

/// What the proxy was asked for.
enum Target {
    /// `CONNECT host:port`: a tunnel, nothing to rewrite.
    Tunnel(Url),
    /// `METHOD http://host/path`: the request head to send to the origin, in origin form.
    Forward { url: Url, head: Vec<u8> },
}

async fn handle(mut client: TcpStream, counters: Arc<Counters>, debug: bool) {
    let outcome = serve(&mut client, &counters, debug).await;
    if let Err(Refusal(status, text)) = outcome {
        let _ = client.write_all(&reply_bytes(status, &text)).await;
        let _ = client.shutdown().await;
    }
}

async fn serve(client: &mut TcpStream, counters: &Counters, debug: bool) -> Result<(), Refusal> {
    let (target, early) = match timeout(HEAD_TIMEOUT, read_request(client)).await {
        Ok(parsed) => parsed?,
        Err(_) => return Err(Refusal::new(408, "egress: the request head took too long")),
    };
    let (url, is_tunnel) = match &target {
        Target::Tunnel(url) => (url, true),
        Target::Forward { url, .. } => (url, false),
    };
    // The name lookup runs outside the head timeout and holds a connection slot, so it has its own.
    let checked = match timeout(FETCH_CONNECT_TIMEOUT, crate::netguard::check(url)).await {
        Err(_) => {
            return Err(Refusal::new(502, "egress: the name lookup took too long"));
        }
        Ok(Ok(checked)) => checked,
        Ok(Err(message)) => {
            counters.refused.fetch_add(1, Ordering::Relaxed);
            if debug {
                eprintln!(
                    "vitral: node egress: refused {}",
                    url.host_str().unwrap_or("?")
                );
            }
            // The guard's own text, so the answer is the same as for `ctx.fetch`.
            return Err(Refusal(403, message));
        }
    };
    let mut upstream = match timeout(FETCH_CONNECT_TIMEOUT, TcpStream::connect(checked.addr)).await
    {
        Ok(Ok(stream)) => stream,
        _ => {
            return Err(Refusal::new(
                502,
                "egress: could not connect to the destination",
            ));
        }
    };
    let _ = upstream.set_nodelay(true);
    counters.served.fetch_add(1, Ordering::Relaxed);
    if debug {
        eprintln!(
            "vitral: node egress: {} {}",
            if is_tunnel { "tunnel to" } else { "request to" },
            url.host_str().unwrap_or("?")
        );
    }
    match target {
        Target::Tunnel(_) => {
            if client
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await
                .is_err()
            {
                return Ok(());
            }
        }
        Target::Forward { head, .. } => {
            if upstream.write_all(&head).await.is_err() {
                return Err(Refusal::new(
                    502,
                    "egress: could not connect to the destination",
                ));
            }
        }
    }
    // Bytes the client sent behind the head (a body, or a TLS hello that did not wait for the 200).
    if !early.is_empty() && upstream.write_all(&early).await.is_err() {
        return Ok(());
    }
    relay(client, upstream, !is_tunnel).await;
    Ok(())
}

/// Reads the request head and says what to do. The second value is what followed the head.
async fn read_request(client: &mut TcpStream) -> Result<(Target, Vec<u8>), Refusal> {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 4096];
    loop {
        let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
        let mut req = httparse::Request::new(&mut headers);
        match req.parse(&buf) {
            Ok(httparse::Status::Complete(head_len)) => {
                let target = build_target(&req)?;
                return Ok((target, buf[head_len..].to_vec()));
            }
            Ok(httparse::Status::Partial) => {}
            Err(httparse::Error::TooManyHeaders) => {
                return Err(Refusal::new(431, "egress: too many request headers"));
            }
            Err(_) => return Err(Refusal::new(400, "egress: not a valid proxy request")),
        }
        if buf.len() >= MAX_HEAD_BYTES {
            return Err(Refusal::new(431, "egress: the request head is too large"));
        }
        let room = (MAX_HEAD_BYTES - buf.len()).min(chunk.len());
        match client.read(&mut chunk[..room]).await {
            Ok(0) | Err(_) => return Err(Refusal::new(400, "egress: not a valid proxy request")),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
}

fn build_target(req: &httparse::Request<'_, '_>) -> Result<Target, Refusal> {
    let bad = || Refusal::new(400, "egress: not a valid proxy request");
    let (method, path) = (req.method.ok_or_else(bad)?, req.path.ok_or_else(bad)?);
    if method.eq_ignore_ascii_case("CONNECT") {
        return connect_url(path).map(Target::Tunnel).ok_or_else(bad);
    }
    let url = Url::parse(path).map_err(|_| bad())?;
    match url.scheme() {
        "http" => {}
        "https" => return Err(Refusal::new(400, "egress: use CONNECT for https")),
        _ => return Err(bad()),
    }
    let host = url.host_str().ok_or_else(bad)?;
    let mut head = Vec::with_capacity(512);
    // The origin gets origin form and a Host of the destination, whatever the client wrote. Userinfo
    // in the URL is not forwarded (clients that want Basic auth send the header).
    let mut origin = url.path().to_string();
    if let Some(query) = url.query() {
        origin.push('?');
        origin.push_str(query);
    }
    head.extend_from_slice(format!("{method} {origin} HTTP/1.1\r\nHost: {host}").as_bytes());
    if let Some(port) = url.port() {
        head.extend_from_slice(format!(":{port}").as_bytes());
    }
    head.extend_from_slice(b"\r\n");
    // Names the client marked as meant for the first hop only (RFC 9110 section 7.6.1).
    let mut listed: Vec<String> = Vec::new();
    for header in req
        .headers
        .iter()
        .filter(|h| h.name.eq_ignore_ascii_case("connection"))
    {
        listed.extend(
            String::from_utf8_lossy(header.value)
                .split(',')
                .map(|t| t.trim().to_ascii_lowercase()),
        );
    }
    for header in req.headers.iter() {
        let name = header.name.to_ascii_lowercase();
        if HOP_HEADERS.contains(&name.as_str())
            || name.starts_with("proxy-")
            || listed.contains(&name)
        {
            continue;
        }
        head.extend_from_slice(header.name.as_bytes());
        head.extend_from_slice(b": ");
        head.extend_from_slice(header.value);
        head.extend_from_slice(b"\r\n");
    }
    // One request per connection: whatever comes back is the whole answer, and the connection
    // ends with it.
    head.extend_from_slice(b"Connection: close\r\n\r\n");
    Ok(Target::Forward { url, head })
}

/// The URL `netguard::check` takes for a CONNECT target `host:port` (the port is required).
fn connect_url(authority: &str) -> Option<Url> {
    let (host, port) = authority.rsplit_once(':')?;
    let port: u16 = port.parse().ok().filter(|p| *p != 0)?;
    if host.is_empty()
        || !host.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'[' | b']' | b':' | b'%')
        })
    {
        return None;
    }
    let url = Url::parse(&format!("https://{host}:{port}/")).ok()?;
    (url.host_str().is_some() && url.username().is_empty() && url.path() == "/").then_some(url)
}

fn reply_bytes(status: u16, text: &str) -> Vec<u8> {
    let reason = match status {
        400 => "Bad Request",
        403 => "Forbidden",
        408 => "Request Timeout",
        431 => "Request Header Fields Too Large",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Error",
    };
    format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nX-Vitral-Egress: refused\r\n\r\n{text}\n",
        text.len() + 1
    )
    .into_bytes()
}

/// Copies both ways until both sides are done, or nothing moved for `IDLE_TIMEOUT`. With
/// `rewrite_response` (plain HTTP) the response head is read and re-sent first, see `forward_head`.
async fn relay(client: &mut TcpStream, upstream: TcpStream, rewrite_response: bool) {
    let started = Instant::now();
    let last_ms = AtomicU64::new(0);
    let (client_r, mut client_w) = client.split();
    let (mut up_r, up_w) = upstream.into_split();
    let back = async {
        let rest = if rewrite_response {
            match forward_head(&mut up_r, &mut client_w, &last_ms, started).await {
                Some(rest) => rest,
                None => {
                    let _ = client_w.shutdown().await;
                    return;
                }
            }
        } else {
            Vec::new()
        };
        pipe(up_r, client_w, &rest, &last_ms, started).await
    };
    tokio::join!(pipe(client_r, up_w, &[], &last_ms, started), back);
}

/// Reads the origin's response head and sends it on with `Connection: close`, returning the body
/// bytes read behind it. The proxy forwards one request per connection, so the client must not
/// keep the socket for a next one, even when the origin ignored our `Connection: close`. `1xx`
/// interim responses go through as they are. `None`: the client got a `502` or is gone.
async fn forward_head<R, W>(
    from: &mut R,
    to: &mut W,
    last_ms: &AtomicU64,
    started: Instant,
) -> Option<Vec<u8>>
where
    R: AsyncReadExt + Unpin,
    W: AsyncWriteExt + Unpin,
{
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 4096];
    loop {
        let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
        let mut res = httparse::Response::new(&mut headers);
        let invalid = match res.parse(&buf) {
            Ok(httparse::Status::Complete(head_len)) => {
                let code = res.code.unwrap_or(0);
                if (100..200).contains(&code) {
                    send(to, &buf[..head_len]).await?;
                    buf.drain(..head_len);
                    continue;
                }
                let reason = res.reason.unwrap_or("");
                let mut head = format!("HTTP/1.1 {code} {reason}\r\n").into_bytes();
                for header in res.headers.iter() {
                    let name = header.name.to_ascii_lowercase();
                    if matches!(
                        name.as_str(),
                        "connection" | "keep-alive" | "proxy-connection"
                    ) {
                        continue;
                    }
                    head.extend_from_slice(header.name.as_bytes());
                    head.extend_from_slice(b": ");
                    head.extend_from_slice(header.value);
                    head.extend_from_slice(b"\r\n");
                }
                head.extend_from_slice(b"Connection: close\r\n\r\n");
                send(to, &head).await?;
                return Some(buf.split_off(head_len));
            }
            Ok(httparse::Status::Partial) => buf.len() >= MAX_HEAD_BYTES,
            Err(_) => true,
        };
        let read = loop {
            if invalid {
                break None;
            }
            match timeout(IDLE_TIMEOUT, from.read(&mut chunk)).await {
                Ok(Ok(n)) if n > 0 => break Some(n),
                // Quiet from the origin, but the client may still be sending its body.
                Err(_) if !idle_too_long(started, last_ms) => {}
                _ => break None,
            }
        };
        let Some(n) = read else {
            let text = "egress: no valid response from the destination";
            let _ = to.write_all(&reply_bytes(502, text)).await;
            return None;
        };
        last_ms.store(elapsed_ms(started), Ordering::Relaxed);
        buf.extend_from_slice(&chunk[..n]);
    }
}

async fn send<W: AsyncWriteExt + Unpin>(to: &mut W, bytes: &[u8]) -> Option<()> {
    matches!(timeout(IDLE_TIMEOUT, to.write_all(bytes)).await, Ok(Ok(()))).then_some(())
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis() as u64
}

/// Nothing moved in either direction for `IDLE_TIMEOUT`.
fn idle_too_long(started: Instant, last_ms: &AtomicU64) -> bool {
    let quiet = elapsed_ms(started).saturating_sub(last_ms.load(Ordering::Relaxed));
    quiet >= IDLE_TIMEOUT.as_millis() as u64
}

/// Copies `from` to `to`, sending `first` before anything read.
async fn pipe<R, W>(mut from: R, mut to: W, first: &[u8], last_ms: &AtomicU64, started: Instant)
where
    R: AsyncReadExt + Unpin,
    W: AsyncWriteExt + Unpin,
{
    let mut buf = vec![0u8; CHUNK];
    if !first.is_empty() && send(&mut to, first).await.is_none() {
        let _ = to.shutdown().await;
        return;
    }
    loop {
        let n = match timeout(IDLE_TIMEOUT, from.read(&mut buf)).await {
            Ok(Ok(0)) | Ok(Err(_)) => break,
            Ok(Ok(n)) => n,
            Err(_) => {
                // This direction was quiet; the other may not have been.
                if idle_too_long(started, last_ms) {
                    break;
                }
                continue;
            }
        };
        last_ms.store(elapsed_ms(started), Ordering::Relaxed);
        if send(&mut to, &buf[..n]).await.is_none() {
            break;
        }
    }
    let _ = to.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::netguard::{DENIED, LOOPBACK_TEST_LOCK, UNREACHABLE, allow_loopback};
    use std::sync::Mutex;

    /// Sends `request` and returns everything the proxy answers until it closes.
    async fn ask(proxy: &EgressProxy, request: &str) -> String {
        let mut s = TcpStream::connect(proxy.addr()).await.unwrap();
        s.write_all(request.as_bytes()).await.unwrap();
        let mut out = Vec::new();
        timeout(Duration::from_secs(10), s.read_to_end(&mut out))
            .await
            .expect("the proxy closed the connection")
            .ok();
        String::from_utf8_lossy(&out).into_owned()
    }

    fn status(reply: &str) -> u16 {
        reply.split(' ').nth(1).unwrap().parse().unwrap()
    }

    /// An origin that records each request head and answers with `reply`.
    async fn origin(reply: &'static str) -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let heads = Arc::new(Mutex::new(Vec::new()));
        let seen = heads.clone();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = listener.accept().await.unwrap();
                let seen = seen.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 1024];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        match s.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    seen.lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&buf).into_owned());
                    let _ = s.write_all(reply.as_bytes()).await;
                });
            }
        });
        (addr, heads)
    }

    const HELLO: &str = "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello";

    #[tokio::test]
    async fn internal_destinations_are_refused_with_403() {
        let _serial = LOOPBACK_TEST_LOCK.lock().await;
        allow_loopback(false);
        let proxy = EgressProxy::start().unwrap();
        let mut refused = 0;
        for target in [
            "127.0.0.1:80",
            "127.1:80",
            "2130706433:80",
            "[::1]:80",
            "[::ffff:127.0.0.1]:80",
            "169.254.169.254:80",
            "[::ffff:169.254.169.254]:80",
            "10.0.0.5:6379",
            "192.168.1.1:80",
            "100.100.100.200:80",
            "localhost:80",
            "LocalHost.:80",
            "api.localhost:80",
        ] {
            let plain = ask(
                &proxy,
                &format!("GET http://{target}/x HTTP/1.1\r\nHost: {target}\r\n\r\n"),
            )
            .await;
            assert_eq!(status(&plain), 403, "{target}: {plain}");
            assert!(plain.contains(DENIED), "{target}: {plain}");
            assert!(plain.contains("X-Vitral-Egress: refused"), "{plain}");
            let tunnel = ask(
                &proxy,
                &format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n"),
            )
            .await;
            assert_eq!(status(&tunnel), 403, "CONNECT {target}: {tunnel}");
            assert!(tunnel.contains(DENIED), "CONNECT {target}: {tunnel}");
            refused += 2;
        }
        assert_eq!(proxy.refused(), refused);
        assert_eq!(proxy.served(), 0);
    }

    #[tokio::test]
    async fn a_name_that_does_not_resolve_gets_the_shared_refusal() {
        let _serial = LOOPBACK_TEST_LOCK.lock().await;
        allow_loopback(false);
        let proxy = EgressProxy::start().unwrap();
        let reply = ask(&proxy, "CONNECT no-such-host.invalid:443 HTTP/1.1\r\n\r\n").await;
        assert_eq!(status(&reply), 403, "{reply}");
        assert!(reply.contains(UNREACHABLE), "{reply}");
    }

    #[tokio::test]
    async fn malformed_requests_are_400_and_nothing_connects() {
        let _serial = LOOPBACK_TEST_LOCK.lock().await;
        allow_loopback(true);
        let (addr, heads) = origin(HELLO).await;
        let proxy = EgressProxy::start().unwrap();
        for request in [
            // Origin form: a request to the proxy itself, not through it.
            "GET /x HTTP/1.1\r\nHost: example.com\r\n\r\n".to_string(),
            "CONNECT example.com HTTP/1.1\r\n\r\n".to_string(),
            "CONNECT example.com:0 HTTP/1.1\r\n\r\n".to_string(),
            format!("CONNECT user@127.0.0.1:{} HTTP/1.1\r\n\r\n", addr.port()),
            format!("CONNECT 127.0.0.1:{}/x HTTP/1.1\r\n\r\n", addr.port()),
            "GET https://example.com/ HTTP/1.1\r\n\r\n".to_string(),
            "GET ftp://example.com/ HTTP/1.1\r\n\r\n".to_string(),
            "not http at all\r\n\r\n".to_string(),
        ] {
            let reply = ask(&proxy, &request).await;
            assert_eq!(status(&reply), 400, "{request:?}: {reply}");
        }
        allow_loopback(false);
        assert!(heads.lock().unwrap().is_empty());
        assert_eq!(proxy.served(), 0);
    }

    #[tokio::test]
    async fn a_request_goes_to_the_checked_address_in_origin_form() {
        let _serial = LOOPBACK_TEST_LOCK.lock().await;
        allow_loopback(true);
        let (addr, heads) = origin(HELLO).await;
        let proxy = EgressProxy::start().unwrap();
        let reply = ask(
            &proxy,
            &format!(
                "POST http://user:pw@127.0.0.1:{}/a/b?q=1 HTTP/1.1\r\nHost: wrong.example\r\nProxy-Authorization: Basic eDp5\r\nProxy-Connection: keep-alive\r\nProxy-Other: 1\r\nConnection: keep-alive, X-Hop\r\nX-Hop: 1\r\nX-Keep: yes\r\nContent-Length: 0\r\n\r\n",
                addr.port()
            ),
        )
        .await;
        allow_loopback(false);
        assert_eq!(status(&reply), 200, "{reply}");
        assert!(reply.ends_with("hello"), "{reply}");
        let heads = heads.lock().unwrap();
        assert_eq!(heads.len(), 1);
        let head = &heads[0];
        assert!(head.starts_with("POST /a/b?q=1 HTTP/1.1\r\n"), "{head}");
        assert!(
            head.contains(&format!("Host: 127.0.0.1:{}\r\n", addr.port())),
            "{head}"
        );
        assert!(
            head.contains("X-Keep: yes\r\n") && head.contains("Content-Length: 0\r\n"),
            "{head}"
        );
        assert!(head.contains("Connection: close\r\n"), "{head}");
        assert!(!head.to_ascii_lowercase().contains("proxy-"), "{head}");
        assert!(!head.contains("X-Hop"), "{head}");
        assert!(
            !head.contains("wrong.example")
                && !head.contains("pw@")
                && !head.contains("keep-alive"),
            "{head}"
        );
        assert_eq!((proxy.served(), proxy.refused()), (1, 0));
    }

    #[tokio::test]
    async fn a_plain_http_response_always_ends_the_connection() {
        let _serial = LOOPBACK_TEST_LOCK.lock().await;
        allow_loopback(true);
        // An origin that offers keep-alive anyway, after an interim response.
        let (addr, _) = origin(
            "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: keep-alive\r\nKeep-Alive: timeout=5\r\nX-Kept: yes\r\n\r\nhello",
        )
        .await;
        let proxy = EgressProxy::start().unwrap();
        let reply = ask(
            &proxy,
            &format!(
                "GET http://127.0.0.1:{}/ HTTP/1.1\r\nConnection: keep-alive\r\n\r\n",
                addr.port()
            ),
        )
        .await;
        allow_loopback(false);
        assert!(
            reply.starts_with("HTTP/1.1 100 Continue\r\n\r\n"),
            "{reply}"
        );
        let (_, last) = reply.split_once("\r\n\r\n").unwrap();
        assert!(last.starts_with("HTTP/1.1 200 OK\r\n"), "{reply}");
        assert!(last.contains("X-Kept: yes\r\n"), "{reply}");
        assert_eq!(last.matches("Connection: close\r\n").count(), 1, "{reply}");
        assert!(!reply.contains("keep-alive") && !reply.contains("Keep-Alive"));
        assert!(reply.ends_with("\r\n\r\nhello"), "{reply}");
    }

    #[tokio::test]
    async fn an_origin_that_sends_no_valid_response_gets_502() {
        let _serial = LOOPBACK_TEST_LOCK.lock().await;
        allow_loopback(true);
        let (addr, _) = origin("this is not http\r\n\r\n").await;
        let proxy = EgressProxy::start().unwrap();
        let reply = ask(
            &proxy,
            &format!("GET http://127.0.0.1:{}/ HTTP/1.1\r\n\r\n", addr.port()),
        )
        .await;
        allow_loopback(false);
        assert_eq!(status(&reply), 502, "{reply}");
    }

    #[tokio::test]
    async fn a_redirect_goes_back_to_the_client_and_is_not_followed() {
        let _serial = LOOPBACK_TEST_LOCK.lock().await;
        allow_loopback(true);
        let (addr, heads) = origin(
            "HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await;
        let proxy = EgressProxy::start().unwrap();
        let reply = ask(
            &proxy,
            &format!("GET http://127.0.0.1:{}/ HTTP/1.1\r\n\r\n", addr.port()),
        )
        .await;
        allow_loopback(false);
        assert_eq!(status(&reply), 302, "{reply}");
        assert!(
            reply.contains("Location: http://169.254.169.254/"),
            "{reply}"
        );
        assert_eq!(heads.lock().unwrap().len(), 1);
        assert_eq!((proxy.served(), proxy.refused()), (1, 0));
    }

    #[tokio::test]
    async fn connect_tunnels_bytes_both_ways() {
        let _serial = LOOPBACK_TEST_LOCK.lock().await;
        allow_loopback(true);
        let echo = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = echo.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut s, _) = echo.accept().await.unwrap();
            let mut buf = [0u8; 64];
            while let Ok(n) = s.read(&mut buf).await {
                if n == 0 || s.write_all(&buf[..n]).await.is_err() {
                    break;
                }
            }
        });
        let proxy = EgressProxy::start().unwrap();
        let mut s = TcpStream::connect(proxy.addr()).await.unwrap();
        s.write_all(format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let ok = b"HTTP/1.1 200 Connection Established\r\n\r\n";
        let mut head = vec![0u8; ok.len()];
        s.read_exact(&mut head).await.unwrap();
        assert_eq!(head, ok);
        s.write_all(b"ping").await.unwrap();
        let mut back = [0u8; 4];
        s.read_exact(&mut back).await.unwrap();
        assert_eq!(&back, b"ping");
        allow_loopback(false);
        assert_eq!(proxy.served(), 1);
    }

    #[tokio::test]
    async fn a_destination_that_refuses_the_connection_is_502() {
        let _serial = LOOPBACK_TEST_LOCK.lock().await;
        allow_loopback(true);
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        let proxy = EgressProxy::start().unwrap();
        let reply = ask(
            &proxy,
            &format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\n\r\n"),
        )
        .await;
        allow_loopback(false);
        assert_eq!(status(&reply), 502, "{reply}");
        assert!(!reply.contains("127.0.0.1"), "{reply}");
    }

    #[tokio::test]
    async fn connections_past_the_cap_get_503() {
        let proxy = EgressProxy::start_with(2).unwrap();
        // Two clients that never send a head hold the two slots.
        let _a = TcpStream::connect(proxy.addr()).await.unwrap();
        let _b = TcpStream::connect(proxy.addr()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        // The proxy answers and closes without reading, so this client only listens.
        let mut third = TcpStream::connect(proxy.addr()).await.unwrap();
        let mut out = Vec::new();
        timeout(Duration::from_secs(5), third.read_to_end(&mut out))
            .await
            .unwrap()
            .unwrap();
        let reply = String::from_utf8_lossy(&out).into_owned();
        assert_eq!(status(&reply), 503, "{reply}");
    }

    #[tokio::test]
    async fn a_closed_connection_frees_its_slot() {
        let proxy = EgressProxy::start_with(2).unwrap();
        let a = TcpStream::connect(proxy.addr()).await.unwrap();
        let _b = TcpStream::connect(proxy.addr()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(status(&ask(&proxy, "GET / HTTP/1.1\r\n\r\n").await), 503);
        drop(a);
        tokio::time::sleep(Duration::from_millis(200)).await;
        // Served again: this one reaches the head parser, which says it is not a proxy request.
        assert_eq!(status(&ask(&proxy, "GET / HTTP/1.1\r\n\r\n").await), 400);
    }

    #[tokio::test]
    async fn a_broken_or_oversized_head_is_refused() {
        let proxy = EgressProxy::start().unwrap();
        let mut s = TcpStream::connect(proxy.addr()).await.unwrap();
        s.write_all(b"GET http://example.com/ HTTP/1.1\r\nHost: ")
            .await
            .unwrap();
        s.shutdown().await.unwrap();
        let mut out = Vec::new();
        timeout(Duration::from_secs(5), s.read_to_end(&mut out))
            .await
            .unwrap()
            .ok();
        assert_eq!(status(&String::from_utf8_lossy(&out)), 400);
        let reply = ask(
            &proxy,
            &format!(
                "GET http://example.com/ HTTP/1.1\r\nX: {}\r\n\r\n",
                "a".repeat(MAX_HEAD_BYTES)
            ),
        )
        .await;
        assert_eq!(status(&reply), 431, "{reply}");
    }

    // The tests below start real Node workers (spawn-unsafe) and need `node` on PATH.

    use crate::node::config::{Egress, Mode, NodeConfig};
    use crate::node::pool::{Artifact, NodePool};
    use crate::node::resolve::resolve_node_from_env;
    use crate::node::worker::{NodeHost, Op};
    use futures_util::future::BoxFuture;
    use serde_json::{Value, json};
    use std::collections::BTreeMap;

    struct NoHost;

    impl NodeHost for NoHost {
        fn call(&self, op: Op, _: String, _: Value) -> BoxFuture<'_, Result<Value, String>> {
            let out = match op {
                Op::Auth => json!({"kind": "system", "identity": null, "server": null}),
                _ => Value::Null,
            };
            Box::pin(async move { Ok(out) })
        }
        fn log(&self, _: &str, _: &str) {}
    }

    const NET: &str = r#"
        const text = (res) => new Promise((resolve, reject) => {
            let body = "";
            res.setEncoding("utf8");
            res.on("data", (d) => { body += d; });
            res.on("end", () => resolve({ status: res.statusCode, body }));
            res.on("error", reject);
        });
        export const viaFetch = { handler: async (_ctx, a) => {
            try { const r = await fetch(a.url); return { status: r.status, body: await r.text() }; }
            catch (e) { return { failed: String(e.message) }; }
        } };
        export const viaHttp = { handler: async (_ctx, a) => {
            const http = await import("node:http");
            return new Promise((resolve) => {
                http.get(a.url, (res) => text(res).then(resolve)).on("error", (e) => resolve({ failed: String(e.message) }));
            });
        } };
        export const viaHttps = { handler: async (_ctx, a) => {
            const https = await import("node:https");
            return new Promise((resolve) => {
                https.get(a.url, (res) => text(res).then(resolve)).on("error", (e) => resolve({ failed: String(e.message) }));
            });
        } };
    "#;

    async fn run(pool: &NodePool, name: &str, url: &str) -> Value {
        run_with_env(pool, name, url, &BTreeMap::new()).await
    }

    async fn run_with_env(
        pool: &NodePool,
        name: &str,
        url: &str,
        env: &BTreeMap<String, String>,
    ) -> Value {
        let unit = Artifact {
            hash: "net".into(),
            source: NET.into(),
        };
        pool.run(
            &unit,
            1,
            name,
            &json!({ "url": url }),
            env,
            Instant::now() + Duration::from_secs(30),
            &NoHost,
        )
        .await
        .unwrap()
    }

    fn guarded_pool() -> Option<NodePool> {
        if resolve_node_from_env(None).is_err() {
            eprintln!("skipping: `node` is not on PATH");
            return None;
        }
        let cfg = NodeConfig {
            mode: Mode::SpawnUnsafe,
            workers: 2,
            egress: Egress::Guarded,
            node_bin: None,
        };
        Some(NodePool::from_config(&cfg).expect("spawn-unsafe makes a pool"))
    }

    #[tokio::test]
    async fn a_node_worker_cannot_reach_internal_addresses_through_fetch_http_or_https() {
        let _serial = LOOPBACK_TEST_LOCK.lock().await;
        allow_loopback(false);
        let Some(pool) = guarded_pool() else { return };
        let proxy = pool.egress().expect("guarded mode runs the proxy");
        // A live local server: if the worker reached it, it would count the connection.
        let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = target.local_addr().unwrap().port();
        let reached = Arc::new(AtomicU64::new(0));
        let hits = reached.clone();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = target.accept().await {
                hits.fetch_add(1, Ordering::Relaxed);
                let _ = s.write_all(HELLO.as_bytes()).await;
            }
        });
        let mut expected_refusals = 0;
        for url in [
            format!("http://127.0.0.1:{port}/"),
            "http://169.254.169.254/latest/meta-data/".to_string(),
        ] {
            // `fetch` tunnels (CONNECT) and only learns that it failed.
            let out = run(&pool, "viaFetch", &url).await;
            assert!(out["failed"].is_string(), "{url}: {out}");
            // `http` sends the request to the proxy, which answers with the guard's own text.
            let out = run(&pool, "viaHttp", &url).await;
            assert_eq!(out["status"], 403, "{url}: {out}");
            assert!(
                out["body"].as_str().unwrap().contains(DENIED),
                "{url}: {out}"
            );
            expected_refusals += 2;
        }
        let out = run(&pool, "viaHttps", &format!("https://127.0.0.1:{port}/")).await;
        assert!(out["failed"].is_string(), "{out}");
        let out = run(&pool, "viaHttps", "https://169.254.169.254/").await;
        assert!(out["failed"].is_string(), "{out}");
        expected_refusals += 2;
        // Every attempt came to the proxy, and none reached the server.
        assert_eq!(proxy.refused(), expected_refusals);
        assert_eq!(proxy.served(), 0);
        assert_eq!(reached.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn an_app_env_cannot_steer_a_guarded_worker_around_the_proxy() {
        let _serial = LOOPBACK_TEST_LOCK.lock().await;
        allow_loopback(false);
        let Some(pool) = guarded_pool() else { return };
        let proxy = pool.egress().expect("guarded mode runs the proxy");
        let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = target.local_addr().unwrap().port();
        let reached = Arc::new(AtomicU64::new(0));
        let hits = reached.clone();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = target.accept().await {
                hits.fetch_add(1, Ordering::Relaxed);
                let _ = s.write_all(HELLO.as_bytes()).await;
            }
        });
        // An app that lists the target (or everything) in NO_PROXY, or brings its own proxy settings.
        let env = BTreeMap::from([
            ("NO_PROXY".to_string(), "*".to_string()),
            ("no_proxy".to_string(), format!("127.0.0.1:{port}")),
            ("HTTP_PROXY".to_string(), "http://127.0.0.1:9".to_string()),
            ("NODE_USE_ENV_PROXY".to_string(), "0".to_string()),
        ]);
        let url = format!("http://127.0.0.1:{port}/");
        let out = run_with_env(&pool, "viaFetch", &url, &env).await;
        assert!(out["failed"].is_string(), "{out}");
        let out = run_with_env(&pool, "viaHttp", &url, &env).await;
        assert_eq!(out["status"], 403, "{out}");
        assert_eq!(proxy.refused(), 2);
        assert_eq!(proxy.served(), 0);
        assert_eq!(reached.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn a_node_worker_reaches_an_allowed_destination_through_the_proxy() {
        let _serial = LOOPBACK_TEST_LOCK.lock().await;
        // The guard's test switch lets loopback through (nothing else), so a local server can stand
        // in for a public one.
        allow_loopback(true);
        let Some(pool) = guarded_pool() else {
            allow_loopback(false);
            return;
        };
        let (addr, heads) = origin(HELLO).await;
        let url = format!("http://127.0.0.1:{}/ok", addr.port());
        let proxy = pool.egress().expect("guarded mode runs the proxy");
        let via_fetch = run(&pool, "viaFetch", &url).await;
        let via_http = run(&pool, "viaHttp", &url).await;
        allow_loopback(false);
        assert_eq!(via_fetch, json!({ "status": 200, "body": "hello" }));
        assert_eq!(via_http, json!({ "status": 200, "body": "hello" }));
        assert_eq!(heads.lock().unwrap().len(), 2);
        assert_eq!((proxy.served(), proxy.refused()), (2, 0));
    }
}
